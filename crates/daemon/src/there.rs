//! Which workflows GitHub runs for a repository that is here too.

use crate::state::{State, random_token};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

/// What is known about one repository on GitHub.
#[derive(Default)]
pub struct There {
    /// By path, whether GitHub runs it.
    pub flows: HashMap<String, bool>,
    asking: usize,
    error: Option<String>,
}

pub fn put(state: &State, repo: &mut glp_core::LocalRepo) {
    let all = state.there.lock().unwrap();
    let Some(t) = all.get(&repo.name.to_ascii_lowercase()) else { return };
    (repo.flows_asking, repo.flows_error) = (t.asking > 0, t.error.clone());
    repo.flows.iter_mut().for_each(|f| f.github = t.flows.get(&f.path).copied());
}

/// Asks GitHub, or with `turn` switches one of them. Returns at once; the
/// caller has to look at the repository again.
pub fn ask(state: &Arc<State>, name: &str, turn: Option<(String, bool)>) -> Result<(), String> {
    let target = state.forge().repo(name).map_err(|e| e.text)?.upstream;
    if target.is_empty() {
        return if turn.is_some() { Err("This repository is not on GitHub yet.".into()) } else { Ok(()) };
    }
    let (state, name, key) = (state.clone(), name.to_owned(), name.to_ascii_lowercase());
    {
        let mut all = state.there.lock().unwrap();
        let t = all.entry(key.clone()).or_default();
        t.asking += 1;
        if turn.is_some() {
            t.error = None;
        }
    }
    tokio::spawn(async move {
        // On its own task, so that even a panic ends in an answer.
        let work = tokio::spawn({
            let (state, turn) = (state.clone(), turn.clone());
            async move {
                // One after the other, so that an old answer never hides a new one.
                let _turn = state.there_turn.lock().await;
                let limit = Duration::from_secs(40);
                tokio::time::timeout(limit, go(&state, &target, turn)).await.unwrap_or(Err("GitHub took too long.".into()))
            }
        });
        let result = work.await.unwrap_or(Err("GH Local Proxy ran into a problem.".into()));
        {
            let mut all = state.there.lock().unwrap();
            let t = all.entry(key).or_default();
            t.asking -= 1;
            match (result, turn) {
                (Ok(_), Some((path, on))) => drop(t.flows.insert(path, on)),
                (Ok(flows), None) => t.flows = flows,
                (Err(e), Some((path, _))) => t.error = Some(format!("{}: {e}", path.rsplit('/').next().unwrap_or(&path))),
                // Without internet there is nothing to say.
                (Err(_), None) => {}
            }
        }
        crate::local::look(&state, &name).await;
    });
    Ok(())
}

async fn go(state: &Arc<State>, target: &str, turn: Option<(String, bool)>) -> Result<HashMap<String, bool>, String> {
    let current = tokio::task::spawn_blocking(glp_core::route::current).await.ok().flatten();
    let routed = current.is_some_and(|p| p == state.socket);
    let Some((path, on)) = turn else {
        let all = crate::play::api(state, routed, "", "GET", &format!("repos/{target}/actions/workflows?per_page=100"), None).await.map_err(|(_, e)| e)?;
        let each = all["workflows"].as_array().ok_or("GitHub gave no list of workflows.")?;
        return Ok(each.iter().filter_map(|w| Some((w["path"].as_str()?.to_owned(), w["state"] == "active"))).collect());
    };
    let file: String = path.rsplit('/').next().unwrap_or("").bytes().map(|b| match b {
        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'_' | b'-' => (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect();
    // The person switched it just now, so it need not wait for approval.
    let pass = random_token();
    let _pass = Pass::new(state, &pass);
    let how = if on { "enable" } else { "disable" };
    match crate::play::api(state, routed, &pass, "PUT", &format!("repos/{target}/actions/workflows/{file}/{how}"), None).await {
        Ok(_) => Ok(HashMap::new()),
        Err((Some(404), _)) => Err(format!("{target} has no such workflow yet, or your login may not change it.")),
        Err((_, e)) => Err(e),
    }
}

/// Good for as long as it is held.
struct Pass<'a>(&'a State, &'a str);

impl<'a> Pass<'a> {
    fn new(state: &'a State, pass: &'a str) -> Self {
        state.passes.lock().unwrap().insert(pass.to_owned());
        Self(state, pass)
    }
}

impl Drop for Pass<'_> {
    fn drop(&mut self) {
        self.0.passes.lock().unwrap().remove(self.1);
    }
}

pub type Passes = HashSet<String>;
