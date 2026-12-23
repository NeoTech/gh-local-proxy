//! Repositories kept on this computer, under an owner GitHub cannot have.

use crate::api::{Answer, Api};
use crate::git::{at, git, good, run};
use crate::state::State;
use glp_core::{LOCAL_OWNER, LocalRepo, Project, now};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// Repositories that are not in the usual folder or were taken off the list, by
/// name in lower case.
#[derive(Clone, Serialize, Deserialize)]
struct Place {
    name: String,
    path: PathBuf,
    in_place: bool,
    /// Taken off the list. Remembered as long as its folder is there, because
    /// its issues are kept under this name.
    #[serde(default)]
    removed: bool,
}

static PLACES: RwLock<BTreeMap<String, Place>> = RwLock::new(BTreeMap::new());

fn place(name: &str) -> Option<Place> {
    PLACES.read().unwrap().get(&name.to_ascii_lowercase()).cloned()
}

fn set_place(home: &Path, name: &str, new: Option<Place>) -> Result<(), String> {
    let mut all = PLACES.write().unwrap();
    match new {
        Some(p) => all.insert(name.to_ascii_lowercase(), p),
        None => all.remove(&name.to_ascii_lowercase()),
    };
    // In two steps, so that a crash never leaves half a list.
    let (file, fresh) = (home.join("places.json"), home.join("places.new"));
    std::fs::write(&fresh, serde_json::to_string_pretty(&*all).unwrap())
        .and_then(|()| std::fs::rename(&fresh, &file))
        .map_err(|e| format!("{}: {e}", file.display()))
}

pub fn dir(home: &Path, name: &str) -> PathBuf {
    let file = format!("{}.git", name.to_ascii_lowercase());
    match place(name) {
        // A folder that is never there, so that nobody reaches the real one.
        Some(p) if p.removed => home.join("repos/.removed").join(file),
        Some(p) => p.path,
        None => home.join("repos").join(file),
    }
}

/// Where new repositories go.
pub fn folder(state: &State) -> PathBuf {
    let set = state.settings.borrow().repo_folder.clone();
    if set.is_empty() { state.home.join("repos") } else { PathBuf::from(set) }
}

pub fn is_path(path: &str) -> bool {
    path.strip_prefix('/').and_then(|p| p.strip_prefix(LOCAL_OWNER)).is_some_and(|p| p.starts_with('/'))
}

pub async fn open(state: &Arc<State>) -> Result<(), String> {
    if let Ok(raw) = std::fs::read(state.home.join("places.json")) {
        *PLACES.write().unwrap() = serde_json::from_slice(&raw).map_err(|e| format!("places.json: {e}"))?;
    }
    let found = std::fs::read_dir(state.home.join("repos")).into_iter().flatten().flatten();
    let stem = |p: PathBuf| p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let mut names: Vec<String> = found.filter(|e| e.path().join("HEAD").exists()).map(|e| stem(e.path())).collect();
    names.extend(PLACES.read().unwrap().keys().cloned());
    names.retain(|n| !place(n).is_some_and(|p| p.removed));
    for name in names {
        look(state, &name).await;
        // From here on, changes count.
        if dir(&state.home, &name).exists() {
            crate::runs::settle(state, &name, true).await;
        }
    }
    if let Err(e) = route(state).await {
        eprintln!("Could not change git's settings: {e}");
    }
    Ok(())
}

/// Git's settings are touched only when there is something to reach.
pub async fn route(state: &State) -> Result<(), String> {
    if state.local.lock().unwrap().is_empty() {
        return Ok(());
    }
    let (port, key) = {
        let s = state.settings.borrow();
        (s.port, s.git_key.clone())
    };
    let set = move || glp_core::route::local_enable(port, &key);
    tokio::task::spawn_blocking(set).await.map_err(|e| e.to_string())?
}

pub async fn create(state: &State, name: &str) -> Result<(), String> {
    check_name(state, name)?;
    let base = folder(state);
    let usual = base == state.home.join("repos");
    let dir = base.join(format!("{}.git", if usual { name.to_ascii_lowercase() } else { name.to_owned() }));
    if dir.exists() {
        return Err(format!("{} already exists.", dir.display()));
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    run(git().args(["init", "-q", "--bare", "--initial-branch=main"]).arg(&dir)).await?;
    // Folders are in lower case, so the name as typed is kept here.
    run(git().args(at(&dir)).args(["config", "glp.name", name])).await?;
    let spot = Place { name: name.into(), path: dir.clone(), in_place: false, removed: false };
    if !usual || place(name).is_some() {
        set_place(&state.home, name, (!usual).then_some(spot))?;
    }
    let new = LocalRepo { name: name.into(), path: dir.display().to_string(), ..Default::default() };
    state.local.lock().unwrap().insert(name.to_ascii_lowercase(), new);
    state.refs.lock().unwrap().insert(name.to_ascii_lowercase(), Default::default());
    route(state).await
}

fn check_name(state: &State, name: &str) -> Result<(), String> {
    if !good(name) || name.to_ascii_lowercase().ends_with(".git") {
        return Err("Use letters, digits, dots, dashes and underscores for the name.".into());
    }
    match (dir(&state.home, name), place(name)) {
        (_, Some(p)) if p.removed && p.path.exists() => Err(format!(
            "{LOCAL_OWNER}/{name} was removed from the list, and its issues are kept. Take another name, or add {} to get it back.",
            p.path.display()
        )),
        (_, Some(p)) if p.removed => Ok(()),
        (d, _) if d.exists() => Err(format!("{LOCAL_OWNER}/{name} already exists.")),
        (d, Some(_)) => Err(format!("{LOCAL_OWNER}/{name} belongs to {}, which cannot be found now. Remove it from the list first.", d.display())),
        _ => Ok(()),
    }
}

/// A name for a folder, with only what addresses allow.
fn name_for(path: &Path) -> String {
    let raw = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let raw = raw.strip_suffix(".git").unwrap_or(&raw).to_owned();
    let clean: String = raw.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' }).collect();
    clean.trim_matches(['.', '-']).to_owned()
}

/// Takes in a git project that is already on this computer. A bare repository
/// is used where it is. For a folder someone works in, a repository is made
/// next to the others: merging in the folder itself would change files under
/// their hands.
pub async fn adopt(state: &Arc<State>, path: &str, name: &str) -> Result<String, String> {
    let given = PathBuf::from(path.trim().trim_matches('"'));
    if !given.is_absolute() || !given.is_dir() {
        return Err(format!("There is no folder {}.", given.display()));
    }
    let ask = async |dir: &Path, args: &[&str]| -> Result<String, String> {
        let out = run(git().args(at(dir)).args(args)).await?;
        Ok(String::from_utf8_lossy(&out).trim().to_owned())
    };
    let bare = ask(&given, &["rev-parse", "--is-bare-repository"]).await.map_err(|e| match e.contains("not a git repository") {
        true => format!("{} is not a git project. Run git init there first.", given.display()),
        false => e,
    })?;
    let inside = if bare == "true" { "--absolute-git-dir" } else { "--show-toplevel" };
    let top = PathBuf::from(ask(&given, &["rev-parse", inside]).await?.replace('/', std::path::MAIN_SEPARATOR_STR));
    let name = if name.trim().is_empty() { name_for(&top) } else { name.trim().to_owned() };

    let real = |p: &Path| std::fs::canonicalize(p).ok();
    let known: Vec<LocalRepo> = state.local.lock().unwrap().values().cloned().collect();
    if let Some(r) = known.iter().find(|r| real(Path::new(&r.path)).is_some_and(|p| Some(p) == real(&top))) {
        return Err(format!("This folder already is {LOCAL_OWNER}/{}.", r.name));
    }
    let removed: Vec<Place> = PLACES.read().unwrap().values().filter(|p| p.removed && p.path.exists()).cloned().collect();
    if bare == "true" {
        if let Some(p) = removed.into_iter().find(|p| real(&p.path) == real(&top)) {
            return back(state, p).await;
        }
        check_name(state, &name)?;
        ask(&top, &["config", "glp.name", &name]).await?;
        set_place(&state.home, &name, Some(Place { name: name.clone(), path: top, in_place: true, removed: false }))?;
        look(state, &name).await;
        crate::runs::settle(state, &name, true).await;
        route(state).await?;
        return Ok(name);
    }

    let remotes = ask(&top, &["remote", "-v"]).await?;
    // Set up by hand before: then only the folder is new to us.
    let points = |name: &str| {
        let ours = format!("{LOCAL_OWNER}/{name}").to_lowercase();
        remotes.split_whitespace().any(|w| w.trim_end_matches(".git").to_lowercase().ends_with(&ours))
    };
    if let Some(p) = removed.into_iter().find(|p| points(&p.name)) {
        ask(&p.path, &["config", "glp.project", &top.to_string_lossy()]).await?;
        return back(state, p).await;
    }
    if let Some(r) = known.iter().find(|r| points(&r.name)) {
        ask(&dir(&state.home, &r.name), &["config", "glp.project", &top.to_string_lossy()]).await?;
        look(state, &r.name).await;
        return Ok(r.name.clone());
    }
    let has = |n: &str| remotes.lines().any(|l| l.split_whitespace().next() == Some(n));
    // `origin` is for GitHub, also when it is not there yet.
    let remote = ["local", "local-pc"].into_iter().find(|n| !has(n)).ok_or("The project has no free name for a remote.")?;

    create(state, &name).await?;
    state.forge().wipe(&name);
    let to = dir(&state.home, &name);
    let there = to.to_string_lossy().into_owned();
    let copy = async {
        let list = ask(&top, &["for-each-ref", "--format=%(refname)", "refs/heads", "refs/tags"]).await?;
        if !list.is_empty() {
            // Straight into the folder, and without the project's own hooks.
            ask(&top, &["push", "-q", "--no-verify", &there, "refs/heads/*:refs/heads/*", "refs/tags/*:refs/tags/*"]).await?;
        }
        ask(&to, &["config", "glp.project", &top.to_string_lossy()]).await?;
        let on = ask(&top, &["symbolic-ref", "--short", "HEAD"]).await.unwrap_or_default();
        let usual = ["main", "master", &on].into_iter().find(|b| list.lines().any(|l| l == format!("refs/heads/{b}")));
        if let Some(b) = usual {
            ask(&to, &["symbolic-ref", "HEAD", &format!("refs/heads/{b}")]).await?;
        }
        ask(&top, &["remote", "add", remote, &format!("https://github.com/{LOCAL_OWNER}/{name}.git")]).await?;
        Ok::<_, String>(list)
    };
    let list = match copy.await {
        Ok(l) => l,
        Err(e) => {
            // Made a moment ago, so there is nothing of value in it.
            let _ = std::fs::remove_dir_all(&to);
            let _ = set_place(&state.home, &name, None);
            state.local.lock().unwrap().remove(&name.to_ascii_lowercase());
            state.refs.lock().unwrap().remove(&name.to_ascii_lowercase());
            return Err(format!("Could not copy the project: {e}"));
        }
    };
    // As after a push: git knows what is there, and where plain `push` goes.
    let _ = ask(&top, &["fetch", "-q", "--no-tags", &there, &format!("+refs/heads/*:refs/remotes/{remote}/*")]).await;
    if !has("origin") {
        for b in list.lines().filter_map(|l| l.strip_prefix("refs/heads/")) {
            if ask(&top, &["config", &format!("branch.{b}.remote")]).await.is_err() {
                let _ = ask(&top, &["branch", "-q", &format!("--set-upstream-to={remote}/{b}"), b]).await;
            }
        }
    }
    look(state, &name).await;
    crate::runs::settle(state, &name, true).await;
    watch(state).await;
    Ok(name)
}

/// Sends a branch with the rest from now on, or keeps it here.
pub fn choose(state: &State, name: &str, how: &glp_core::BranchChoice) -> Result<(), String> {
    let forge = state.forge();
    let mut repo = forge.repo(name).map_err(|e| e.text)?;
    let known = forge.moved(name).into_iter().find(|b| b.name == how.name);
    if let Some(n) = known.as_ref().and_then(|b| b.needed).filter(|_| !how.goes) {
        return Err(format!("{} has to go along: pull request #{n} needs it.", how.name));
    }
    let there = || git_has(&forge.dir(name), &how.name);
    if known.is_none() && !how.goes && !there() {
        return Err(format!("There is no branch {}.", how.name));
    }
    repo.stays.retain(|b| *b != how.name);
    if !how.goes {
        repo.stays.push(how.name.clone());
    }
    forge.save_repo(&repo).map_err(|e| e.text)
}

fn git_has(dir: &Path, branch: &str) -> bool {
    crate::forge::git(dir, &["show-ref", "--verify", "-q", &format!("refs/heads/{branch}")]).is_ok()
}

/// Puts a repository on the list again, with the issues it had.
async fn back(state: &Arc<State>, p: Place) -> Result<String, String> {
    let name = p.name.clone();
    set_place(&state.home, &name, Some(Place { removed: false, ..p }))?;
    look(state, &name).await;
    crate::runs::settle(state, &name, true).await;
    route(state).await?;
    watch(state).await;
    Ok(name)
}

/// Takes a repository off the list. Its folder stays as it is.
pub fn forget(state: &State, name: &str) -> Result<(), String> {
    let key = name.to_ascii_lowercase();
    let known = state.local.lock().unwrap().get(&key).cloned().ok_or(format!("There is no local repository {name}."))?;
    if state.plays.lock().unwrap().get(&key).is_some_and(|p| p.running) {
        return Err("It is being sent to GitHub now. Wait until that is done.".into());
    }
    let open: Vec<u64> = state.forge().runs(name).unwrap_or_default().iter().filter(|r| !r.done()).map(|r| r.id).collect();
    open.into_iter().for_each(|id| crate::runner::cancel(state, id));
    let gone = Place { name: known.name, path: dir(&state.home, name), in_place: known.in_place, removed: true };
    set_place(&state.home, name, Some(gone))?;
    state.local.lock().unwrap().remove(&key);
    state.refs.lock().unwrap().remove(&key);
    state.there.lock().unwrap().remove(&key);
    Ok(())
}

/// What a project's settings say about its remotes.
#[derive(Default)]
struct Remotes {
    /// Names, in git's order, and addresses.
    all: Vec<(String, String)>,
    push_default: String,
    /// Branch, `remote` or `pushremote`, and the name.
    branches: Vec<(String, String, String)>,
    /// gh knows which one to use.
    gh_told: bool,
}

impl Remotes {
    fn read(listed: &str) -> Self {
        let mut r = Self::default();
        for (key, value) in listed.lines().filter_map(|l| l.split_once(' ')) {
            if key == "remote.pushdefault" {
                r.push_default = value.into();
            } else if let Some(name) = key.strip_prefix("remote.").and_then(|k| k.strip_suffix(".url")) {
                r.all.push((name.into(), value.into()));
            } else if key.ends_with(".gh-resolved") {
                r.gh_told = true;
            } else if let Some((branch, what)) = key.strip_prefix("branch.").and_then(|k| k.rsplit_once('.'))
                && ["remote", "pushremote"].contains(&what)
            {
                r.branches.push((branch.into(), what.into(), value.into()));
            }
        }
        r
    }

    /// The one for the local repository, and the one for GitHub.
    fn sides(&self, repo: &str) -> (String, String) {
        let ours = format!("/{LOCAL_OWNER}/{repo}").to_lowercase();
        let is_ours = |url: &str| url.to_lowercase().trim_end_matches(".git").ends_with(&ours);
        let here = self.all.iter().find(|(_, url)| is_ours(url));
        let mut others: Vec<_> = self.all.iter().filter(|(_, url)| url.to_lowercase().contains("github.com") && !url.contains(LOCAL_OWNER)).collect();
        others.sort_by_key(|(name, _)| name != "origin");
        let name = |r: Option<&(String, String)>| r.map(|r| r.0.clone()).unwrap_or_default();
        (name(here), name(others.first().copied()))
    }

    /// The repository on GitHub that `origin` stands for.
    fn origin(&self) -> Option<String> {
        on_github(&self.all.iter().find(|r| r.0 == "origin")?.1)
    }

    /// Where a push from this branch goes, by git's own rules.
    fn push(&self, branch: &str) -> &str {
        let of = |what: &str| self.branches.iter().rfind(|b| b.0 == branch && b.1 == what).map(|b| b.2.as_str());
        let default = Some(self.push_default.as_str()).filter(|d| !d.is_empty());
        let only = if let [(name, _)] = &self.all[..] { name } else { "origin" };
        of("pushremote").or(default).or_else(|| of("remote")).unwrap_or(only)
    }
}

const REMOTES: [&str; 3] = ["config", "--get-regexp", r"^(remote\..*\.(url|gh-resolved)|remote\.pushdefault|branch\..*\.(remote|pushremote))$"];

/// `owner/name`, if it is an address on GitHub.
fn on_github(url: &str) -> Option<String> {
    let at = url.to_ascii_lowercase().find("github.com")?;
    let path = url[at + "github.com".len()..].trim_end_matches('/');
    let (rest, name) = path.strip_suffix(".git").unwrap_or(path).rsplit_once('/')?;
    let owner = rest.rsplit(['/', ':']).next()?;
    (good(owner) && good(name) && !owner.eq_ignore_ascii_case(LOCAL_OWNER)).then(|| format!("{owner}/{name}"))
}

/// The folder someone works in, and its remotes.
async fn workplace(state: &State, name: &str) -> Option<(PathBuf, Remotes)> {
    let path = PathBuf::from(state.local.lock().unwrap().get(&name.to_ascii_lowercase())?.project.as_ref()?.path.clone());
    let listed = run(git().arg("-C").arg(&path).args(REMOTES)).await.ok()?;
    Some((path, Remotes::read(&String::from_utf8_lossy(&listed))))
}

/// Where Push all goes, if the project says so.
pub async fn origin(state: &State, name: &str) -> Option<String> {
    workplace(state, name).await?.1.origin()
}

/// Makes `origin` stand for the repository on GitHub, when the project has none
/// there. gh calls a new repository `origin`, also one that stays here. Push and
/// pull go on where they went, under the name `local`.
pub async fn give_origin(state: &State, name: &str, url: &str) -> Result<(), String> {
    let Some((path, set)) = workplace(state, name).await else { return Ok(()) };
    let (mut here, _) = set.sides(name);
    let has = |n: &str| set.all.iter().any(|r| r.0 == n);
    if here.is_empty() || (has("origin") && here != "origin") {
        return Ok(());
    }
    let ask = async |args: &[&str]| run(git().arg("-C").arg(&path).args(args)).await.map(drop);
    if here == "origin" {
        let new = ["local", "local-pc"].into_iter().find(|n| !has(n)).ok_or("The project has no free name for a remote.")?;
        ask(&["remote", "rename", "origin", new]).await?;
        if set.push_default == "origin" {
            ask(&["config", "--local", "remote.pushDefault", new]).await?;
        }
        here = new.into();
    }
    // Without this, gh would take the new one from now on.
    if !set.gh_told {
        ask(&["config", "--local", &format!("remote.{here}.gh-resolved"), "base"]).await?;
    }
    ask(&["remote", "add", "origin", url]).await
}

/// Learns which folder a repository made by gh belongs to.
async fn link(state: &State, name: &str) {
    if state.local.lock().unwrap().get(&name.to_ascii_lowercase()).is_none_or(|r| r.project.is_some()) {
        return;
    }
    let callers = state.callers.lock().unwrap().clone();
    let full = format!("/{LOCAL_OWNER}/{name}");
    if let Some(root) = callers.iter().rev().find_map(|c| crate::caller::checkout(c, &full)) {
        let _ = run(git().args(at(&dir(&state.home, name))).args(["config", "glp.project", &root])).await;
        look(state, name).await;
        watch(state).await;
    }
}

/// Makes push and pull in the project use this computer, or GitHub again. Only
/// changes the project's own settings.
pub async fn first(state: &State, name: &str, on: bool) -> Result<(), String> {
    let known = state.local.lock().unwrap().get(&name.to_ascii_lowercase()).cloned().ok_or(format!("There is no local repository {name}."))?;
    let path = known.project.map(|p| p.path).ok_or("This repository has no project folder in the list. Add the project first.")?;
    let ask = async |args: &[&str]| run(git().arg("-C").arg(&path).args(args)).await.map(|o| String::from_utf8_lossy(&o).into_owned());
    let set = Remotes::read(&ask(&REMOTES).await?);
    let (here, hub) = set.sides(name);
    if here.is_empty() || hub.is_empty() {
        return Err("The project needs a remote for this repository and one for GitHub to choose between.".into());
    }
    let (from, to) = if on { (&hub, &here) } else { (&here, &hub) };
    for (branch, what, _) in set.branches.iter().filter(|b| b.2 == *from) {
        ask(&["config", "--local", &format!("branch.{branch}.{what}"), to]).await?;
    }
    // Branches that are yet to come follow this.
    if on {
        ask(&["config", "--local", "remote.pushDefault", to]).await?;
    } else if set.push_default == *from {
        ask(&["config", "--local", "--unset-all", "remote.pushDefault"]).await?;
    }
    watch(state).await;
    Ok(())
}

/// Looks at the folders people work in. Reads only.
pub async fn watch(state: &State) {
    let all: Vec<LocalRepo> = state.local.lock().unwrap().values().filter(|r| r.project.is_some()).cloned().collect();
    for r in all {
        let key = r.name.to_ascii_lowercase();
        let mut p = Project { path: r.project.unwrap().path, ..Default::default() };
        let ask = async |args: &[&str]| {
            // Without this, git could get in the way of a commit going on.
            let mut cmd = git();
            cmd.arg("--no-optional-locks").arg("-C").arg(&p.path).args(args);
            let out = tokio::time::timeout(std::time::Duration::from_secs(20), run(&mut cmd)).await.ok()?.ok()?;
            Some(String::from_utf8_lossy(&out).into_owned())
        };
        match ask(&["status", "--porcelain=v2", "--branch"]).await {
            Some(s) => {
                let head = |k: &str| s.lines().find_map(|l| l.strip_prefix(k)).unwrap_or("").to_owned();
                let (oid, changed) = (head("# branch.oid "), s.lines().filter(|l| !l.starts_with('#')).count());
                let there: Vec<String> = state.refs.lock().unwrap().get(&key).into_iter().flat_map(|r| r.values().take(300).cloned()).collect();
                let mut args = vec!["rev-list", "--count", "--ignore-missing", &oid, "--not"];
                args.extend(there.iter().map(String::as_str));
                let ahead = if oid.starts_with('(') { None } else { ask(&args).await };
                (p.branch, p.changed) = (head("# branch.head "), changed);
                p.ahead = ahead.and_then(|n| n.trim().parse().ok()).unwrap_or(0);
                let set = Remotes::read(&ask(&REMOTES).await.unwrap_or_default());
                (p.here, p.hub) = set.sides(&r.name);
                p.origin = set.origin().unwrap_or_default();
                p.pushes_here = !p.here.is_empty() && set.push(&p.branch) == p.here;
            }
            None => p.missing = true,
        }
        if let Some(r) = state.local.lock().unwrap().get_mut(&key) {
            if !p.origin.is_empty() {
                r.outbox.target = p.origin.clone();
            }
            r.project = Some(p);
        }
    }
}

/// Only while the app asks, so that nothing reads the disk for nobody.
pub async fn keep_watching(state: Arc<State>) {
    loop {
        if now() - *state.app_seen.lock().unwrap() < 5.0 {
            watch(&state).await;
        }
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}

/// Reads what the app shows about one repository.
pub async fn look(state: &State, name: &str) {
    let folder = name.to_ascii_lowercase();
    let (dir, spot) = (&dir(&state.home, name), place(name));
    if !dir.exists() {
        if let Some(p) = spot.filter(|p| !p.removed) {
            let gone = LocalRepo { name: p.name, path: p.path.display().to_string(), in_place: p.in_place, missing: true, ..Default::default() };
            state.local.lock().unwrap().insert(folder, gone);
        }
        return;
    }
    let ask = async |args: &[&str]| {
        let out = run(git().args(at(dir)).args(args)).await.ok()?;
        Some(String::from_utf8_lossy(&out).trim().to_owned())
    };
    let format = "--format=%(refname:short)%09%(committerdate:unix)%09%(subject)";
    let list = ask(&["for-each-ref", "--sort=-committerdate", format, "refs/heads"]).await.unwrap_or_default();
    let branches: Vec<Vec<&str>> = list.lines().map(|l| l.splitn(3, '\t').collect()).collect();
    if ask(&["rev-parse", "-q", "--verify", "HEAD"]).await.is_none()
        && let Some(newest) = branches.first()
    {
        // The first push decides which branch a clone starts on.
        let usual = ["main", "master"].into_iter().find(|n| branches.iter().any(|b| b[0] == *n));
        ask(&["symbolic-ref", "HEAD", &format!("refs/heads/{}", usual.unwrap_or(newest[0]))]).await;
    }
    let name = ask(&["config", "glp.name"]).await;
    let newest = |i: usize| branches.first().and_then(|b| b.get(i)).copied().unwrap_or("");
    let branch = if branches.is_empty() { None } else { ask(&["symbolic-ref", "--short", "HEAD"]).await };
    let project = ask(&["config", "glp.project"]).await.filter(|p| !p.is_empty());
    // Kept locked until it is stored, so that nothing newer gets overwritten.
    let forge = state.forge();
    if let Err(e) = forge.begin_journal(&folder) {
        eprintln!("{folder}: {}", e.text);
    }
    let flows = forge.repo(&folder).map(|r| crate::runs::flows(&forge, &r)).unwrap_or_default();
    let mut repo = LocalRepo {
        items: forge.summary(&folder),
        outbox: {
            let (upstream, public) = forge.repo(&folder).map(|r| (r.upstream, r.visibility == "PUBLIC")).unwrap_or_default();
            let steps = forge.steps(&folder).map(|s| s.0).unwrap_or_default();
            crate::play::outbox(state, &folder, upstream, public, &steps, forge.moved(&folder))
        },
        run_workflows: forge.repo(&folder).is_ok_and(|r| r.workflows),
        workflows: flows.len(),
        flows,
        runs: forge.run_summary(&folder),
        name: name.unwrap_or_else(|| folder.clone()),
        path: dir.display().to_string(),
        branch,
        branches: branches.len(),
        updated: newest(1).parse().unwrap_or(0.0),
        subject: newest(2).to_owned(),
        in_place: spot.is_some_and(|p| p.in_place),
        ..Default::default()
    };
    crate::there::put(state, &mut repo);
    let mut all = state.local.lock().unwrap();
    // What was seen in the project stays until it is looked at again.
    let project = project.map(|path| match all.get(&folder).and_then(|r| r.project.clone()) {
        Some(p) if p.path == path => p,
        _ => Project { path, ..Default::default() },
    });
    if let Some(p) = project.as_ref().filter(|p| !p.origin.is_empty()) {
        repo.outbox.target = p.origin.clone();
    }
    all.insert(folder, LocalRepo { project, ..repo });
}

/// After a push: pull requests follow their branches.
pub async fn pushed(state: &Arc<State>, name: &str, quiet: bool) {
    let (s, n) = (state.clone(), name.to_owned());
    let _ = tokio::task::spawn_blocking(move || s.forge().after_push(&n)).await;
    // First, because it settles which branch is the default one.
    look(state, name).await;
    crate::runs::settle(state, name, quiet).await;
    look(state, name).await;
    link(state, name).await;
}

/// Answers gh. One request at a time, so changes never cross.
pub async fn gh(state: &Arc<State>, method: String, path: String, accept: String, body: bytes::Bytes, quiet: bool) -> Answer {
    let s = state.clone();
    let names = state.local.lock().unwrap().values().map(|r| r.name.clone()).collect();
    let work = move || {
        let rt = tokio::runtime::Handle::current();
        let make = |name: &str| rt.block_on(create(&s, name));
        let forge = s.forge();
        let mut api = Api { forge: &forge, make: &make, names, touched: vec![], launch: vec![], cancel: vec![] };
        let answer = match path.split('?').next() {
            Some("/graphql") => api.graphql(&body),
            _ => api.rest(&method, &path, &accept, &body),
        };
        (answer, api.touched, api.launch, api.cancel)
    };
    match tokio::task::spawn_blocking(work).await {
        Ok((answer, touched, launch, cancel)) => {
            cancel.into_iter().for_each(|id| crate::runner::cancel(state, id));
            launch.into_iter().for_each(|id| crate::runner::launch(state, id));
            for name in touched {
                crate::runs::settle(state, &name, quiet).await;
                look(state, &name).await;
            }
            answer
        }
        Err(_) => Answer { status: 500, kind: "application/json", body: br#"{"message":"GH Local Proxy ran into a problem"}"#.to_vec(), more: false },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_on_github() {
        for a in ["git@github.com:o/r.git", "https://github.com/o/r", "ssh://git@github.com/o/r.git", "ssh://git@ssh.github.com:443/o/r.git", "https://x@github.com/o/r/"] {
            assert_eq!(on_github(a).as_deref(), Some("o/r"), "{a}");
        }
        for a in ["https://github.com/local.pc/r.git", "https://gitlab.com/o/r.git", "../r.git", "https://github.com/r", ""] {
            assert_eq!(on_github(a), None, "{a}");
        }
    }
}
