//! GH Local Proxy on the command line, for computers without a desktop and for
//! scripts. It gives the daemon the same commands as the app.

use clap::{Args, Parser, Subcommand, ValueEnum};
use glp_client::{Client, Command};
use glp_core::{Exchange, Phase, Snapshot, route};
use serde_json::{Value, json};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Writes a line. A reader that has gone away, as in `glp log | head`, is no error.
macro_rules! say {
    ($($t:tt)*) => {
        if writeln!(std::io::stdout(), $($t)*).is_err() {
            std::process::exit(0);
        }
    };
}

#[derive(Parser)]
#[command(name = "glp", version = glp_core::VERSION, about = "Controls GH Local Proxy from the command line", arg_required_else_help = true)]
struct Cli {
    /// Print JSON, for scripts
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    what: What,
}

#[derive(Subcommand)]
enum What {
    /// Start the daemon in the background
    Start,
    /// Stop the daemon. gh and git go straight to GitHub again
    Stop,
    /// Show what runs, what waits and how much of GitHub's limit is left
    Status,
    /// Send gh or git pushes on this computer through the proxy, or stop that
    Route {
        what: Way,
        switch: Switch,
    },
    /// List the pushes and changes that wait for you
    Waiting,
    /// Show one of them, or any request: its history, commits and diff
    Show { id: u64 },
    /// Send kept pushes to GitHub, and let waiting changes through
    #[command(alias = "approve")]
    Send(Which),
    /// Drop kept pushes, and refuse waiting changes. Commits stay in your project
    #[command(alias = "reject")]
    Drop(Which),
    /// Show the latest requests
    Log {
        /// How many
        #[arg(short = 'n', long, default_value_t = 20)]
        lines: usize,
        /// Keep going, and show new ones when they are done
        #[arg(short, long)]
        follow: bool,
    },
    /// Let `gh repo create` make repositories on this computer, or on GitHub again
    WorkLocally { switch: Switch },
    /// See whether there is a new version
    Update,
    /// Local repositories
    #[command(subcommand)]
    Repo(Repo),
    /// Show the settings, or change one: glp settings hold_pushes false
    Settings {
        /// Such as port, lan, hold_pushes or throttle.max_concurrent
        name: Option<String>,
        #[arg(requires = "name")]
        value: Option<String>,
    },
}

#[derive(Subcommand)]
enum Repo {
    /// List them
    List,
    /// Make a new, empty one
    New { name: String },
    /// Take in a project that is already on this computer
    Add {
        folder: PathBuf,
        /// The name of the folder, unless you give another
        #[arg(long)]
        name: Option<String>,
    },
    /// Show what happened in one that is not on GitHub yet
    Show { name: String },
    /// Send all of that to GitHub. Makes the repository there, if there is none
    PushAll {
        name: String,
        /// Another owner or name on GitHub: owner/name
        #[arg(long)]
        to: Option<String>,
        /// Make the new repository public. Without this, it is as gh was told, else private
        #[arg(long)]
        public: bool,
        /// Make the new repository private
        #[arg(long, conflicts_with = "public")]
        private: bool,
        /// Go on in a repository on GitHub that has something in it already
        #[arg(long)]
        existing: bool,
        /// Leave out the next step, when GitHub does not take it
        #[arg(long)]
        skip: bool,
    },
    /// Let push-all send a branch, or keep it on this computer
    Branch { name: String, branch: String, switch: Switch },
    /// Make git push and pull in its project use this computer, or GitHub again
    LocalFirst { name: String, switch: Switch },
    /// Take one off the list. Nothing is deleted, and adding it again brings it back
    Forget { name: String },
    /// Let its workflows run on this computer, or stop that
    Workflows {
        name: String,
        switch: Switch,
        /// Only this workflow file, such as build.yml
        #[arg(long)]
        file: Option<String>,
        /// Whether that file's gh may use your GitHub login, instead of whether it runs
        #[arg(long, requires = "file")]
        login: bool,
        /// Whether GitHub runs that file, instead of this computer
        #[arg(long, requires = "file", conflicts_with = "login")]
        github: bool,
    },
    /// Stop a workflow run
    StopRun { id: u64 },
}

#[derive(Args)]
#[group(required = true, multiple = false)]
struct Which {
    /// Numbers from `glp waiting`
    ids: Vec<u64>,
    /// Everything that waits
    #[arg(long)]
    all: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum Way {
    Gh,
    Pushes,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Switch {
    On,
    Off,
}

fn main() {
    let cli = Cli::parse();
    if let Err(e) = run(cli) {
        eprintln!("glp: {e}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<(), String> {
    let (mut c, json) = (Client::default(), cli.json);
    let done = |text: &str| match json {
        true => say!("{}", json!({ "ok": true })),
        false => say!("{text}"),
    };
    match cli.what {
        What::Start => {
            c.run(Command::Start)?;
            done("The daemon is running.");
        }
        What::Stop => {
            c.run(Command::Stop)?;
            done("The daemon has stopped. gh and git go straight to GitHub.");
        }
        What::Route { what, switch } => {
            let on = switch == Switch::On;
            c.run(match what {
                Way::Gh => Command::RouteGh(on),
                Way::Pushes => Command::RoutePushes(on),
            })?;
            let name = if matches!(what, Way::Gh) { "gh goes" } else { "git pushes go" };
            done(&format!("{name} {}.", if on { "through the proxy" } else { "straight to GitHub" }));
        }
        What::Update => {
            let new = glp_client::update::look()?;
            match (&new, json) {
                (_, true) => say!("{}", pretty(&serde_json::json!({ "version": env!("CARGO_PKG_VERSION"), "newer": new }))),
                (Some(v), _) => say!("{v} is out. Get it here: {}", glp_client::update::page(v)),
                (None, _) => say!("{} is the newest.", env!("CARGO_PKG_VERSION")),
            }
        }
        What::Status => status(&c.state(0)?, json),
        What::Waiting => {
            let s = c.state(0)?;
            let list: Vec<_> = waiting(&s).collect();
            if json {
                say!("{}", pretty(&list));
            } else if list.is_empty() {
                say!("Nothing is waiting.");
            }
            for e in list.iter().filter(|_| !json) {
                line(e);
                if let Some(error) = &e.error {
                    say!("        {}", clean(error));
                }
            }
        }
        What::Show { id } => {
            let s = c.state(0)?;
            let e = s.changed.iter().find(|e| e.id == id).ok_or(format!("There is no request {id}."))?;
            // Those of long ago have no details any more.
            let d = c.detail(id).unwrap_or_default();
            if json {
                say!("{}", pretty(&json!({ "request": e, "detail": d })));
                return Ok(());
            }
            line(e);
            for s in &e.steps {
                say!("  {:>9}  {}", ago(s.at), clean(&s.what));
            }
            if let Some(error) = e.error.as_ref().filter(|_| e.steps.is_empty()) {
                say!("  {}", clean(error));
            }
            for (title, text) in [("", &d.request_body), ("Answer", &d.response_body)] {
                if !text.is_empty() {
                    say!("\n{title}{}{}", if title.is_empty() { "" } else { ":\n" }, clean(text));
                }
            }
        }
        What::Send(which) => decide(&mut c, &which, true, json)?,
        What::Drop(which) => decide(&mut c, &which, false, json)?,
        What::Log { lines, follow } => log(&mut c, lines, follow, json)?,
        What::WorkLocally { switch } => {
            let on = switch == Switch::On;
            let settings = glp_core::Settings { work_locally: on, ..c.state(u64::MAX)?.settings };
            c.run(Command::Save(Box::new(settings)))?;
            if on && route::current().is_none() {
                eprintln!("gh does not go through the proxy yet: glp route gh on");
            }
            done(if on { "gh repo create makes repositories on this computer now." } else { "gh repo create makes repositories on GitHub again." });
        }
        What::Repo(repo) => repos(&mut c, repo, json, done)?,
        What::Settings { name, value } => settings(&mut c, name, value, json, done)?,
    }
    Ok(())
}

fn waiting(s: &Snapshot) -> impl Iterator<Item = &Exchange> {
    s.changed.iter().filter(|e| e.phase == Phase::Held)
}

fn decide(c: &mut Client, which: &Which, yes: bool, json: bool) -> Result<(), String> {
    let s = c.state(0)?;
    let ids: Vec<u64> = match which.all {
        true => waiting(&s).map(|e| e.id).collect(),
        false => which.ids.clone(),
    };
    let (mut failed, mut results) = (0, Vec::new());
    // In the order they came, as a later push can build on an earlier one.
    for id in ids {
        let result = one(c, id, yes);
        failed += result.is_err() as usize;
        match (&result, json) {
            (_, true) => results.push(json!({ "id": id, "ok": result.is_ok(), "message": result.clone().unwrap_or_else(|e| e) })),
            (Ok(text), _) => say!("{id}: {text}"),
            (Err(text), _) => eprintln!("{id}: {}", clean(text)),
        }
    }
    if json {
        say!("{}", pretty(&results));
    } else if which.all && failed == 0 && waiting(&s).next().is_none() {
        say!("Nothing is waiting.");
    }
    match failed {
        0 => Ok(()),
        n => Err(format!("{n} did not work.")),
    }
}

fn one(c: &mut Client, id: u64, yes: bool) -> Result<String, String> {
    c.run(if yes { Command::Approve(id) } else { Command::Reject(id) })?;
    let begun = Instant::now();
    loop {
        let s = c.state(0)?;
        let e = s.changed.iter().find(|e| e.id == id).ok_or("It is gone.")?;
        match e.phase {
            // Being sent, or a change that GitHub has not answered yet.
            Phase::Sent | Phase::Throttled => {}
            Phase::Held if e.error.is_none() && begun.elapsed() < Duration::from_secs(5) => {}
            Phase::Held | Phase::Failed => return Err(e.error.clone().unwrap_or("It still waits.".into())),
            _ => return Ok(outcome(e)),
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

fn log(c: &mut Client, lines: usize, follow: bool, json: bool) -> Result<(), String> {
    let show = |e: &Exchange| match json {
        // One to a line, so that a script can read along.
        true => say!("{}", serde_json::to_string(e).unwrap_or_default()),
        false => line(e),
    };
    let mut s = c.state(0)?;
    s.changed.sort_by_key(|e| e.id);
    s.changed.iter().skip(s.changed.len().saturating_sub(lines)).for_each(show);
    let (mut rev, mut started) = (s.rev, s.started);
    while follow {
        std::thread::sleep(Duration::from_millis(500));
        // The daemon may be starting again.
        let Ok(mut s) = c.state(rev) else { continue };
        if s.started != started {
            (rev, started) = (s.rev, s.started);
            continue;
        }
        rev = s.rev;
        s.changed.sort_by_key(|e| e.rev);
        s.changed.iter().filter(|e| !matches!(e.phase, Phase::Sent | Phase::Throttled)).for_each(show);
    }
    Ok(())
}

fn repos(c: &mut Client, repo: Repo, json: bool, done: impl Fn(&str)) -> Result<(), String> {
    match repo {
        Repo::List => {
            let s = c.state(u64::MAX)?;
            if json {
                say!("{}", pretty(&s.local));
                return Ok(());
            }
            if s.local.is_empty() {
                say!("There are none yet. Make one with: glp repo new NAME");
            }
            for r in &s.local {
                let open = |pull| r.items.iter().filter(|i| i.pull == pull && i.state == "OPEN").count();
                let note = if r.missing { "  its folder is missing" } else { "" };
                let flows = if r.run_workflows { "on" } else { "off" };
                say!("{:<24} {:<12} {} issues, {} pull requests, workflows {flows}{note}", r.name, r.branch.as_deref().unwrap_or("(empty)"), open(false), open(true));
                say!("  git clone https://github.com/{}/{}", glp_core::LOCAL_OWNER, r.name);
                if r.outbox.count > 0 {
                    say!("  {} steps not on GitHub  (glp repo push-all {})", r.outbox.count, r.name);
                }
                for run in r.runs.iter().filter(|r| r.status != "completed") {
                    say!("  run {}: {} ({})", run.id, clean(&run.title), run.status);
                }
            }
        }
        Repo::Show { name } => {
            let o = local(c, &name)?.outbox;
            if json {
                say!("{}", pretty(&o));
                return Ok(());
            }
            say!("On GitHub   {}", if o.target.is_empty() && o.public { "not yet, will be public" } else if o.target.is_empty() { "not yet, will be private" } else { &o.target });
            say!("Not sent    {} steps", o.count);
            o.steps.iter().for_each(|s| say!("  {}", clean(s)));
            if o.count > o.steps.len() {
                say!("  and {} more", o.count - o.steps.len());
            }
            for b in o.branches.iter().filter(|b| !b.goes) {
                say!("Stays here  {}", clean(&b.name));
            }
            if let Some(e) = &o.error {
                say!("Stopped at  {}", clean(e));
            }
            c.run(Command::AskGithub(name.clone()))?;
            let r = asked(c, &name)?;
            for f in &r.flows {
                let there = match f.github {
                    Some(true) => "on",
                    Some(false) => "off",
                    None => "not there",
                };
                let file = f.path.rsplit('/').next().unwrap_or("");
                say!("Workflow    {}  this computer: {}, GitHub: {there}", clean(file), if f.on && r.run_workflows { "on" } else { "off" });
            }
        }
        Repo::PushAll { name, to, public, private, existing, skip } => {
            let public = (public || private).then_some(public);
            c.run(Command::PushAll { repo: name.clone(), how: glp_core::PushAll { to, public, existing, skip } })?;
            let mut told = usize::MAX;
            let o = loop {
                let o = local(c, &name)?.outbox;
                if !o.running {
                    break o;
                }
                if !json && o.done != told {
                    told = o.done;
                    eprintln!("{} done, {} to go: {}", o.done, o.count, clean(o.steps.first().map_or("", |s| s)));
                }
                std::thread::sleep(Duration::from_millis(300));
            };
            if json {
                say!("{}", pretty(&o));
            }
            if let Some(e) = o.error {
                return Err(format!("{}\n{} steps are done, {} are left. Run it again to go on, or add --skip to leave out this step.", clean(&e), o.done, o.count));
            }
            if !json {
                say!("Everything is on GitHub: https://github.com/{}", o.target);
            }
        }
        Repo::New { name } => {
            c.run(Command::NewRepo(name.clone()))?;
            done(&format!("Made. In a project: git remote add local https://github.com/{}/{name}", glp_core::LOCAL_OWNER));
        }
        Repo::Add { folder, name } => {
            // The daemon has another current folder.
            let path = std::path::absolute(&folder).map_err(|e| e.to_string())?;
            c.run(Command::Adopt { path, name: name.unwrap_or_default() })?;
            done("Added. See: glp repo list");
        }
        Repo::Branch { name, branch, switch } => {
            let goes = switch == Switch::On;
            c.run(Command::Branch { repo: name, how: glp_core::BranchChoice { name: branch, goes } })?;
            done(if goes { "This branch goes to GitHub with push-all." } else { "This branch stays here until you turn it on again." });
        }
        Repo::LocalFirst { name, switch } => {
            let on = switch == Switch::On;
            c.run(Command::LocalFirst { repo: name, on })?;
            done(if on { "git push and git pull use this computer now. GitHub gets it with push-all." } else { "git push and git pull use GitHub again." });
        }
        Repo::Forget { name } => {
            c.run(Command::Forget(name))?;
            done("Taken off the list. Its folder is still there.");
        }
        Repo::Workflows { name, switch, file: Some(file), github: true, .. } => {
            let on = switch == Switch::On;
            c.run(Command::Workflow { repo: name.clone(), how: glp_core::FlowChange { file, github: Some(on), ..Default::default() } })?;
            if let Some(e) = asked(c, &name)?.flows_error {
                return Err(e);
            }
            done(if on { "GitHub runs this workflow." } else { "GitHub does not run this workflow any more." });
        }
        Repo::Workflows { name, switch, file: Some(file), login, .. } => {
            let on = switch == Switch::On;
            let how = if login { glp_core::FlowChange { file, login: Some(on), ..Default::default() } } else { glp_core::FlowChange { file, on: Some(on), ..Default::default() } };
            c.run(Command::Workflow { repo: name, how })?;
            done(match (login, on) {
                (false, true) => "This workflow is on.",
                (false, false) => "This workflow is off.",
                (true, true) => "gh in this workflow can do on GitHub whatever you can now.",
                (true, false) => "gh in this workflow reaches only this computer.",
            });
        }
        Repo::Workflows { name, switch, .. } => {
            let on = switch == Switch::On;
            c.run(Command::Workflows { repo: name, on })?;
            done(if on { "Workflows run after the next push. They can do whatever you can on this computer." } else { "Workflows are off." });
        }
        Repo::StopRun { id } => {
            c.run(Command::StopRun(id))?;
            done("Stopping.");
        }
    }
    Ok(())
}

/// Waits until GitHub has answered about its workflows.
fn asked(c: &mut Client, name: &str) -> Result<glp_core::LocalRepo, String> {
    loop {
        let r = local(c, name)?;
        if !r.flows_asking {
            return Ok(r);
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
}

fn local(c: &mut Client, name: &str) -> Result<glp_core::LocalRepo, String> {
    let all = c.state(u64::MAX)?.local;
    all.into_iter().find(|r| r.name.eq_ignore_ascii_case(name)).ok_or(format!("There is no local repository {name}. See: glp repo list"))
}

fn settings(c: &mut Client, name: Option<String>, value: Option<String>, json: bool, done: impl Fn(&str)) -> Result<(), String> {
    let mut all = serde_json::to_value(c.state(u64::MAX)?.settings).map_err(|e| e.to_string())?;
    let Some(name) = name else {
        // Keys are only shown when they are asked for by name.
        for key in ["access_key", "git_key"] {
            all[key] = "(hidden)".into();
        }
        match json {
            true => say!("{}", pretty(&all)),
            false => flat("", &all),
        }
        return Ok(());
    };
    let place = all.pointer_mut(&format!("/{}", name.replace('.', "/"))).ok_or(format!("There is no setting {name}. See: glp settings"))?;
    let Some(value) = value else {
        say!("{}", if json { place.to_string() } else { bare(place) });
        return Ok(());
    };
    let new = match place {
        Value::String(_) => Value::String(value.clone()),
        _ => serde_json::from_str(&value).unwrap_or(Value::Null),
    };
    if std::mem::discriminant(place) != std::mem::discriminant(&new) && !(place.is_boolean() && new.is_boolean()) {
        return Err(format!("{name} is {} now, so it cannot be {value}.", bare(place)));
    }
    *place = new;
    let settings = serde_json::from_value(all).map_err(|e| format!("{name} cannot be {value}: {e}"))?;
    c.run(Command::Save(Box::new(settings)))?;
    done(&format!("{name} is {value} now."));
    Ok(())
}

fn flat(before: &str, v: &Value) {
    let Value::Object(map) = v else { return };
    for (name, v) in map {
        match v {
            Value::Object(_) => flat(&format!("{before}{name}."), v),
            _ => say!("{:<34} {}", format!("{before}{name}"), bare(v)),
        }
    }
}

fn bare(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_owned)
}

fn status(s: &Snapshot, json: bool) {
    let (gh, pushes) = (route::current().is_some_and(|p| p.display().to_string() == s.socket), route::git_current().is_some());
    let held = waiting(s).count();
    if json {
        let quotas = &s.quotas;
        let v = json!({
            "version": s.version, "build": s.build.commit, "listening": s.listening, "listen_error": s.listen_error, "gh_routed": gh, "pushes_routed": pushes,
            "waiting": held, "stats": s.stats, "quotas": quotas, "local_repositories": s.local.len(),
        });
        say!("{}", pretty(&v));
        return;
    }
    let way = |on| if on { "through the proxy" } else { "straight to GitHub" };
    let build = if s.build.commit.is_empty() { String::new() } else { format!(" ({})", s.build.commit) };
    say!("Daemon      {}{build} on {}, up since {}", s.version, s.listening, ago(s.started));
    if let Some(e) = &s.listen_error {
        say!("            {e}");
    }
    say!("gh          {}", way(gh));
    say!("git pushes  {}", way(pushes));
    say!("Waiting     {held}{}", if held > 0 { "  (glp waiting)" } else { "" });
    say!("Requests    {}, of which GitHub was spared {}", s.stats.requests, s.stats.saved());
    for q in &s.quotas {
        say!("Limit       {} of {} left for {}, new in {} min", q.remaining, q.limit, q.resource, ((q.reset - glp_core::now()) / 60.0).max(0.0).ceil());
    }
}

fn line(e: &Exchange) {
    let what = e.operation.clone().unwrap_or_else(|| e.path.clone());
    say!("{:>6}  {:>9}  {:<8} {:<34} {}  {}", e.id, ago(e.started), e.method, clean(&what), e.repo.as_deref().unwrap_or(&e.host), outcome(e));
}

fn outcome(e: &Exchange) -> String {
    let push = e.method == "PUSH";
    match e.phase {
        Phase::Held if push => "not sent yet".into(),
        Phase::Held => "needs approval".into(),
        Phase::Throttled => "waiting".into(),
        Phase::Sent => "under way".into(),
        Phase::Done if push && e.host == "github.com" => "sent to GitHub".into(),
        Phase::Done if push => "pushed".into(),
        Phase::Done => e.status.map_or("done".into(), |s| s.to_string()),
        Phase::Failed => "failed".into(),
        Phase::Rejected => if push { "dropped" } else { "rejected" }.into(),
        Phase::Replaced => "replaced".into(),
        Phase::Abandoned => "cancelled".into(),
        Phase::Tunnel => "encrypted".into(),
    }
}

fn ago(t: f64) -> String {
    match (glp_core::now() - t).max(0.0) as u64 {
        s @ 0..60 => format!("{s} s ago"),
        s @ 60..3600 => format!("{} min ago", s / 60),
        s @ 3600..86400 => format!("{} h ago", s / 3600),
        s => format!("{} d ago", s / 86400),
    }
}

/// Commit messages and the like come from others. In a terminal, control
/// characters in them could do more than be read.
fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect()
}

fn pretty(v: &impl serde::Serialize) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}
