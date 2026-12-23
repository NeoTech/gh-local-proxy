//! Issues and pull requests of local repositories, kept in `local.sqlite`.
//! What GitHub would do on its servers happens here, with plain git commands.

use glp_core::{LOCAL_OWNER, LocalItem, now};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::gql::Fail;
use crate::runs::{Event, Run};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Label {
    pub name: String,
    pub color: String,
    pub description: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Repo {
    /// As it was typed at creation.
    pub name: String,
    pub description: String,
    pub homepage: String,
    pub created: f64,
    pub labels: Vec<Label>,
    /// Issues and pull requests share one count, as on GitHub.
    pub last_number: u64,
    pub last_comment: u64,
    /// Whether workflows may run commands on this computer.
    pub workflows: bool,
    /// Workflow files that `gh workflow disable` turned off.
    pub stopped: Vec<String>,
    /// Workflow files whose gh may use the login of the person.
    pub trusted: Vec<String>,
    /// Branches that do not go to GitHub with the rest.
    pub stays: Vec<String>,
    /// `owner/name` on GitHub, once it was sent there.
    pub upstream: String,
    /// The owner that was asked for at creation: a login, or `id:` and an id.
    pub owner: String,
    /// PUBLIC, INTERNAL or PRIVATE. Empty is private.
    pub visibility: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Comment {
    pub id: u64,
    pub author: String,
    pub body: String,
    pub created: f64,
    pub edited: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Review {
    pub id: u64,
    pub author: String,
    pub body: String,
    /// APPROVED, CHANGES_REQUESTED or COMMENTED.
    pub state: String,
    pub at: f64,
    pub commit: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Pull {
    pub base: String,
    pub head: String,
    /// Last known commit of the branch. Stays when the branch is deleted.
    pub head_oid: String,
    /// Where the base was last, and before merging.
    pub base_oid: String,
    pub draft: bool,
    pub merged: Option<f64>,
    pub merge_commit: String,
    pub reviews: Vec<Review>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Item {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub author: String,
    pub created: f64,
    pub updated: f64,
    pub closed: Option<f64>,
    /// COMPLETED, NOT_PLANNED or REOPENED.
    pub reason: String,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
    pub comments: Vec<Comment>,
    pub pull: Option<Pull>,
}

impl Item {
    pub fn state(&self) -> &'static str {
        match &self.pull {
            Some(p) if p.merged.is_some() => "MERGED",
            _ if self.closed.is_some() => "CLOSED",
            _ => "OPEN",
        }
    }
}

pub fn fail(kind: &'static str, text: impl Into<String>) -> Fail {
    Fail { kind, text: text.into() }
}

pub fn invalid(text: impl Into<String>) -> Fail {
    fail("UNPROCESSABLE", text)
}

pub type Res<T> = Result<T, Fail>;

pub struct Forge {
    pub db: Connection,
    home: PathBuf,
    /// What happened to pull requests, for workflows.
    pub events: RefCell<Vec<Event>>,
}

pub fn sql(e: rusqlite::Error) -> Fail {
    fail("INTERNAL", format!("GH Local Proxy could not use its database: {e}"))
}

/// Runs git in a repository folder. The error is what git said.
pub fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    git_with(dir, args, &[], "")
}

fn git_with(dir: &Path, args: &[&str], env: &[(&str, &str)], input: &str) -> Result<String, String> {
    use std::io::Write;
    let mut cmd = Command::new("git");
    cmd.args(crate::git::at(dir)).args(args).envs(env.iter().copied());
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // no console window
    }
    let mut child = cmd.spawn().map_err(|e| format!("Could not run git: {e}"))?;
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    match out.status.success() {
        true => Ok(String::from_utf8_lossy(&out.stdout).trim_end_matches(['\n', '\r']).to_owned()),
        false => Err(String::from_utf8_lossy(&out.stderr).trim().to_owned()),
    }
}

/// The name gh is signed in with, so that `@me` means the same everywhere.
pub fn me() -> &'static str {
    static ME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ME.get_or_init(|| {
        let ask = |program: &str, args: &[&str]| {
            let mut cmd = Command::new(program);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000);
            }
            let out = cmd.args(args).stdin(Stdio::null()).output().ok()?;
            let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            (out.status.success() && !text.is_empty()).then_some(text)
        };
        let clean = |s: String| s.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect::<String>().trim_matches('-').to_owned();
        ask("gh", &["config", "get", "user", "-h", "github.com"])
            .or_else(|| ask("git", &["config", "--global", "user.name"]))
            .map(clean)
            .filter(|s| !s.is_empty())
            .unwrap_or("me".into())
    })
}

/// Issues that a text closes, such as "Fixes #12".
fn closes(text: &str) -> Vec<u64> {
    let words: Vec<&str> = text.split(|c: char| c.is_whitespace() || c == ',').filter(|w| !w.is_empty()).collect();
    let key = |w: &str| {
        let w = w.trim_end_matches(':').trim_start_matches(['(', '*', '-']).to_ascii_lowercase();
        matches!(w.as_str(), "close" | "closes" | "closed" | "fix" | "fixes" | "fixed" | "resolve" | "resolves" | "resolved")
    };
    let number = |w: &str| w.strip_prefix('#')?.trim_end_matches(|c: char| !c.is_ascii_digit()).parse().ok();
    let mut found: Vec<u64> = words.windows(2).filter(|w| key(w[0])).filter_map(|w| number(w[1])).collect();
    found.sort();
    found.dedup();
    found
}

const LABELS: &[(&str, &str, &str)] = &[
    ("bug", "d73a4a", "Something isn't working"),
    ("documentation", "0075ca", "Improvements or additions to documentation"),
    ("duplicate", "cfd3d7", "This issue or pull request already exists"),
    ("enhancement", "a2eeef", "New feature or request"),
    ("good first issue", "7057ff", "Good for newcomers"),
    ("help wanted", "008672", "Extra attention is needed"),
    ("invalid", "e4e669", "This doesn't seem right"),
    ("question", "d876e3", "Further information is requested"),
    ("wontfix", "ffffff", "This will not be worked on"),
];

impl Forge {
    pub fn open(home: &Path) -> Result<Self, String> {
        let path = home.join("local.sqlite");
        let err = |e: rusqlite::Error| format!("{}: {e}", path.display());
        let db = Connection::open(&path).map_err(err)?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS repo(name TEXT PRIMARY KEY, json TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS item(repo TEXT NOT NULL, number INTEGER NOT NULL, json TEXT NOT NULL, PRIMARY KEY(repo, number));
             CREATE TABLE IF NOT EXISTS run(id INTEGER PRIMARY KEY, repo TEXT NOT NULL, json TEXT NOT NULL);",
        )
        .map_err(err)?;
        db.execute_batch(crate::journal::TABLES).map_err(err)?;
        Ok(Self { db, home: home.to_owned(), events: Default::default() })
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    fn tell(&self, repo: &str, number: u64, action: &'static str) {
        self.events.borrow_mut().push(Event { repo: repo.into(), number, action });
    }

    /// For a new repository: nothing of an earlier one with the same name.
    pub fn wipe(&self, name: &str) {
        for r in self.runs(name).unwrap_or_default() {
            let _ = self.delete_run(r.id);
        }
        for sql in [
            "DELETE FROM item WHERE repo = ?1",
            "DELETE FROM repo WHERE name = ?1",
            "DELETE FROM event WHERE repo = ?1",
            "DELETE FROM seen WHERE repo = ?1",
            "DELETE FROM played WHERE repo = ?1",
        ] {
            let _ = self.db.execute(sql, [name.to_ascii_lowercase()]);
        }
    }

    /// Newest first.
    pub fn runs(&self, repo: &str) -> Res<Vec<Run>> {
        let mut q = self.db.prepare_cached("SELECT json FROM run WHERE repo = ?1 ORDER BY id DESC").map_err(sql)?;
        let rows = q.query_map([repo.to_ascii_lowercase()], |r| r.get::<_, String>(0)).map_err(sql)?;
        Ok(rows.flatten().filter_map(|j| serde_json::from_str(&j).ok()).collect())
    }

    pub fn run(&self, id: u64) -> Res<Run> {
        let found: Option<String> = self.db.query_row("SELECT json FROM run WHERE id = ?1", [id as i64], |r| r.get(0)).optional().map_err(sql)?;
        found.and_then(|j| serde_json::from_str(&j).ok()).ok_or_else(|| fail("NOT_FOUND", "Not Found"))
    }

    pub fn save_run(&self, r: &Run) -> Res<()> {
        let json = serde_json::to_string(r).unwrap();
        let key = params![r.id as i64, r.repo.to_ascii_lowercase(), json];
        self.db.execute("INSERT OR REPLACE INTO run(id, repo, json) VALUES(?1, ?2, ?3)", key).map_err(sql)?;
        Ok(())
    }

    pub fn delete_run(&self, id: u64) -> Res<()> {
        self.db.execute("DELETE FROM run WHERE id = ?1", [id as i64]).map_err(sql)?;
        let _ = std::fs::remove_dir_all(crate::runs::folder(&self.home, id));
        Ok(())
    }

    pub fn last_run(&self) -> Res<u64> {
        self.db.query_row("SELECT COALESCE(MAX(id), 0) FROM run", [], |r| r.get::<_, i64>(0)).map(|n| n as u64).map_err(sql)
    }

    pub fn open_runs(&self) -> Vec<u64> {
        let Ok(mut q) = self.db.prepare("SELECT json FROM run") else { return vec![] };
        let rows = q.query_map([], |r| r.get::<_, String>(0)).into_iter().flatten().flatten();
        rows.filter_map(|j| serde_json::from_str::<Run>(&j).ok()).filter(|r| !r.done()).map(|r| r.id).collect()
    }

    pub fn run_summary(&self, repo: &str) -> Vec<glp_core::LocalRun> {
        self.runs(repo).unwrap_or_default().iter().map(crate::runs::summary).collect()
    }

    /// `refs/pull/N/merge`: what the base would be with the pull request in it.
    pub fn test_merge(&self, repo: &str, i: &Item) -> Option<String> {
        let (dir, p) = (self.dir(repo), i.pull.as_ref()?);
        let base = self.tip(repo, &p.base)?;
        let tree = self.merged_tree(repo, &base, &p.head_oid)?;
        let who = [("GIT_AUTHOR_NAME", me()), ("GIT_AUTHOR_EMAIL", "me@local.pc"), ("GIT_COMMITTER_NAME", me()), ("GIT_COMMITTER_EMAIL", "me@local.pc")];
        let text = format!("Merge {} into {base}\n", p.head_oid);
        let done = git_with(&dir, &["commit-tree", &tree, "-p", &base, "-p", &p.head_oid, "-F", "-"], &who, &text).ok()?;
        git(&dir, &["update-ref", &format!("refs/pull/{}/merge", i.number), &done]).ok()?;
        Some(done)
    }

    pub fn dir(&self, repo: &str) -> PathBuf {
        crate::local::dir(&self.home, repo)
    }

    /// The repository itself lives in its folder; this only adds to it.
    pub fn repo(&self, name: &str) -> Res<Repo> {
        if !crate::git::good(name) || !self.dir(name).join("HEAD").exists() {
            return Err(fail("NOT_FOUND", format!("Could not resolve to a Repository with the name '{LOCAL_OWNER}/{name}'.")));
        }
        let key = name.to_ascii_lowercase();
        let found: Option<String> = self.db.query_row("SELECT json FROM repo WHERE name = ?1", [&key], |r| r.get(0)).optional().map_err(sql)?;
        if let Some(r) = found.and_then(|j| serde_json::from_str(&j).ok()) {
            return Ok(r);
        }
        let label = |(n, c, d): &(&str, &str, &str)| Label { name: (*n).into(), color: (*c).into(), description: (*d).into() };
        let typed = git(&self.dir(name), &["config", "glp.name"]).unwrap_or(name.to_owned());
        let repo = Repo { name: typed, created: now(), labels: LABELS.iter().map(label).collect(), ..Default::default() };
        self.save_repo(&repo)?;
        Ok(repo)
    }

    pub fn save_repo(&self, r: &Repo) -> Res<()> {
        let json = serde_json::to_string(r).unwrap();
        self.db.execute("INSERT OR REPLACE INTO repo(name, json) VALUES(?1, ?2)", params![r.name.to_ascii_lowercase(), json]).map_err(sql)?;
        Ok(())
    }

    /// Newest first.
    pub fn items(&self, repo: &str) -> Res<Vec<Item>> {
        let mut q = self.db.prepare_cached("SELECT json FROM item WHERE repo = ?1 ORDER BY number DESC").map_err(sql)?;
        let rows = q.query_map([repo.to_ascii_lowercase()], |r| r.get::<_, String>(0)).map_err(sql)?;
        Ok(rows.flatten().filter_map(|j| serde_json::from_str(&j).ok()).collect())
    }

    pub fn item(&self, repo: &str, number: u64) -> Res<Item> {
        let key = params![repo.to_ascii_lowercase(), number as i64];
        let found: Option<String> =
            self.db.query_row("SELECT json FROM item WHERE repo = ?1 AND number = ?2", key, |r| r.get(0)).optional().map_err(sql)?;
        found
            .and_then(|j| serde_json::from_str(&j).ok())
            .ok_or_else(|| fail("NOT_FOUND", format!("Could not resolve to an issue or pull request with the number of {number}.")))
    }

    pub fn save(&self, repo: &str, i: &mut Item) -> Res<()> {
        i.updated = now();
        self.store(repo, i)
    }

    fn store(&self, repo: &str, i: &Item) -> Res<()> {
        let json = serde_json::to_string(i).unwrap();
        let acts = crate::journal::diff(self.item(repo, i.number).ok().as_ref(), i);
        if !acts.is_empty() {
            // The commits come before what is said about them.
            self.note_refs(repo)?;
        }
        let tx = self.db.unchecked_transaction().map_err(sql)?;
        let sql_text = "INSERT OR REPLACE INTO item(repo, number, json) VALUES(?1, ?2, ?3)";
        tx.execute(sql_text, params![repo.to_ascii_lowercase(), i.number as i64, json]).map_err(sql)?;
        crate::journal::write(&tx, repo, &acts)?;
        tx.commit().map_err(sql)
    }

    pub fn create(&self, repo: &str, mut item: Item) -> Res<Item> {
        if item.title.trim().is_empty() {
            return Err(invalid("Title can't be blank"));
        }
        let mut r = self.repo(repo)?;
        self.check_labels(&r, &mut item.labels)?;
        if let Some(p) = &mut item.pull {
            self.check_new_pull(repo, p)?;
        }
        r.last_number += 1;
        self.save_repo(&r)?;
        item.number = r.last_number;
        item.author = me().into();
        item.created = now();
        self.save(repo, &mut item)?;
        self.keep_head(repo, &item);
        if item.pull.is_some() {
            self.tell(repo, item.number, "opened");
        }
        Ok(item)
    }

    /// Labels as the repository spells them. Unknown ones are refused.
    pub fn check_labels(&self, r: &Repo, labels: &mut Vec<String>) -> Res<()> {
        for l in labels.iter_mut() {
            let known = r.labels.iter().find(|k| k.name.eq_ignore_ascii_case(l));
            *l = known.ok_or_else(|| invalid(format!("'{l}' label not found")))?.name.clone();
        }
        labels.sort();
        labels.dedup();
        Ok(())
    }

    pub fn delete(&self, repo: &str, number: u64) -> Res<()> {
        let key = params![repo.to_ascii_lowercase(), number as i64];
        let tx = self.db.unchecked_transaction().map_err(sql)?;
        if tx.execute("DELETE FROM item WHERE repo = ?1 AND number = ?2", key).map_err(sql)? > 0 {
            crate::journal::write(&tx, repo, &[crate::journal::Act::Delete { number }])?;
        }
        tx.commit().map_err(sql)
    }

    fn next_comment(&self, repo: &str) -> Res<u64> {
        let mut r = self.repo(repo)?;
        r.last_comment += 1;
        self.save_repo(&r)?;
        Ok(r.last_comment)
    }

    pub fn comment(&self, repo: &str, number: u64, body: &str) -> Res<Comment> {
        if body.trim().is_empty() {
            return Err(invalid("Body can't be blank"));
        }
        let mut i = self.item(repo, number)?;
        let c = Comment { id: self.next_comment(repo)?, author: me().into(), body: body.into(), created: now(), edited: false };
        i.comments.push(c.clone());
        self.save(repo, &mut i)?;
        Ok(c)
    }

    pub fn review(&self, repo: &str, number: u64, event: &str, body: &str) -> Res<()> {
        let mut i = self.item(repo, number)?;
        let id = self.next_comment(repo)?;
        let Some(p) = &mut i.pull else { return Err(invalid("Only pull requests can be reviewed")) };
        let state = match event {
            "APPROVE" => "APPROVED",
            "REQUEST_CHANGES" => "CHANGES_REQUESTED",
            _ => "COMMENTED",
        };
        p.reviews.push(Review { id, author: me().into(), body: body.into(), state: state.into(), at: now(), commit: p.head_oid.clone() });
        self.save(repo, &mut i)
    }

    pub fn close(&self, repo: &str, number: u64, reason: &str) -> Res<Item> {
        let mut i = self.item(repo, number)?;
        if i.closed.is_none() {
            i.closed = Some(now());
            if i.pull.is_some() {
                self.tell(repo, number, "closed");
            }
        }
        i.reason = if reason.is_empty() { "COMPLETED" } else { reason }.into();
        self.save(repo, &mut i)?;
        Ok(i)
    }

    pub fn reopen(&self, repo: &str, number: u64) -> Res<Item> {
        let mut i = self.item(repo, number)?;
        if let Some(p) = &mut i.pull {
            if p.merged.is_some() {
                return Err(invalid("A merged pull request can't be reopened"));
            }
            p.head_oid = self.tip(repo, &p.head).ok_or_else(|| invalid(format!("The branch {} is gone", p.head)))?;
        }
        i.closed = None;
        i.reason = "REOPENED".into();
        self.save(repo, &mut i)?;
        self.keep_head(repo, &i);
        if i.pull.is_some() {
            self.tell(repo, number, "reopened");
        }
        Ok(i)
    }

    pub fn tip(&self, repo: &str, branch: &str) -> Option<String> {
        git(&self.dir(repo), &["rev-parse", "-q", "--verify", &format!("refs/heads/{branch}^{{commit}}")]).ok()
    }

    fn check_new_pull(&self, repo: &str, p: &mut Pull) -> Res<()> {
        // "owner:branch" is how gh names a branch of a fork. There are none here.
        if let Some((_, branch)) = p.head.split_once(':') {
            p.head = branch.to_owned();
        }
        let base = self.tip(repo, &p.base).ok_or_else(|| invalid(format!("Base ref must be a branch: {} does not exist", p.base)))?;
        p.head_oid = self.tip(repo, &p.head).ok_or_else(|| invalid(format!("Head ref must be a branch: {} is not pushed", p.head)))?;
        if git(&self.dir(repo), &["merge-base", "--is-ancestor", &p.head_oid, &base]).is_ok() {
            return Err(invalid(format!("No commits between {} and {}", p.base, p.head)));
        }
        let same = |i: &Item| i.state() == "OPEN" && i.pull.as_ref().is_some_and(|o| o.head == p.head && o.base == p.base);
        match self.items(repo)?.iter().find(|i| same(i)) {
            _ if p.head == p.base => Err(invalid("Head and base must differ")),
            Some(i) => Err(invalid(format!("A pull request already exists for {LOCAL_OWNER}:{} (#{}).", p.head, i.number))),
            None => {
                p.base_oid = base;
                Ok(())
            }
        }
    }

    /// `refs/pull/N/head`, as on GitHub. Keeps the commits when the branch goes.
    fn keep_head(&self, repo: &str, i: &Item) {
        if let Some(p) = &i.pull {
            let _ = git(&self.dir(repo), &["update-ref", &format!("refs/pull/{}/head", i.number), &p.head_oid]);
        }
    }

    /// Start and end of what a pull request adds.
    pub fn range(&self, repo: &str, p: &Pull) -> (String, String) {
        let base = match p.merged.is_some() {
            true => p.base_oid.clone(),
            false => self.tip(repo, &p.base).unwrap_or_default(),
        };
        let start = git(&self.dir(repo), &["merge-base", &base, &p.head_oid]).unwrap_or(base);
        (start, p.head_oid.clone())
    }

    /// The files as merged, or none when they conflict.
    fn merged_tree(&self, repo: &str, base: &str, head: &str) -> Option<String> {
        git(&self.dir(repo), &["merge-tree", "--write-tree", base, head]).ok()?.lines().next().map(str::to_owned)
    }

    pub fn mergeable(&self, repo: &str, p: &Pull) -> bool {
        self.tip(repo, &p.base).is_some_and(|b| self.merged_tree(repo, &b, &p.head_oid).is_some())
    }

    pub fn merge(&self, repo: &str, number: u64, method: &str, headline: Option<&str>, body: Option<&str>, expected: Option<&str>) -> Res<()> {
        let mut i = self.item(repo, number)?;
        let dir = self.dir(repo);
        let state = i.state();
        let Some(p) = &mut i.pull else { return Err(invalid("This is not a pull request")) };
        if state != "OPEN" {
            return Err(invalid(format!("Pull request is {}", state.to_lowercase())));
        }
        if p.draft {
            return Err(invalid("Pull Request is still a draft"));
        }
        if expected.is_some_and(|e| e != p.head_oid) {
            return Err(invalid("Head branch was modified. Review and try the merge again."));
        }
        let base = self.tip(repo, &p.base).ok_or_else(|| invalid("The base branch is gone"))?;
        let conflict = || invalid("Pull Request is not mergeable: it has conflicts with the base branch");
        let odd = |e: String| fail("INTERNAL", format!("git could not merge: {e}"));
        let who = |what: &str, other: String| git(&dir, &["config", what]).ok().filter(|s| !s.is_empty()).unwrap_or(other);
        let (name, email) = (who("user.name", me().into()), who("user.email", format!("{}@{LOCAL_OWNER}", me())));
        let committer = [("GIT_COMMITTER_NAME", name.as_str()), ("GIT_COMMITTER_EMAIL", email.as_str())];
        let mut env = committer.to_vec();
        env.extend([("GIT_AUTHOR_NAME", name.as_str()), ("GIT_AUTHOR_EMAIL", email.as_str())]);
        let message = |head: String, text: String| {
            let head = headline.filter(|h| !h.is_empty()).map_or(head, str::to_owned);
            let text = body.map_or(text, str::to_owned);
            format!("{head}\n\n{text}").trim_end().to_owned() + "\n"
        };
        let done = match method {
            "REBASE" => {
                let start = git(&dir, &["merge-base", &base, &p.head_oid]).map_err(odd)?;
                let list = git(&dir, &["rev-list", "--reverse", "--no-merges", &format!("{start}..{}", p.head_oid)]).map_err(odd)?;
                let mut onto = base.clone();
                for c in list.lines() {
                    let parent = format!("--merge-base={c}^");
                    let tree = git(&dir, &["merge-tree", "--write-tree", &parent, &onto, c]).map_err(|_| conflict())?;
                    let tree = tree.lines().next().unwrap_or("").to_owned();
                    let author = git(&dir, &["show", "-s", "--format=%an%n%ae%n%aI", c]).map_err(odd)?;
                    let a: Vec<&str> = author.splitn(3, '\n').collect();
                    let mut env = committer.to_vec();
                    env.extend([("GIT_AUTHOR_NAME", a[0]), ("GIT_AUTHOR_EMAIL", a[1]), ("GIT_AUTHOR_DATE", a[2])]);
                    let text = git(&dir, &["show", "-s", "--format=%B", c]).map_err(odd)?;
                    onto = git_with(&dir, &["commit-tree", &tree, "-p", &onto, "-F", "-"], &env, &text).map_err(odd)?;
                }
                onto
            }
            _ => {
                let tree = self.merged_tree(repo, &base, &p.head_oid).ok_or_else(conflict)?;
                let mut args = vec!["commit-tree", &tree, "-p", &base];
                let text = if method == "SQUASH" {
                    message(format!("{} (#{number})", i.title), i.body.clone())
                } else {
                    args.extend(["-p", &p.head_oid]);
                    message(format!("Merge pull request #{number} from {LOCAL_OWNER}/{}", p.head), i.title.clone())
                };
                args.extend(["-F", "-"]);
                git_with(&dir, &args, &env, &text).map_err(odd)?
            }
        };
        // Fails if someone pushed in the meantime.
        git(&dir, &["update-ref", &format!("refs/heads/{}", p.base), &done, &base]).map_err(odd)?;
        (p.base_oid, p.merge_commit) = (base, done);
        p.merged = Some(now());
        i.closed = p.merged;
        self.save(repo, &mut i)?;
        self.tell(repo, number, "closed");
        self.close_linked(repo, &i);
        self.after_push(repo);
        Ok(())
    }

    fn close_linked(&self, repo: &str, pull: &Item) {
        for n in self.linked(pull) {
            if self.item(repo, n).is_ok_and(|i| i.pull.is_none() && i.closed.is_none()) {
                let _ = self.close(repo, n, "COMPLETED");
            }
        }
    }

    pub fn linked(&self, pull: &Item) -> Vec<u64> {
        closes(&format!("{}\n{}", pull.title, pull.body))
    }

    /// Brings open pull requests in line with the branches.
    pub fn after_push(&self, repo: &str) {
        let _ = self.note_refs(repo);
        for mut i in self.items(repo).unwrap_or_default() {
            if i.state() != "OPEN" {
                continue;
            }
            let Some(p) = &mut i.pull else { continue };
            let base = self.tip(repo, &p.base);
            let head = self.tip(repo, &p.head);
            let known = head.clone().unwrap_or(p.head_oid.clone());
            // Merged by hand: the base now has everything.
            let inside = base.as_ref().is_some_and(|b| git(&self.dir(repo), &["merge-base", "--is-ancestor", &known, b]).is_ok());
            if inside {
                let base = base.unwrap_or_default();
                // base_oid still says where the base was before this push.
                (p.head_oid, p.merge_commit, p.merged) = (known, base, Some(now()));
                i.closed = Some(now());
                let _ = self.save(repo, &mut i);
                self.tell(repo, i.number, "closed");
                self.close_linked(repo, &i);
            } else if head.is_none() || base.is_none() {
                let _ = self.close(repo, i.number, "");
                continue;
            } else if known != p.head_oid {
                (p.head_oid, p.base_oid) = (known, base.unwrap_or_default());
                let _ = self.save(repo, &mut i);
                self.tell(repo, i.number, "synchronize");
            } else if base.as_ref() != Some(&p.base_oid) {
                p.base_oid = base.unwrap_or_default();
                let _ = self.store(repo, &i);
            }
            self.keep_head(repo, &i);
        }
    }

    /// What the app lists.
    pub fn summary(&self, repo: &str) -> Vec<LocalItem> {
        let one = |i: Item| LocalItem {
            number: i.number,
            title: i.title.clone(),
            state: i.state().into(),
            pull: i.pull.is_some(),
            author: i.author.clone(),
            labels: i.labels.clone(),
            comments: i.comments.len(),
            updated: i.updated,
        };
        self.items(repo).unwrap_or_default().into_iter().map(one).collect()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn closing_words() {
        assert_eq!(super::closes("Fixes #12, closes: #3.\nresolved #12 and see #9 (fix #4)"), [3, 4, 12]);
        assert!(super::closes("prefix #1 fixes nothing # 2").is_empty());
    }
}
