//! Workflow files: what starts them and which jobs they have.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub struct Flow {
    pub name: String,
    pub doc: Value,
}

/// Something that can start a workflow.
#[derive(Default)]
pub struct Happened {
    /// `push` or `pull_request`.
    pub event: &'static str,
    /// Branch or tag. For a pull request the branch it goes to.
    pub name: String,
    pub tag: bool,
    /// For pull requests, such as `opened`.
    pub action: String,
    pub files: Vec<String>,
}

fn strings(v: &Value) -> Vec<String> {
    match v {
        Value::Array(a) => a.iter().map(crate::expr::text).collect(),
        Value::Null => vec![],
        v => vec![crate::expr::text(v)],
    }
}

pub fn read(path: &str, text: &str) -> Result<Flow, String> {
    // YAML 1.1 would read the key `on` as true.
    let options = serde_saphyr::options! { strict_booleans: true, emit_comments: false };
    let doc: Value = serde_saphyr::from_str_with_options(text, options).map_err(|e| e.to_string())?;
    if doc["on"].is_null() {
        return Err("It has no 'on:', which says when to run.".into());
    }
    let jobs = doc["jobs"].as_object().filter(|j| !j.is_empty()).ok_or("It has no 'jobs:'.")?;
    for (key, job) in jobs {
        if job["uses"].is_null() && job["steps"].as_array().is_none_or(|s| s.is_empty()) {
            return Err(format!("Job '{key}' has no 'steps:'."));
        }
        for (i, s) in job["steps"].as_array().into_iter().flatten().enumerate() {
            if s["run"].is_null() == s["uses"].is_null() {
                return Err(format!("Step {} of job '{key}' needs either 'run:' or 'uses:'.", i + 1));
            }
        }
        if let Some(n) = needs(job).iter().find(|n| !jobs.contains_key(*n)) {
            return Err(format!("Job '{key}' needs '{n}', which does not exist."));
        }
    }
    let flow = Flow { name: doc["name"].as_str().unwrap_or(path).to_owned(), doc };
    let circle = flow.jobs().map(|(k, _)| k.clone()).find(|k| flow.ancestors(k).contains(k));
    match circle {
        Some(k) => Err(format!("Job '{k}' waits for itself.")),
        None => Ok(flow),
    }
}

pub fn needs(job: &Value) -> Vec<String> {
    strings(&job["needs"])
}

impl Flow {
    pub fn jobs(&self) -> impl Iterator<Item = (&String, &Value)> {
        self.doc["jobs"].as_object().into_iter().flatten()
    }

    /// All jobs that come before this one.
    pub fn ancestors(&self, key: &str) -> Vec<String> {
        let mut found = needs(&self.doc["jobs"][key]);
        let mut i = 0;
        while i < found.len() {
            for n in needs(&self.doc["jobs"][&found[i]]) {
                if !found.contains(&n) {
                    found.push(n);
                }
            }
            i += 1;
        }
        found
    }

    /// The settings of a trigger, or none if the file does not have it.
    pub fn on(&self, event: &str) -> Option<Value> {
        match &self.doc["on"] {
            Value::Object(o) => o.get(event).map(|v| if v.is_object() { v.clone() } else { json!({}) }),
            v => strings(v).iter().any(|e| e == event).then(|| json!({})),
        }
    }

    pub fn wants(&self, h: &Happened) -> bool {
        let Some(on) = self.on(h.event) else { return false };
        let has = |k: &str| !on[k].is_null();
        let pass = |only: &str, ignore: &str, names: &[&str]| {
            let only_hit = !has(only) || names.iter().any(|n| listed(&strings(&on[only]), n));
            let ignored = has(ignore) && names.iter().all(|n| listed(&strings(&on[ignore]), n));
            only_hit && !ignored
        };
        if h.event == "pull_request" {
            let types = strings(&on["types"]);
            let usual = matches!(h.action.as_str(), "opened" | "synchronize" | "reopened");
            if if types.is_empty() { !usual } else { !types.contains(&h.action) } {
                return false;
            }
        }
        let branches = has("branches") || has("branches-ignore");
        let tags = has("tags") || has("tags-ignore");
        if h.tag {
            return (tags || !branches) && pass("tags", "tags-ignore", &[&h.name]);
        }
        let files: Vec<&str> = h.files.iter().map(String::as_str).collect();
        (branches || !tags) && pass("branches", "branches-ignore", &[&h.name]) && pass("paths", "paths-ignore", &files)
    }
}

/// The last pattern that fits decides; `!` takes back.
fn listed(patterns: &[String], name: &str) -> bool {
    patterns.iter().fold(false, |hit, p| match p.strip_prefix('!') {
        Some(p) => hit && !fits(p, name),
        None => hit || fits(p, name),
    })
}

/// `*` stops at slashes, `**` does not. `?` and `+` repeat what is before.
pub fn fits(pattern: &str, name: &str) -> bool {
    fn go(p: &[char], n: &[char], budget: &mut u32) -> bool {
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        if p.is_empty() {
            return n.is_empty();
        }
        if p.starts_with(&['*', '*', '/']) {
            return go(&p[3..], n, budget) || n.iter().enumerate().any(|(i, c)| *c == '/' && go(&p[3..], &n[i + 1..], budget));
        }
        if p.starts_with(&['*', '*']) {
            return (0..=n.len()).any(|i| go(&p[2..], &n[i..], budget));
        }
        if p[0] == '*' {
            let end = n.iter().position(|c| *c == '/').unwrap_or(n.len());
            return (0..=end).any(|i| go(&p[1..], &n[i..], budget));
        }
        // One character, or a set such as [a-z].
        let (size, hit): (usize, Box<dyn Fn(char) -> bool>) = match p[0] {
            '[' if p.contains(&']') => {
                let end = p.iter().position(|c| *c == ']').unwrap();
                let set = p[1..end].to_vec();
                let within = move |c: char| {
                    let mut i = 0;
                    while i < set.len() {
                        if set.get(i + 1) == Some(&'-') && i + 2 < set.len() {
                            if (set[i]..=set[i + 2]).contains(&c) {
                                return true;
                            }
                            i += 3;
                        } else if set[i] == c {
                            return true;
                        } else {
                            i += 1;
                        }
                    }
                    false
                };
                (end + 1, Box::new(within))
            }
            '\\' if p.len() > 1 => {
                let want = p[1];
                (2, Box::new(move |c| c == want))
            }
            want => (1, Box::new(move |c| c == want)),
        };
        let first = n.first().is_some_and(|c| hit(*c));
        match p.get(size) {
            Some('?') => go(&p[size + 1..], n, budget) || (first && go(&p[size + 1..], &n[1..], budget)),
            Some('+') => (1..=n.len()).take_while(|i| hit(n[i - 1])).any(|i| go(&p[size + 1..], &n[i..], budget)),
            _ => first && go(&p[size..], &n[1..], budget),
        }
    }
    let list = |s: &str| s.chars().collect::<Vec<_>>();
    go(&list(pattern), &list(name), &mut 200_000)
}

/// All combinations of a matrix, already worked out. One empty one without.
pub fn combinations(matrix: &Value) -> Result<Vec<Map<String, Value>>, String> {
    let Some(m) = matrix.as_object() else { return Ok(vec![Map::new()]) };
    let axes: Vec<(&String, &Vec<Value>)> = m
        .iter()
        .filter(|(k, _)| *k != "include" && *k != "exclude")
        .map(|(k, v)| v.as_array().map(|v| (k, v)).ok_or(format!("The matrix value '{k}' is not a list.")))
        .collect::<Result<_, _>>()?;
    let list = |k: &str| m.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
    let mut all = if axes.is_empty() { vec![] } else { vec![Map::new()] };
    for (k, values) in &axes {
        let with = |c: &Map<String, Value>, v: &Value| {
            let mut c = c.clone();
            c.insert((*k).clone(), v.clone());
            c
        };
        all = all.iter().flat_map(|c| values.iter().map(|v| with(c, v)).collect::<Vec<_>>()).collect();
        if all.len() > 256 {
            return Err("The matrix makes more than 256 jobs.".into());
        }
    }
    let gone = list("exclude");
    all.retain(|c| !gone.iter().any(|e| e.as_object().is_some_and(|e| e.iter().all(|(k, v)| c.get(k) == Some(v)))));
    let plain = all.clone();
    for extra in list("include") {
        let Some(extra) = extra.as_object() else { return Err("'include' needs named values.".into()) };
        let mut used = false;
        for (c, before) in all.iter_mut().zip(&plain) {
            if extra.iter().all(|(k, v)| before.get(k).is_none_or(|b| b == v)) {
                c.extend(extra.clone());
                used = true;
            }
        }
        if !used {
            all.push(extra.clone());
        }
    }
    if all.is_empty() { Err("The matrix is empty.".into()) } else { Ok(all) }
}

/// All files below a folder, with `/` in their relative names.
pub fn walk(root: &Path) -> Vec<(String, PathBuf)> {
    let (mut out, mut todo) = (Vec::new(), vec![(String::new(), root.to_owned())]);
    while let Some((name, dir)) = todo.pop() {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let child = format!("{name}{}", e.file_name().to_string_lossy());
            // Links are left out: they can lead anywhere, and in circles.
            match e.file_type() {
                Ok(t) if t.is_dir() => todo.push((child + "/", e.path())),
                Ok(t) if t.is_file() => out.push((child, e.path())),
                _ => {}
            }
        }
    }
    out.sort();
    out
}

pub fn hash_files(root: &Path, patterns: &[String]) -> String {
    let patterns: Vec<String> = patterns.iter().flat_map(|p| p.lines()).map(|p| p.trim().trim_start_matches("./").to_owned()).collect();
    let mut all = Sha256::new();
    let mut any = false;
    for (_, path) in walk(root).iter().filter(|(n, _)| listed(&patterns, n)) {
        if let Ok(data) = std::fs::read(path) {
            all.update(Sha256::digest(&data));
            any = true;
        }
    }
    if any { all.finalize().iter().map(|b| format!("{b:02x}")).collect() } else { String::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flow(on: &str) -> Flow {
        read("x.yml", &format!("on: {on}\njobs: {{a: {{runs-on: x, steps: [{{run: ls}}]}}}}")).unwrap()
    }

    #[test]
    fn triggers() {
        let push = |name: &str, tag, files: &[&str]| Happened {
            event: "push",
            name: name.into(),
            tag,
            files: files.iter().map(|f| f.to_string()).collect(),
            ..Default::default()
        };
        let pull = |action: &str| Happened { event: "pull_request", name: "main".into(), action: action.into(), ..Default::default() };
        let f = flow("[push, pull_request]");
        assert!(f.wants(&push("x", false, &[])) && f.wants(&push("v1", true, &[])) && f.wants(&pull("opened")) && !f.wants(&pull("closed")));
        let f = flow("{push: {branches: [main, 'rel/**', '!rel/old'], paths: ['src/**', '**.md']}}");
        assert!(f.wants(&push("main", false, &["src/a/b.rs"])));
        assert!(f.wants(&push("rel/1/2", false, &["README.md"])));
        assert!(!f.wants(&push("rel/old", false, &["src/x"])));
        assert!(!f.wants(&push("main", false, &["docs/x.txt"])));
        assert!(!f.wants(&push("v1", true, &["src/x"])));
        assert!(!f.wants(&pull("opened")));
        let f = flow("{push: {tags: ['v[0-9]+.*']}}");
        assert!(f.wants(&push("v12.3", true, &[])) && !f.wants(&push("vx.3", true, &[])) && !f.wants(&push("main", false, &[])));
        let f = flow("{push: {paths-ignore: ['docs/**']}}");
        assert!(!f.wants(&push("main", false, &["docs/a"])) && f.wants(&push("main", false, &["docs/a", "b"])));
        assert!(flow("{pull_request: {types: [closed]}}").wants(&pull("closed")));
        assert!(flow("workflow_dispatch").on("workflow_dispatch").is_some());
    }

    #[test]
    fn mistakes_in_files() {
        for (text, says) in [
            ("jobs: {a: {steps: [{run: x}]}}", "'on:'"),
            ("on: push", "'jobs:'"),
            ("on: push\njobs: {a: {runs-on: x}}", "'steps:'"),
            ("on: push\njobs: {a: {needs: b, steps: [{run: x}]}}", "'b'"),
            ("on: push\njobs: {a: {needs: a, steps: [{run: x}]}}", "itself"),
            ("on: push\njobs: {a: {steps: [{name: x}]}}", "either"),
        ] {
            let e = read("x.yml", text).err().unwrap();
            assert!(e.contains(says), "{e}");
        }
        assert!(read("x.yml", "on: [push\njobs:").is_err());
    }

    #[test]
    fn matrices() {
        let m = json!({ "os": ["a", "b"], "n": [1, 2], "exclude": [{ "os": "b", "n": 1 }], "include": [{ "n": 2, "x": true }, { "os": "c" }] });
        let all = combinations(&m).unwrap();
        let shown: Vec<String> = all.iter().map(|c| Value::Object(c.clone()).to_string()).collect();
        assert_eq!(shown, [r#"{"os":"a","n":1}"#, r#"{"os":"a","n":2,"x":true}"#, r#"{"os":"b","n":2,"x":true}"#, r#"{"os":"c"}"#]);
        assert_eq!(combinations(&Value::Null).unwrap().len(), 1);
        assert!(combinations(&json!({ "a": "x" })).is_err());
    }
}
