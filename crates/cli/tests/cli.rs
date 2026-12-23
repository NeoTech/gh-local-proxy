//! The whole way: `glp` starts the daemon, git pushes to it, and `glp` sends
//! the push on.

use serde_json::Value;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;

struct Pc {
    home: PathBuf,
    glp: PathBuf,
    port: String,
}

impl Pc {
    fn command(&self, program: &std::ffi::OsStr, dir: &str, args: &[&str]) -> (bool, String) {
        let out = Command::new(program)
            .args(args)
            .current_dir(self.home.join(dir))
            .env("GH_LOCAL_PROXY_HOME", self.home.join("glp"))
            .env("GH_LOCAL_PROXY_CONTROL_PORT", &self.port)
            .env("GH_LOCAL_PROXY_UPSTREAM", "http://127.0.0.1:1")
            .env("GH_LOCAL_PROXY_GIT_UPSTREAM", self.home.join("hub").to_string_lossy().replace('\\', "/"))
            .env("GH_CONFIG_DIR", self.home.join("gh"))
            .env("GIT_CONFIG_GLOBAL", self.home.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GH_REPO")
            .output()
            .unwrap();
        (out.status.success(), (String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr)).trim().to_owned())
    }

    fn glp(&self, args: &[&str]) -> String {
        let (ok, said) = self.command(self.glp.as_os_str(), "", args);
        assert!(ok, "glp {args:?}: {said}");
        said
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.glp(&[args, &["--json"]].concat())).unwrap()
    }

    fn fails(&self, args: &[&str]) -> String {
        let (ok, said) = self.command(self.glp.as_os_str(), "", args);
        assert!(!ok, "glp {args:?} should fail: {said}");
        said
    }

    fn git(&self, dir: &str, args: &[&str]) -> String {
        let (ok, said) = self.command("git".as_ref(), dir, args);
        assert!(ok, "git {args:?}: {said}");
        said
    }
}

impl Drop for Pc {
    fn drop(&mut self) {
        self.command(self.glp.as_os_str(), "", &["stop"]);
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

#[test]
fn a_computer_without_a_desktop() {
    let home = std::env::temp_dir().join(format!("glp-{}-cli", std::process::id()));
    std::fs::create_dir_all(home.join("glp")).unwrap();
    // Below the ports that the system hands out by itself.
    let mut ports = (29000 + std::process::id() as u16 % 1000..).filter(|p| TcpListener::bind(("127.0.0.1", *p)).is_ok());
    let mut free = || ports.next().unwrap();
    let glp = std::env::var_os("GLP_TEST_GLP").map_or(env!("CARGO_BIN_EXE_glp").into(), PathBuf::from);
    assert!(glp.with_file_name(format!("gh-proxyd{}", std::env::consts::EXE_SUFFIX)).exists(), "build gh-proxyd first");
    let settings = glp_core::Settings { port: free(), ..Default::default() };
    std::fs::write(home.join("glp/settings.json"), serde_json::to_string(&settings).unwrap()).unwrap();
    std::fs::write(home.join("gitconfig"), "[user]\nname=t\nemail=t@example.com\n[init]\ndefaultBranch=main\n").unwrap();
    let pc = Pc { home, glp, port: free().to_string() };

    assert!(pc.fails(&["status"]).contains("not running"));
    assert!(pc.fails(&["route", "pushes", "on"]).contains("not running"));
    pc.glp(&["start"]);
    pc.glp(&["start"]);
    pc.glp(&["route", "pushes", "on"]);
    assert_eq!(pc.json(&["status"])["pushes_routed"], true);

    pc.git("", &["init", "-q", "--bare", "hub/o/r.git"]);
    pc.git("", &["init", "-q", "project"]);
    pc.git("project", &["commit", "-q", "--allow-empty", "-m", "bad \u{1b}[31m title"]);
    pc.git("project", &["remote", "add", "origin", "git@github.com:o/r.git"]);
    pc.git("project", &["push", "-q", "../hub/o/r.git", "main"]);
    pc.git("project", &["commit", "-q", "--allow-empty", "-m", "bad \u{1b}[31m title"]);
    pc.git("project", &["push", "origin", "main"]);
    let id = pc.json(&["waiting"])[0]["id"].to_string();
    assert!(pc.glp(&["waiting"]).contains("push main"));
    let shown = pc.glp(&["show", &id]);
    assert!(shown.contains("title") && shown.contains("Kept here") && !shown.contains('\u{1b}'), "{shown}");

    // A failure is one for scripts too, and nothing is lost.
    std::fs::rename(pc.home.join("hub"), pc.home.join("away")).unwrap();
    assert!(pc.fails(&["send", &id]).contains("could not be reached"));
    std::fs::rename(pc.home.join("away"), pc.home.join("hub")).unwrap();
    assert!(pc.glp(&["send", "--all"]).contains("sent to GitHub"));
    assert_eq!(pc.git("hub/o/r.git", &["rev-parse", "main"]), pc.git("project", &["rev-parse", "HEAD"]));
    assert!(pc.fails(&["send", &id]).contains("no longer waiting"));
    pc.git("project", &["push", "origin", "main:side"]);
    assert!(pc.glp(&["drop", "--all"]).contains("dropped"));
    assert_eq!(pc.glp(&["waiting"]), "Nothing is waiting.");
    pc.fails(&["send"]);

    assert_eq!(pc.glp(&["settings", "hold_pushes", "false"]), "hold_pushes is false now.");
    assert_eq!(pc.glp(&["settings", "hold_pushes"]), "false");
    pc.glp(&["settings", "throttle.max_concurrent", "3"]);
    assert_eq!(pc.json(&["settings"])["throttle"]["max_concurrent"], 3);
    assert!(!pc.glp(&["settings"]).contains(pc.glp(&["settings", "git_key"]).as_str()));
    pc.fails(&["settings", "hold_pushes", "maybe"]);
    pc.fails(&["settings", "nonsense", "1"]);

    pc.glp(&["repo", "new", "notes"]);
    pc.glp(&["repo", "add", "project", "--name", "mine"]);
    pc.glp(&["repo", "workflows", "notes", "on"]);
    assert_eq!(pc.json(&["repo", "list"]).as_array().unwrap().len(), 2);
    pc.fails(&["repo", "new", "../x"]);
    assert!(pc.fails(&["repo", "forget", "nope"]).contains("no local repository"));
    assert_eq!(pc.glp(&["log", "-n", "2"]).lines().count(), 2);

    // It comes back by itself when something ends it.
    let pid = || {
        let raw = std::fs::read(pc.home.join("glp/control.json")).unwrap_or_default();
        serde_json::from_slice::<Value>(&raw).map_or(0, |c| c["pid"].as_u64().unwrap())
    };
    for _ in 0..2 {
        let old = pid();
        let (program, args) = if cfg!(windows) { ("taskkill", ["/F", "/PID"]) } else { ("kill", ["-s", "KILL"]) };
        assert!(Command::new(program).args(args).arg(old.to_string()).output().unwrap().status.success());
        let begun = std::time::Instant::now();
        while pid() == old || pid() == 0 || !pc.command(pc.glp.as_os_str(), "", &["status"]).0 {
            assert!(begun.elapsed().as_secs() < 20, "the daemon did not come back");
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    assert_eq!(pc.json(&["repo", "list"]).as_array().unwrap().len(), 2);

    pc.glp(&["stop"]);
    // And not when it was told to stop.
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert!(pid() == 0 && pc.fails(&["status"]).contains("not running"));
    // Only the addresses of local repositories stay.
    assert!(!std::fs::read_to_string(pc.home.join("gitconfig")).unwrap().contains("/git/ssh/.push"));
    assert_eq!(pc.git("project", &["remote", "get-url", "--push", "origin"]), "git@github.com:o/r.git");
}
