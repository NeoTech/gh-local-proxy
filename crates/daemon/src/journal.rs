//! What happened in a local repository, as events that are never changed, and
//! how far those were played back to GitHub. The events are worked out from
//! what a change did, so it does not matter which command or program made it.

use crate::forge::{Forge, Item, Res, git, sql};
use glp_core::{OutBranch, PushChange, now};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub const TABLES: &str = "
    CREATE TABLE IF NOT EXISTS event(seq INTEGER PRIMARY KEY AUTOINCREMENT, repo TEXT NOT NULL, at REAL NOT NULL, json TEXT NOT NULL);
    CREATE INDEX IF NOT EXISTS event_repo ON event(repo, seq);
    CREATE TABLE IF NOT EXISTS seen(repo TEXT PRIMARY KEY, json TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS played(seq INTEGER PRIMARY KEY, repo TEXT NOT NULL, done INTEGER NOT NULL, json TEXT NOT NULL);";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "event")]
pub enum Act {
    /// Branches and tags that moved, came or went.
    Refs { changes: Vec<PushChange> },
    Create { number: u64, title: String, body: String, labels: Vec<String>, assignees: Vec<String>, pull: Option<Branches> },
    Edit { number: u64, title: Option<String>, body: Option<String>, labels: Option<Vec<String>>, assignees: Option<Vec<String>>, base: Option<String>, draft: Option<bool> },
    Comment { number: u64, id: u64, body: String },
    CommentEdit { number: u64, id: u64, body: String },
    CommentDelete { number: u64, id: u64 },
    Review { number: u64, state: String, body: String },
    State { number: u64, open: bool, reason: String, pull: bool },
    /// The base branch moved in the `Refs` before this.
    Merged { number: u64, commit: String, head: String },
    Delete { number: u64 },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Branches {
    pub base: String,
    pub head: String,
    pub draft: bool,
}

impl Act {
    pub fn number(&self) -> Option<u64> {
        match self {
            Self::Refs { .. } => None,
            Self::Create { number, .. }
            | Self::Edit { number, .. }
            | Self::Comment { number, .. }
            | Self::CommentEdit { number, .. }
            | Self::CommentDelete { number, .. }
            | Self::Review { number, .. }
            | Self::State { number, .. }
            | Self::Merged { number, .. }
            | Self::Delete { number } => Some(*number),
        }
    }

    /// For the list of what waits.
    pub fn words(&self) -> String {
        match self {
            Self::Refs { changes } => {
                let name = |c: &PushChange| c.name.trim_start_matches("refs/heads/").trim_start_matches("refs/").to_owned();
                let verb = if changes.iter().all(|c| none(&c.new)) { "Delete" } else { "Push" };
                let names: Vec<_> = changes.iter().take(4).map(name).collect();
                let more = if changes.len() > 4 { format!(" and {} more", changes.len() - 4) } else { String::new() };
                format!("{verb} {}{more}", names.join(", "))
            }
            Self::Create { number, title, pull, .. } => format!("{} #{number}: {title}", if pull.is_some() { "Pull request" } else { "Issue" }),
            Self::Edit { number, .. } => format!("Edit #{number}"),
            Self::Comment { number, .. } => format!("Comment on #{number}"),
            Self::CommentEdit { number, .. } => format!("Edit a comment on #{number}"),
            Self::CommentDelete { number, .. } => format!("Delete a comment on #{number}"),
            Self::Review { number, .. } => format!("Review #{number}"),
            Self::State { number, open, .. } => format!("{} #{number}", if *open { "Reopen" } else { "Close" }),
            Self::Merged { number, .. } => format!("Merge #{number}"),
            Self::Delete { number } => format!("Delete #{number}"),
        }
    }
}

pub fn none(id: &str) -> bool {
    id.bytes().all(|b| b == b'0')
}

/// What someone did to turn one into the other.
pub fn diff(old: Option<&Item>, new: &Item) -> Vec<Act> {
    let number = new.number;
    let Some(old) = old else {
        let pull = new.pull.as_ref().map(|p| Branches { base: p.base.clone(), head: p.head.clone(), draft: p.draft });
        let (title, body) = (new.title.clone(), new.body.clone());
        return vec![Act::Create { number, title, body, labels: new.labels.clone(), assignees: new.assignees.clone(), pull }];
    };
    let mut out = Vec::new();
    fn changed<T: Clone + PartialEq>(a: &T, b: &T) -> Option<T> {
        (a != b).then(|| b.clone())
    }
    let sides = old.pull.as_ref().zip(new.pull.as_ref());
    let edit = (
        changed(&old.title, &new.title),
        changed(&old.body, &new.body),
        changed(&old.labels, &new.labels),
        changed(&old.assignees, &new.assignees),
        sides.and_then(|(a, b)| changed(&a.base, &b.base)),
        sides.and_then(|(a, b)| changed(&a.draft, &b.draft)),
    );
    if edit != (None, None, None, None, None, None) {
        let (title, body, labels, assignees, base, draft) = edit;
        out.push(Act::Edit { number, title, body, labels, assignees, base, draft });
    }
    for c in &new.comments {
        match old.comments.iter().find(|o| o.id == c.id) {
            None => out.push(Act::Comment { number, id: c.id, body: c.body.clone() }),
            Some(o) if o.body != c.body => out.push(Act::CommentEdit { number, id: c.id, body: c.body.clone() }),
            _ => {}
        }
    }
    for c in old.comments.iter().filter(|o| new.comments.iter().all(|c| c.id != o.id)) {
        out.push(Act::CommentDelete { number, id: c.id });
    }
    if let Some((a, b)) = sides {
        for r in b.reviews.iter().filter(|r| a.reviews.iter().all(|o| o.id != r.id)) {
            out.push(Act::Review { number, state: r.state.clone(), body: r.body.clone() });
        }
        if a.merged.is_none() && b.merged.is_some() {
            out.push(Act::Merged { number, commit: b.merge_commit.clone(), head: b.head_oid.clone() });
            return out;
        }
    }
    if old.closed.is_some() != new.closed.is_some() || (new.closed.is_some() && old.reason != new.reason) {
        out.push(Act::State { number, open: new.closed.is_none(), reason: new.reason.clone(), pull: new.pull.is_some() });
    }
    out
}

/// All of it, or nothing. Can be used inside itself.
pub fn whole<T>(db: &Connection, work: impl FnOnce() -> Res<T>) -> Res<T> {
    db.execute_batch("SAVEPOINT whole").map_err(sql)?;
    let result = work();
    let end = if result.is_ok() { "RELEASE whole" } else { "ROLLBACK TO whole; RELEASE whole" };
    db.execute_batch(end).map_err(sql)?;
    result
}

/// How a step went. `real` is the number or id that GitHub gave.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Played {
    pub real: Option<u64>,
    pub skipped: bool,
    /// Branches of it that stayed here. They are not done.
    pub left: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Step {
    /// More than one for branches that moved several times in a row.
    pub seqs: Vec<i64>,
    pub act: Act,
    /// It was begun before, and how far it got.
    pub begun: Option<Played>,
    /// Branches that moved too, but stay here.
    pub left: Vec<String>,
}

/// What GitHub calls the things that have other numbers here.
#[derive(Clone, Debug, Default)]
pub struct Names {
    pub items: HashMap<u64, u64>,
    pub comments: HashMap<u64, u64>,
}

impl Names {
    /// Numbers in a text, such as "Fixes #3".
    pub fn text(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(at) = rest.find('#') {
            let free = !rest[..at].chars().next_back().is_some_and(|c| c.is_alphanumeric() || "_/&".contains(c));
            out += &rest[..=at];
            rest = &rest[at + 1..];
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            let ends = !rest[digits..].chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_');
            let real = rest[..digits].parse().ok().and_then(|n: u64| self.items.get(&n));
            if let Some(real) = real.filter(|_| free && ends) {
                out += &real.to_string();
                rest = &rest[digits..];
            }
        }
        out + rest
    }
}

pub fn write(db: &Connection, repo: &str, acts: &[Act]) -> Res<()> {
    for a in acts {
        let json = serde_json::to_string(a).unwrap();
        db.execute("INSERT INTO event(repo, at, json) VALUES(?1, ?2, ?3)", params![repo.to_ascii_lowercase(), now(), json]).map_err(sql)?;
    }
    Ok(())
}

fn steps_add(steps: &mut Vec<Step>, seq: i64, act: Act, begun: Option<Played>) {
    // Only where the branches ended up matters, if nothing came between.
    if let (Act::Refs { changes }, Some(Step { seqs, act: Act::Refs { changes: before }, .. })) = (&act, steps.last_mut()) {
        seqs.push(seq);
        for c in changes {
            match before.iter_mut().find(|b| b.name == c.name) {
                Some(b) => b.new = c.new.clone(),
                None => before.push(c.clone()),
            }
        }
        return;
    }
    steps.push(Step { seqs: vec![seq], act, begun, left: vec![] });
}

/// A pull request needs its branches there, so those go in any case.
fn branches(steps: &[Step], stays: &[String]) -> Vec<OutBranch> {
    let mut needed = HashMap::new();
    for s in steps {
        match &s.act {
            Act::Create { number, pull: Some(p), .. } => needed.extend([(p.base.clone(), *number), (p.head.clone(), *number)]),
            Act::Edit { number, base: Some(b), .. } => drop(needed.insert(b.clone(), *number)),
            Act::Merged { number, .. } => {
                // The merge arrives as a move of the base branch.
                let base = steps.iter().find_map(|s| match &s.act {
                    Act::Create { number: n, pull: Some(p), .. } if n == number => Some(p.base.clone()),
                    _ => None,
                });
                needed.extend(base.map(|b| (b, *number)));
            }
            _ => {}
        }
    }
    let moved = steps.iter().flat_map(|s| if let Act::Refs { changes } = &s.act { &changes[..] } else { &[] });
    let names: BTreeSet<&str> = moved.filter_map(|c| c.name.strip_prefix("refs/heads/")).collect();
    let one = |n: &str| OutBranch { name: n.into(), needed: needed.get(n).copied(), goes: needed.contains_key(n) || !stays.iter().any(|s| s == n) };
    names.into_iter().map(one).collect()
}

impl Forge {
    /// Writes down how branches and tags moved since the last look.
    pub fn note_refs(&self, repo: &str) -> Res<()> {
        let (key, dir) = (repo.to_ascii_lowercase(), self.dir(repo));
        // A folder that cannot be read is not one without branches.
        let Ok(list) = git(&dir, &["for-each-ref", "--format=%(refname) %(objectname)", "refs/heads", "refs/tags"]) else { return Ok(()) };
        let is: BTreeMap<String, String> = list.lines().filter_map(|l| l.split_once(' ')).map(|(n, o)| (n.to_owned(), o.to_owned())).collect();
        let was: Option<String> = self.db.query_row("SELECT json FROM seen WHERE repo = ?1", [&key], |r| r.get(0)).optional().map_err(sql)?;
        let was: BTreeMap<String, String> = was.and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default();
        if is == was {
            return Ok(());
        }
        let zero = "0".repeat(40);
        let names: BTreeSet<&String> = is.keys().chain(was.keys()).collect();
        let of = |all: &BTreeMap<String, String>, n: &str| all.get(n).unwrap_or(&zero).clone();
        let changes: Vec<_> =
            names.into_iter().map(|n| PushChange { name: n.clone(), old: of(&was, n), new: of(&is, n) }).filter(|c| c.old != c.new).collect();
        for c in changes.iter().filter(|c| !none(&c.new)) {
            // Holds on to the commits until they are on GitHub.
            let _ = git(&dir, &["update-ref", &format!("refs/glp/at/{}", c.new), &c.new]);
        }
        whole(&self.db, || {
            write(&self.db, &key, &[Act::Refs { changes }])?;
            let row = params![key, serde_json::to_string(&is).unwrap()];
            self.db.execute("INSERT OR REPLACE INTO seen(repo, json) VALUES(?1, ?2)", row).map(drop).map_err(sql)
        })
    }

    /// Gives a repository from before there were events a history that ends
    /// where it is now.
    pub fn begin_journal(&self, repo: &str) -> Res<()> {
        let key = repo.to_ascii_lowercase();
        let known = "SELECT EXISTS(SELECT 1 FROM seen WHERE repo = ?1) OR EXISTS(SELECT 1 FROM event WHERE repo = ?1)";
        let known: bool = self.db.query_row(known, [&key], |r| r.get(0)).map_err(sql)?;
        if known {
            return Ok(());
        }
        let mut items = self.items(&key)?;
        items.reverse();
        let mut acts = Vec::new();
        for i in items {
            let mut start = Item { number: i.number, title: i.title.clone(), body: i.body.clone(), labels: i.labels.clone(), assignees: i.assignees.clone(), pull: i.pull.clone(), ..Default::default() };
            let mut end = i.clone();
            // GitHub makes no pull request of what is merged already.
            if let Some(p) = i.pull.as_ref().filter(|_| i.state() != "OPEN") {
                let what = if p.merged.is_some() { "merged" } else { "closed" };
                start.body = format!("{}\n\n_This was a pull request from `{}` into `{}`, {what} before it came to GitHub._", i.body, p.head, p.base).trim().to_owned();
                (start.pull, end.pull) = (None, None);
                end.body = start.body.clone();
            } else if let Some(p) = &mut start.pull {
                p.reviews.clear();
            }
            acts.extend(diff(None, &start));
            acts.extend(diff(Some(&start), &end));
        }
        whole(&self.db, || {
            self.note_refs(&key)?;
            write(&self.db, &key, &acts)?;
            // Also when there was nothing at all.
            self.db.execute("INSERT OR IGNORE INTO seen(repo, json) VALUES(?1, '{}')", [&key]).map(drop).map_err(sql)
        })
    }

    /// What is not on GitHub yet and may go there, in order.
    pub fn steps(&self, repo: &str) -> Res<(Vec<Step>, Names)> {
        let (mut steps, names) = self.all_steps(repo)?;
        let stays: Vec<String> = branches(&steps, &self.stays(repo)).into_iter().filter(|b| !b.goes).map(|b| format!("refs/heads/{}", b.name)).collect();
        for s in &mut steps {
            if let Act::Refs { changes } = &mut s.act {
                s.left = changes.iter().filter(|c| stays.contains(&c.name)).map(|c| c.name.clone()).collect();
                changes.retain(|c| !stays.contains(&c.name));
            }
        }
        steps.retain(|s| !matches!(&s.act, Act::Refs { changes } if changes.is_empty()));
        Ok((steps, names))
    }

    fn stays(&self, repo: &str) -> Vec<String> {
        self.repo(repo).map(|r| r.stays).unwrap_or_default()
    }

    /// The branches that moved, and whether they go along.
    pub fn moved(&self, repo: &str) -> Vec<OutBranch> {
        self.all_steps(repo).map(|(steps, _)| branches(&steps, &self.stays(repo))).unwrap_or_default()
    }

    fn all_steps(&self, repo: &str) -> Res<(Vec<Step>, Names)> {
        let mut q = self
            .db
            .prepare_cached("SELECT e.seq, e.json, p.done, p.json FROM event e LEFT JOIN played p ON p.seq = e.seq WHERE e.repo = ?1 ORDER BY e.seq")
            .map_err(sql)?;
        let row = |r: &rusqlite::Row| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<bool>>(2)?, r.get::<_, Option<String>>(3)?));
        let rows = q.query_map([repo.to_ascii_lowercase()], row).map_err(sql)?;
        let (mut steps, mut names) = (Vec::<Step>::new(), Names::default());
        for row in rows {
            let (seq, json, done, how) = row.map_err(sql)?;
            let odd = |e: serde_json::Error| crate::forge::fail("INTERNAL", format!("Event {seq} cannot be read: {e}"));
            let mut act: Act = serde_json::from_str(&json).map_err(odd)?;
            let how: Option<Played> = how.and_then(|h| serde_json::from_str(&h).ok());
            if let Some(real) = how.as_ref().and_then(|h| h.real) {
                match &act {
                    Act::Create { number, .. } => drop(names.items.insert(*number, real)),
                    Act::Comment { id, .. } => drop(names.comments.insert(*id, real)),
                    _ => {}
                }
            }
            if done == Some(true) {
                let left = how.map(|h| h.left).unwrap_or_default();
                match &mut act {
                    Act::Refs { changes } if !left.is_empty() => changes.retain(|c| left.contains(&c.name)),
                    _ => continue,
                }
                steps_add(&mut steps, seq, act, None);
                continue;
            }
            steps_add(&mut steps, seq, act, how);
        }
        // What came and went before GitHub saw it never has to go there.
        let gone: BTreeSet<u64> = steps.iter().filter_map(|s| if let Act::Delete { number } = s.act { Some(number) } else { None }).collect();
        let new: BTreeSet<u64> = steps.iter().filter(|s| matches!(s.act, Act::Create { .. }) && s.begun.is_none()).filter_map(|s| s.act.number()).collect();
        steps.retain(|s| !s.act.number().is_some_and(|n| gone.contains(&n) && new.contains(&n)));
        for s in &mut steps {
            if let Act::Refs { changes } = &mut s.act {
                changes.retain(|c| c.old != c.new);
            }
        }
        steps.retain(|s| !matches!(&s.act, Act::Refs { changes } if changes.is_empty()));
        Ok((steps, names))
    }

    /// Written before and after each step, so that none is done twice.
    pub fn played(&self, repo: &str, step: &Step, done: bool, how: &Played) -> Res<()> {
        let how = Played { left: step.left.clone(), ..how.clone() };
        whole(&self.db, || {
            for seq in &step.seqs {
                let row = params![seq, repo.to_ascii_lowercase(), done, serde_json::to_string(&how).unwrap()];
                self.db.execute("INSERT OR REPLACE INTO played(seq, repo, done, json) VALUES(?1, ?2, ?3, ?4)", row).map_err(sql)?;
            }
            Ok(())
        })?;
        if done && let Act::Refs { changes } = &step.act {
            let keep: BTreeSet<String> = self.all_steps(repo)?.0.iter().flat_map(|s| if let Act::Refs { changes } = &s.act { changes.clone() } else { vec![] }).map(|c| c.new).collect();
            for c in changes.iter().filter(|c| !none(&c.new) && !keep.contains(&c.new)) {
                let _ = git(&self.dir(repo), &["update-ref", "-d", &format!("refs/glp/at/{}", c.new)]);
            }
        }
        Ok(())
    }

    /// GitHub said no, so nothing of it is there.
    pub fn not_begun(&self, step: &Step) -> Res<()> {
        for seq in &step.seqs {
            self.db.execute("DELETE FROM played WHERE seq = ?1 AND done = 0", [seq]).map_err(sql)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::{Comment, Pull};

    #[test]
    fn changes_become_events() {
        let mut a = Item { number: 3, title: "T".into(), ..Default::default() };
        assert!(matches!(&diff(None, &a)[..], [Act::Create { number: 3, pull: None, .. }]));
        assert_eq!(diff(Some(&a), &a), []);
        let old = a.clone();
        a.title = "U".into();
        a.comments.push(Comment { id: 7, body: "hi".into(), ..Default::default() });
        (a.closed, a.reason) = (Some(1.0), "COMPLETED".into());
        let words: Vec<_> = diff(Some(&old), &a).iter().map(Act::words).collect();
        assert_eq!(words, ["Edit #3", "Comment on #3", "Close #3"]);
        let open = Item { pull: Some(Pull::default()), ..old };
        let mut merged = open.clone();
        merged.closed = Some(1.0);
        merged.pull.as_mut().unwrap().merged = Some(1.0);
        // The merge closes it. That is not a second step.
        assert!(matches!(&diff(Some(&open), &merged)[..], [Act::Merged { .. }]));
    }

    #[test]
    fn numbers_in_texts_follow() {
        let names = Names { items: [(3, 12), (12, 3)].into(), ..Default::default() };
        assert_eq!(names.text("Fixes #3, not #12. See #4, a#3, #3x, x/y#3, &#3; and #"), "Fixes #12, not #3. See #4, a#3, #3x, x/y#3, &#3; and #");
    }
}
