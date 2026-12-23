//! Answers gh for local repositories, in GitHub's shapes.

use crate::forge::{Comment, Forge, Item, Label, Pull, Repo, Res, Review, fail, git, invalid, me};
use crate::runs::{self, Run};
use crate::gql::{self, Args, Fail, Out, Source, page, page_info, window};
use glp_core::{LOCAL_OWNER, now};
use serde_json::{Value, json};
use std::hash::{DefaultHasher, Hash, Hasher};

/// Ids start with the owner, so a request that only has an id is still
/// recognised as local.
fn id(repo: &str, kind: &str, key: impl std::fmt::Display) -> String {
    format!("{LOCAL_OWNER}/{repo}/{kind}/{key}")
}

/// Some fields want a number. It only has to be the same every time.
fn number_id(text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    text.to_ascii_lowercase().hash(&mut h);
    h.finish() >> 16
}

struct Id {
    repo: String,
    kind: String,
    key: String,
}

fn read_id(text: &str) -> Res<Id> {
    let bad = || fail("NOT_FOUND", format!("Could not resolve to a node with the global id of '{text}'"));
    let mut parts = text.splitn(4, '/');
    if parts.next() != Some(LOCAL_OWNER) {
        return Err(bad());
    }
    let mut next = || parts.next().map(str::to_owned).ok_or_else(bad);
    Ok(Id { repo: next()?, kind: next()?, key: next()? })
}

impl Id {
    fn number(&self) -> u64 {
        self.key.parse().unwrap_or(0)
    }
}

pub fn time(at: f64) -> String {
    let t = time::OffsetDateTime::from_unix_timestamp(at as i64).unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    t.format(&time::format_description::well_known::Rfc3339).unwrap_or_default()
}

fn web(repo: &str) -> String {
    format!("https://github.com/{LOCAL_OWNER}/{repo}")
}

fn item_url(repo: &str, i: &Item) -> String {
    format!("{}/{}/{}", web(repo), if i.pull.is_some() { "pull" } else { "issues" }, i.number)
}

fn user(login: &str) -> Value {
    json!({
        "__typename": "User", "id": format!("{LOCAL_OWNER}/-/users/{login}"), "login": login, "name": login,
        "databaseId": number_id(login), "url": format!("https://github.com/{login}"), "isBot": false,
    })
}

fn owner() -> Value {
    json!({
        "__typename": "Organization", "id": format!("{LOCAL_OWNER}/-/owner/{LOCAL_OWNER}"), "login": LOCAL_OWNER, "name": "This PC",
        "databaseId": number_id(LOCAL_OWNER), "url": format!("https://github.com/{LOCAL_OWNER}"),
    })
}

fn label(repo: &str, l: &Label) -> Value {
    json!({
        "__typename": "Label", "id": id(repo, "labels", &l.name), "name": l.name, "color": l.color, "description": l.description,
        "isDefault": false, "url": format!("{}/labels/{}", web(repo), l.name), "createdAt": time(0.0), "updatedAt": time(0.0),
    })
}

fn comment(repo: &str, i: &Item, c: &Comment) -> Value {
    json!({
        "__typename": "IssueComment", "id": id(repo, "comments", format!("{}/{}", i.number, c.id)), "databaseId": c.id,
        "author": user(&c.author), "authorAssociation": "OWNER", "body": c.body, "bodyText": c.body, "createdAt": time(c.created),
        "updatedAt": time(c.created), "includesCreatedEdit": c.edited, "isMinimized": false, "minimizedReason": "", "reactionGroups": [],
        "url": format!("{}#issuecomment-{}", item_url(repo, i), c.id), "viewerDidAuthor": c.author == me(), "viewerCanUpdate": true,
    })
}

fn review(repo: &str, i: &Item, r: &Review) -> Value {
    json!({
        "__typename": "PullRequestReview", "id": id(repo, "reviews", format!("{}/{}", i.number, r.id)), "author": user(&r.author),
        "authorAssociation": "OWNER", "body": r.body, "state": r.state, "submittedAt": time(r.at), "createdAt": time(r.at),
        "commit": { "oid": r.commit }, "reactionGroups": [], "url": format!("{}#pullrequestreview-{}", item_url(repo, i), r.id),
        "comments": page(vec![], &Args::new()),
    })
}

fn decision(p: &Pull) -> Value {
    match p.reviews.iter().rev().find(|r| r.state != "COMMENTED") {
        Some(r) => r.state.as_str().into(),
        None => "".into(),
    }
}

pub enum Obj {
    Query,
    Mutation,
    Repo(Box<Repo>),
    Item(String, Box<Item>),
    Items { repo: String, items: Vec<Item>, total: usize, start: usize },
    Edge(String, Box<Item>),
    Repos { all: Vec<Repo>, total: usize, start: usize },
    /// What a change gives back: whatever field is asked, it is this.
    Changed(Box<Obj>),
    Owner,
}

pub struct Api<'a> {
    pub forge: &'a Forge,
    /// Makes a repository folder. The rest of the daemon does that.
    pub make: &'a dyn Fn(&str) -> Result<(), String>,
    /// All local repositories by name.
    pub names: Vec<String>,
    /// Repositories that changed.
    pub touched: Vec<String>,
    /// Workflow runs to start or stop afterwards.
    pub launch: Vec<u64>,
    pub cancel: Vec<u64>,
}

fn text<'a>(a: &'a Args, name: &str) -> &'a str {
    a.get(name).and_then(Value::as_str).unwrap_or("")
}

fn texts(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(l)) => l.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => vec![],
    }
}

fn val(v: impl Into<Value>) -> Res<Out<Obj>> {
    Ok(Out::Val(v.into()))
}

fn obj(o: Obj) -> Res<Out<Obj>> {
    Ok(Out::Obj(o))
}

/// Splits `repo:a/b label:"good first issue" words`.
fn terms(query: &str) -> Vec<String> {
    let (mut all, mut one, mut quoted) = (Vec::new(), String::new(), false);
    for c in query.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => all.push(std::mem::take(&mut one)),
            c => one.push(c),
        }
    }
    all.push(one);
    all.retain(|t| !t.is_empty() && !matches!(t.as_str(), "AND" | "(" | ")"));
    all.iter().map(|t| t.trim_matches(['(', ')']).to_owned()).collect()
}

fn person(login: &str) -> &str {
    if login == "@me" { me() } else { login }
}

/// GitHub's search words, as far as they make sense here.
pub fn search(query: &str, items: &mut Vec<Item>) {
    let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    for term in terms(query) {
        let (not, t) = term.strip_prefix('-').map_or((false, term.as_str()), |t| (true, t));
        let Some((key, value)) = t.split_once(':').filter(|(k, _)| k.chars().all(|c| c.is_ascii_lowercase() || c == '-')) else {
            let t = t.to_lowercase();
            items.retain(|i| (i.title.to_lowercase().contains(&t) || i.body.to_lowercase().contains(&t)) != not);
            continue;
        };
        if key == "sort" {
            let (what, up) = value.strip_suffix("-asc").map_or((value.trim_end_matches("-desc"), false), |w| (w, true));
            let by = |i: &Item| match what {
                "updated" => i.updated,
                "comments" => i.comments.len() as f64,
                _ => i.number as f64,
            };
            items.sort_by(|a, b| if up { by(a).total_cmp(&by(b)) } else { by(b).total_cmp(&by(a)) });
            continue;
        }
        items.retain(|i| {
            let p = i.pull.as_ref();
            let hit = match (key, value) {
                ("is" | "type", "issue") => p.is_none(),
                ("is" | "type", "pr" | "pull-request") => p.is_some(),
                ("is" | "state", "open") => i.state() == "OPEN",
                ("is" | "state", "closed") => i.state() != "OPEN",
                ("is", "merged") => i.state() == "MERGED",
                ("is", "unmerged") => p.is_some() && i.state() != "MERGED",
                ("is", "draft") => p.is_some_and(|p| p.draft),
                ("draft", v) => p.is_some_and(|p| p.draft) == (v == "true"),
                ("author", v) => same(&i.author, person(v)),
                ("assignee", v) => i.assignees.iter().any(|a| same(a, person(v))),
                ("commenter", v) => i.comments.iter().any(|c| same(&c.author, person(v))),
                ("involves", v) => same(&i.author, person(v)) || i.assignees.iter().any(|a| same(a, person(v))),
                ("label", v) => v.split(',').any(|v| i.labels.iter().any(|l| same(l, v))),
                ("no", "label") => i.labels.is_empty(),
                ("no", "assignee") => i.assignees.is_empty(),
                ("head", v) => p.is_some_and(|p| p.head == v),
                ("base", v) => p.is_some_and(|p| p.base == v),
                ("review", "approved") => p.is_some_and(|p| decision(p) == "APPROVED"),
                ("reason", v) => same(&i.reason.replace('_', " "), v),
                ("repo" | "org" | "user" | "in" | "archived" | "no", _) => return true,
                _ => false,
            };
            hit != not
        });
    }
}

impl Api<'_> {
    fn list(&self, repo: &str, mut items: Vec<Item>, args: &Args, pulls: Option<bool>) -> Res<Out<Obj>> {
        items.retain(|i| pulls.is_none_or(|p| p == i.pull.is_some()));
        let states = texts(args.get("states"));
        let labels = texts(args.get("labels"));
        let filter = args.get("filterBy");
        let by = |n: &str| filter.and_then(|f| f[n].as_str()).map(|s| person(s).to_owned());
        let (assignee, author) = (by("assignee"), by("createdBy"));
        let (head, base) = (text(args, "headRefName"), text(args, "baseRefName"));
        let mentioned = by("mentioned");
        items.retain(|i| {
            let p = i.pull.as_ref();
            (states.is_empty() || states.iter().any(|s| s == i.state()))
                && (labels.is_empty() || labels.iter().any(|l| i.labels.contains(l)))
                && assignee.as_ref().is_none_or(|a| if a == "*" { !i.assignees.is_empty() } else { i.assignees.contains(a) })
                && author.as_ref().is_none_or(|a| i.author.eq_ignore_ascii_case(a))
                && mentioned.as_ref().is_none_or(|m| i.body.contains(&format!("@{m}")))
                && (head.is_empty() || p.is_some_and(|p| p.head == head))
                && (base.is_empty() || p.is_some_and(|p| p.base == base))
        });
        let order = args.get("orderBy");
        if order.is_some_and(|o| o["field"] == "UPDATED_AT") {
            items.sort_by(|a, b| b.updated.total_cmp(&a.updated));
        }
        if order.is_some_and(|o| o["direction"] == "ASC") {
            items.reverse();
        }
        self.cut(repo, items, args)
    }

    fn cut(&self, repo: &str, mut items: Vec<Item>, args: &Args) -> Res<Out<Obj>> {
        let total = items.len();
        let (start, end) = window(total, args);
        items = items.drain(start..end).collect();
        obj(Obj::Items { repo: repo.into(), items, total, start })
    }

    fn repo_field(&self, r: &Repo, name: &str, args: &Args) -> Res<Out<Obj>> {
        let (n, dir) = (r.name.as_str(), self.forge.dir(&r.name));
        let number = args.get("number").and_then(Value::as_u64).unwrap_or(0);
        let one = |pull: Option<bool>| {
            let i = self.forge.item(n, number)?;
            match pull.is_none_or(|p| p == i.pull.is_some()) {
                true => obj(Obj::Item(n.into(), Box::new(i))),
                false => Err(fail("NOT_FOUND", format!("Could not resolve to {} with the number of {number}.", if pull == Some(true) { "a PullRequest" } else { "an Issue" }))),
            }
        };
        let branch = || git(&dir, &["symbolic-ref", "--short", "HEAD"]).unwrap_or_default();
        let pushed = || git(&dir, &["for-each-ref", "--sort=-committerdate", "--count=1", "--format=%(committerdate:unix)", "refs/heads"]).ok().and_then(|t| t.parse().ok());
        let all = |v: Vec<Value>| val(page(v, args));
        let asked = text(args, "query").to_lowercase();
        match name {
            "id" => val(id(n, "repo", n)),
            "databaseId" => val(number_id(n)),
            "name" => val(n),
            "nameWithOwner" => val(format!("{LOCAL_OWNER}/{n}")),
            "owner" => val(owner()),
            "description" => val(r.description.as_str()),
            "homepageUrl" => val(r.homepage.as_str()),
            "url" => val(web(n)),
            "sshUrl" => val(format!("git@github.com:{LOCAL_OWNER}/{n}.git")),
            "isPrivate" | "hasIssuesEnabled" | "mergeCommitAllowed" | "rebaseMergeAllowed" | "squashMergeAllowed" | "viewerCanAdminister" => val(true),
            "isFork" | "isArchived" | "isTemplate" | "isMirror" | "isLocked" | "isDisabled" | "isBlankIssuesEnabled" | "isInOrganization"
            | "hasWikiEnabled" | "hasProjectsEnabled" | "hasDiscussionsEnabled" | "deleteBranchOnMerge" | "isUserConfigurationRepository"
            | "isSecurityPolicyEnabled" | "viewerHasStarred" | "autoMergeAllowed" => val(false),
            "isEmpty" => val(pushed().is_none()),
            "visibility" => val("PRIVATE"),
            "viewerPermission" => val("ADMIN"),
            "viewerDefaultMergeMethod" => val("MERGE"),
            "viewerDefaultCommitEmail" => val(git(&dir, &["config", "user.email"]).unwrap_or_default()),
            "viewerPossibleCommitEmails" => val(json!([git(&dir, &["config", "user.email"]).unwrap_or_default()])),
            "stargazerCount" | "forkCount" | "diskUsage" => val(0),
            "createdAt" => val(time(r.created)),
            "updatedAt" | "pushedAt" => val(time(pushed().unwrap_or(r.created))),
            // An empty repository has a branch name but no branch.
            "defaultBranchRef" => match branch() {
                b if pushed().is_some() => self.branch(r, &b),
                _ => val(Value::Null),
            },
            "ref" => self.branch(r, text(args, "qualifiedName").trim_start_matches("refs/heads/")),
            "issues" => self.list(n, self.forge.items(n)?, args, Some(false)),
            "pullRequests" => self.list(n, self.forge.items(n)?, args, Some(true)),
            "issue" => one(Some(false)),
            "pullRequest" => one(Some(true)),
            "issueOrPullRequest" => one(None),
            "label" => val(r.labels.iter().find(|l| l.name.eq_ignore_ascii_case(text(args, "name"))).map_or(Value::Null, |l| label(n, l))),
            "labels" => {
                let mut l: Vec<&Label> = r.labels.iter().filter(|l| asked.is_empty() || l.name.to_lowercase().contains(&asked)).collect();
                l.sort_by_key(|l| l.name.to_lowercase());
                all(l.into_iter().map(|l| label(n, l)).collect())
            }
            // One person works here, but older names may have been assigned.
            "assignableUsers" | "suggestedActors" | "collaborators" | "mentionableUsers" => all(vec![user(me())]),
            "issueTemplates" | "pullRequestTemplates" | "contactLinks" => val(json!([])),
            "object" => {
                let what = text(args, "expression");
                let Ok(oid) = git(&dir, &["rev-parse", "-q", "--verify", "--end-of-options", what]) else { return val(Value::Null) };
                let blob = git(&dir, &["cat-file", "blob", &oid]).ok();
                val(json!({ "__typename": if blob.is_some() { "Blob" } else { "Commit" }, "oid": oid, "text": blob }))
            }
            _ => val(Value::Null),
        }
    }

    fn branch(&self, r: &Repo, name: &str) -> Res<Out<Obj>> {
        match self.forge.tip(&r.name, name) {
            Some(oid) => val(json!({
                "__typename": "Ref", "id": id(&r.name, "refs", name), "name": name, "prefix": "refs/heads/",
                "target": { "__typename": "Commit", "oid": oid }, "branchProtectionRule": null,
            })),
            None => val(Value::Null),
        }
    }

    fn item_field(&self, repo: &str, i: &Item, name: &str, args: &Args) -> Res<Out<Obj>> {
        let all = |v: Vec<Value>| val(page(v, args));
        let when = |t: Option<f64>| t.map_or(Value::Null, |t| time(t).into());
        match name {
            "id" => return val(id(repo, "items", i.number)),
            "databaseId" | "fullDatabaseId" => return val(number_id(&id(repo, "items", i.number))),
            "number" => return val(i.number),
            "title" => return val(i.title.as_str()),
            "body" | "bodyText" => return val(i.body.as_str()),
            "url" => return val(item_url(repo, i)),
            "state" => return val(i.state()),
            "closed" => return val(i.state() != "OPEN"),
            "closedAt" => return val(when(i.closed)),
            "createdAt" => return val(time(i.created)),
            "updatedAt" => return val(time(i.updated)),
            "author" => return val(user(&i.author)),
            "authorAssociation" => return val("OWNER"),
            "stateReason" => return val(if i.reason.is_empty() { Value::Null } else { i.reason.as_str().into() }),
            "isPinned" | "locked" => return val(false),
            "viewerDidAuthor" => return val(i.author == me()),
            "viewerCanUpdate" => return val(true),
            "reactionGroups" => return val(json!([])),
            "labels" => {
                let r = self.forge.repo(repo)?;
                return all(i.labels.iter().filter_map(|n| r.labels.iter().find(|l| l.name == *n)).map(|l| label(repo, l)).collect());
            }
            "assignees" | "assignedActors" => return all(i.assignees.iter().map(|a| user(a)).collect()),
            "comments" => return all(i.comments.iter().map(|c| comment(repo, i, c)).collect()),
            "repository" => return obj(Obj::Repo(Box::new(self.forge.repo(repo)?))),
            _ => {}
        }
        let Some(p) = &i.pull else {
            if name == "closedByPullRequestsReferences" {
                let mut pulls = self.forge.items(repo)?;
                pulls.retain(|o| o.pull.is_some() && self.forge.linked(o).contains(&i.number));
                return self.cut(repo, pulls, args);
            }
            return val(Value::Null);
        };
        let dir = self.forge.dir(repo);
        let open = i.state() == "OPEN";
        let diff = |what: &str| {
            let (a, b) = self.forge.range(repo, p);
            git(&dir, &["-c", "core.quotePath=false", "diff", "--no-renames", what, &a, &b]).unwrap_or_default()
        };
        // "12\t3\tpath"; "-" for files that are not text.
        let counts = || -> Vec<(u64, u64, String)> {
            let one = |l: &str| {
                let mut f = l.splitn(3, '\t');
                Some((f.next()?.parse().unwrap_or(0), f.next()?.parse().unwrap_or(0), f.next()?.to_owned()))
            };
            diff("--numstat").lines().filter_map(one).collect()
        };
        match name {
            "isDraft" => val(p.draft),
            "baseRefName" => val(p.base.as_str()),
            "headRefName" => val(p.head.as_str()),
            "headRefOid" => val(p.head_oid.as_str()),
            "baseRefOid" => val(if open { self.forge.tip(repo, &p.base).unwrap_or_default() } else { p.base_oid.clone() }),
            "headRef" => self.branch(&self.forge.repo(repo)?, &p.head),
            "baseRef" => self.branch(&self.forge.repo(repo)?, &p.base),
            "headRepositoryOwner" => val(owner()),
            "headRepository" | "baseRepository" => obj(Obj::Repo(Box::new(self.forge.repo(repo)?))),
            "isCrossRepository" | "isInMergeQueue" | "isMergeQueueEnabled" => val(false),
            "maintainerCanModify" => val(true),
            "merged" => val(p.merged.is_some()),
            "mergedAt" => val(when(p.merged)),
            "mergedBy" => val(if p.merged.is_some() { user(me()) } else { Value::Null }),
            "mergeCommit" => val(if p.merged.is_some() { json!({ "oid": p.merge_commit }) } else { Value::Null }),
            "potentialMergeCommit" => val(Value::Null),
            "mergeable" => val(match open {
                false => "UNKNOWN",
                true if self.forge.mergeable(repo, p) => "MERGEABLE",
                true => "CONFLICTING",
            }),
            "mergeStateStatus" => val(match open {
                false => "UNKNOWN",
                true if p.draft => "DRAFT",
                true if !self.forge.mergeable(repo, p) => "DIRTY",
                true if matches!(self.checks(repo, &p.head_oid)["state"].as_str(), None | Some("SUCCESS")) => "CLEAN",
                true => "UNSTABLE",
            }),
            "additions" => val(counts().iter().map(|c| c.0).sum::<u64>()),
            "deletions" => val(counts().iter().map(|c| c.1).sum::<u64>()),
            "changedFiles" => val(counts().len()),
            "files" => {
                let kinds = diff("--name-status");
                let kind = |path: &str| match kinds.lines().find_map(|l| l.split_once('\t').filter(|(_, p)| *p == path)) {
                    Some(("A", _)) => "ADDED",
                    Some(("D", _)) => "DELETED",
                    _ => "MODIFIED",
                };
                all(counts().iter().map(|(a, d, path)| json!({ "path": path, "additions": a, "deletions": d, "changeType": kind(path) })).collect())
            }
            "commits" => {
                let mut list = self.commits(repo, p);
                if let Some(c) = list.last_mut() {
                    c["statusCheckRollup"] = self.checks(repo, &p.head_oid);
                }
                all(list.into_iter().map(|c| json!({ "commit": c })).collect())
            }
            "statusCheckRollup" => val(self.checks(repo, &p.head_oid)),
            "reviews" | "latestReviews" => all(p.reviews.iter().map(|r| review(repo, i, r)).collect()),
            "reviewDecision" => val(decision(p)),
            "closingIssuesReferences" => {
                let linked = self.forge.linked(i);
                let mut issues = self.forge.items(repo)?;
                issues.retain(|o| o.pull.is_none() && linked.contains(&o.number));
                self.cut(repo, issues, args)
            }
            // `gh pr merge` shows these before it asks.
            "viewerMergeHeadlineText" => val(match text(args, "mergeType") {
                "SQUASH" => format!("{} (#{})", i.title, i.number),
                "REBASE" => String::new(),
                _ => format!("Merge pull request #{} from {LOCAL_OWNER}/{}", i.number, p.head),
            }),
            "viewerMergeBodyText" => val(if text(args, "mergeType") == "SQUASH" { i.body.as_str() } else { i.title.as_str() }),
            _ => val(Value::Null),
        }
    }

    /// How the workflows of a commit went.
    fn checks(&self, repo: &str, sha: &str) -> Value {
        let runs = self.forge.runs(repo).unwrap_or_default();
        let mut all = Vec::new();
        for r in runs.iter().filter(|r| r.head_sha == sha && r.event != "workflow_dispatch") {
            for (i, j) in r.jobs.iter().enumerate() {
                let when = |t: f64| if t > 0.0 { time(t).into() } else { Value::Null };
                all.push(json!({
                    "__typename": "CheckRun", "name": j.name, "status": j.status.to_uppercase(), "conclusion": j.conclusion.to_uppercase(),
                    // The newest of the same name counts, also before it starts.
                    "startedAt": when(if j.started > 0.0 { j.started } else { r.started }), "completedAt": when(j.completed),
                    "detailsUrl": job_url(r, i), "isRequired": false,
                    "checkSuite": { "workflowRun": { "event": r.event, "workflow": { "name": r.workflow } } },
                }));
            }
        }
        if all.is_empty() {
            return Value::Null;
        }
        let open = runs.iter().any(|r| r.head_sha == sha && !r.done());
        let bad = all.iter().any(|c| matches!(c["conclusion"].as_str(), Some("FAILURE" | "CANCELLED")));
        let state = if bad { "FAILURE" } else if open { "PENDING" } else { "SUCCESS" };
        json!({ "__typename": "StatusCheckRollup", "state": state, "contexts": page(all, &Args::new()) })
    }

    fn commits(&self, repo: &str, p: &Pull) -> Vec<Value> {
        let (a, b) = self.forge.range(repo, p);
        let format = "--format=%H%x00%an%x00%ae%x00%at%x00%ct%x00%s%x00%b%x1e";
        let log = git(&self.forge.dir(repo), &["log", "--reverse", format, &format!("{a}..{b}")]).unwrap_or_default();
        let one = |c: &str| {
            let f: Vec<&str> = c.trim_start_matches('\n').split('\0').collect();
            let [oid, name, email, authored, ct, head, body] = f[..] else { return None };
            let at = |t: &str| time(t.parse().unwrap_or(0.0));
            Some(json!({
                "__typename": "Commit", "oid": oid, "abbreviatedOid": &oid[..7.min(oid.len())], "messageHeadline": head, "messageBody": body.trim_end(),
                "message": format!("{head}\n\n{body}").trim_end(), "authoredDate": at(authored), "committedDate": at(ct),
                "author": { "name": name, "email": email, "date": at(authored) },
                "authors": page(vec![json!({ "name": name, "email": email, "user": null })], &Args::new()),
                "statusCheckRollup": null,
            }))
        };
        log.split('\x1e').filter_map(one).collect()
    }

    fn query_field(&self, name: &str, args: &Args) -> Res<Out<Obj>> {
        match name {
            "repository" => {
                if !text(args, "owner").eq_ignore_ascii_case(LOCAL_OWNER) {
                    return Err(invalid("GH Local Proxy cannot answer for local and GitHub repositories at once."));
                }
                obj(Obj::Repo(Box::new(self.forge.repo(text(args, "name"))?)))
            }
            "viewer" => val(user(me())),
            "user" => val(user(text(args, "login"))),
            "organization" | "repositoryOwner" => obj(Obj::Owner),
            "node" => self.node(text(args, "id")),
            "search" => {
                let query = text(args, "query");
                if text(args, "type") == "REPOSITORY" {
                    return self.repos(args);
                }
                let wanted = terms(query).iter().find_map(|t| Some(t.strip_prefix("repo:")?.split_once('/')?.1.to_owned()));
                let repo = self.forge.repo(&wanted.ok_or_else(|| invalid("Name one local repository to search in"))?)?;
                let mut items = self.forge.items(&repo.name)?;
                search(query, &mut items);
                // GitHub reads `last` as `first` here, and gh counts on it.
                let mut args = args.clone();
                if let Some(n) = args.remove("last") {
                    args.insert("first".into(), n);
                }
                self.cut(&repo.name, items, &args)
            }
            // No optional features: gh then asks in its simplest way.
            "__type" => val(json!({ "name": text(args, "name"), "fields": [], "enumValues": [], "inputFields": [] })),
            "rateLimit" => val(json!({ "limit": 5000, "cost": 0, "remaining": 5000, "used": 0, "resetAt": time(now() + 3600.0) })),
            _ => Err(invalid(format!("GH Local Proxy does not know '{name}' for local repositories."))),
        }
    }

    fn repos(&self, args: &Args) -> Res<Out<Obj>> {
        let mut all: Vec<Repo> = self.names.iter().filter_map(|n| self.forge.repo(n).ok()).collect();
        let total = all.len();
        let (start, end) = window(total, args);
        all = all.drain(start..end).collect();
        obj(Obj::Repos { all, total, start })
    }

    fn node(&self, text: &str) -> Res<Out<Obj>> {
        let at = read_id(text)?;
        match at.kind.as_str() {
            "repo" => obj(Obj::Repo(Box::new(self.forge.repo(&at.repo)?))),
            "items" => obj(Obj::Item(self.forge.repo(&at.repo)?.name, Box::new(self.forge.item(&at.repo, at.number())?))),
            "users" => val(user(&at.key)),
            "owner" => obj(Obj::Owner),
            _ => val(Value::Null),
        }
    }

    fn change(&mut self, name: &str, args: &Args) -> Res<Out<Obj>> {
        let none = Args::new();
        let a = args.get("input").and_then(Value::as_object).unwrap_or(&none);
        let forge = self.forge;
        if name == "createRepository" {
            return obj(Obj::Changed(Box::new(Obj::Repo(Box::new(self.new_repo(a, "")?)))));
        }
        let target = ["repositoryId", "id", "issueId", "pullRequestId", "subjectId", "labelableId", "assignableId"];
        let at = target.iter().map(|k| text(a, k)).find(|t| !t.is_empty()).ok_or_else(|| invalid("The request names no item"))?;
        let at = read_id(at)?;
        let mut repo = forge.repo(&at.repo)?;
        let r = repo.name.clone();
        self.touched.push(r.clone());
        let keys = |v: Option<&Value>| -> Res<Vec<String>> { texts(v).iter().map(|t| Ok(read_id(t)?.key)).collect() };
        let changed = |i: Item| obj(Obj::Changed(Box::new(Obj::Item(r.clone(), Box::new(i)))));
        let edit = |change: &dyn Fn(&mut Item) -> Res<()>| {
            let mut i = forge.item(&r, at.number())?;
            change(&mut i)?;
            forge.save(&r, &mut i)?;
            changed(i)
        };
        let fields = |i: &mut Item| -> Res<()> {
            if let Some(t) = a.get("title").and_then(Value::as_str) {
                if t.trim().is_empty() {
                    return Err(invalid("Title can't be blank"));
                }
                i.title = t.into();
            }
            if let Some(b) = a.get("body").and_then(Value::as_str) {
                i.body = b.into();
            }
            if a.contains_key("labelIds") {
                i.labels = keys(a.get("labelIds"))?;
                forge.check_labels(&forge.repo(&r)?, &mut i.labels)?;
            }
            if a.contains_key("assigneeIds") {
                i.assignees = keys(a.get("assigneeIds"))?;
            }
            Ok(())
        };
        match name {
            "createIssue" => {
                let mut i = Item::default();
                fields(&mut i)?;
                changed(forge.create(&r, i)?)
            }
            "createPullRequest" => {
                let draft = a.get("draft").and_then(Value::as_bool).unwrap_or(false);
                let pull = Pull { base: text(a, "baseRefName").into(), head: text(a, "headRefName").into(), draft, ..Default::default() };
                let mut i = Item { pull: Some(pull), ..Default::default() };
                fields(&mut i)?;
                changed(forge.create(&r, i)?)
            }
            "updateIssue" | "updatePullRequest" => edit(&|i| {
                fields(i)?;
                let base = text(a, "baseRefName");
                if let (Some(p), false) = (&mut i.pull, base.is_empty()) {
                    p.base_oid = forge.tip(&r, base).ok_or_else(|| invalid(format!("The branch {base} does not exist")))?;
                    p.base = base.into();
                }
                Ok(())
            }),
            "closeIssue" => changed(forge.close(&r, at.number(), text(a, "stateReason"))?),
            "closePullRequest" => changed(forge.close(&r, at.number(), "")?),
            "reopenIssue" | "reopenPullRequest" => changed(forge.reopen(&r, at.number())?),
            "deleteIssue" => {
                forge.delete(&r, at.number())?;
                val(json!({ "clientMutationId": null }))
            }
            "addComment" => {
                let c = forge.comment(&r, at.number(), text(a, "body"))?;
                let i = forge.item(&r, at.number())?;
                val(json!({ "commentEdge": { "node": comment(&r, &i, &c) } }))
            }
            "updateIssueComment" | "deleteIssueComment" => {
                let (number, which) = at.key.split_once('/').unwrap_or_default();
                let which: u64 = which.parse().unwrap_or(0);
                let mut i = forge.item(&r, number.parse().unwrap_or(0))?;
                let place = i.comments.iter().position(|c| c.id == which).ok_or_else(|| fail("NOT_FOUND", "There is no such comment"))?;
                if name == "deleteIssueComment" {
                    i.comments.remove(place);
                    forge.save(&r, &mut i)?;
                    return val(json!({ "clientMutationId": null }));
                }
                i.comments[place].body = text(a, "body").into();
                i.comments[place].edited = true;
                forge.save(&r, &mut i)?;
                val(json!({ "issueComment": comment(&r, &i, &i.comments[place]) }))
            }
            "addLabelsToLabelable" => edit(&|i| {
                i.labels.extend(keys(a.get("labelIds"))?);
                forge.check_labels(&forge.repo(&r)?, &mut i.labels)
            }),
            "removeLabelsFromLabelable" => edit(&|i| {
                let gone = keys(a.get("labelIds"))?;
                i.labels.retain(|l| !gone.contains(l));
                Ok(())
            }),
            "replaceActorsForAssignable" => edit(&|i| {
                i.assignees = match a.get("actorLogins") {
                    Some(l) => texts(Some(l)),
                    None => keys(a.get("actorIds"))?,
                };
                Ok(())
            }),
            "markPullRequestReadyForReview" | "convertPullRequestToDraft" => edit(&|i| {
                if let Some(p) = &mut i.pull {
                    p.draft = name == "convertPullRequestToDraft";
                }
                Ok(())
            }),
            "addPullRequestReview" => {
                forge.review(&r, at.number(), text(a, "event"), text(a, "body"))?;
                changed(forge.item(&r, at.number())?)
            }
            "mergePullRequest" => {
                let word = |n: &str| a.get(n).and_then(Value::as_str);
                forge.merge(&r, at.number(), text(a, "mergeMethod"), word("commitHeadline"), word("commitBody"), word("expectedHeadOid"))?;
                changed(forge.item(&r, at.number())?)
            }
            "updateRepository" => {
                if let Some(d) = a.get("description").and_then(Value::as_str) {
                    repo.description = d.into();
                }
                if let Some(h) = a.get("homepageUrl").and_then(Value::as_str) {
                    repo.homepage = h.into();
                }
                forge.save_repo(&repo)?;
                obj(Obj::Changed(Box::new(Obj::Repo(Box::new(repo)))))
            }
            _ => Err(invalid(format!("GH Local Proxy cannot do '{name}' for local repositories."))),
        }
    }

    /// From GraphQL and REST, which name some things differently.
    fn new_repo(&mut self, a: &Args, org: &str) -> Res<Repo> {
        let name = text(a, "name");
        (self.make)(name).map_err(|e| invalid(e))?;
        self.forge.wipe(name);
        let mut r = self.forge.repo(name)?;
        r.description = text(a, "description").into();
        r.homepage = [text(a, "homepageUrl"), text(a, "homepage")].concat();
        // For when it goes to GitHub.
        let id = text(a, "ownerId");
        r.owner = match id {
            "" if org.eq_ignore_ascii_case(LOCAL_OWNER) => String::new(),
            "" => org.into(),
            i if i.starts_with(LOCAL_OWNER) => String::new(),
            i => format!("id:{i}"),
        };
        let private = a.get("private").and_then(Value::as_bool).map(|p| if p { "PRIVATE" } else { "PUBLIC" });
        r.visibility = match text(a, "visibility") {
            "" => private.unwrap_or("").into(),
            v => v.to_ascii_uppercase(),
        };
        self.forge.save_repo(&r)?;
        self.touched.push(r.name.clone());
        Ok(r)
    }
}

impl Source for Api<'_> {
    type Obj = Obj;

    fn root(&self, mutation: bool) -> Obj {
        if mutation { Obj::Mutation } else { Obj::Query }
    }

    fn kind(&self, o: &Obj) -> &'static str {
        match o {
            Obj::Query => "Query",
            Obj::Mutation => "Mutation",
            Obj::Repo(_) => "Repository",
            Obj::Item(_, i) if i.pull.is_some() => "PullRequest",
            Obj::Item(..) => "Issue",
            Obj::Owner => "Organization",
            _ => "",
        }
    }

    fn field(&mut self, o: &Obj, name: &str, args: &Args) -> Result<Out<Obj>, Fail> {
        match o {
            Obj::Query => self.query_field(name, args),
            Obj::Mutation => self.change(name, args),
            Obj::Repo(r) => self.repo_field(r, name, args),
            Obj::Item(r, i) => self.item_field(r, i, name, args),
            Obj::Edge(r, i) => match name {
                "node" => obj(Obj::Item(r.clone(), i.clone())),
                _ => val(Value::Null),
            },
            Obj::Items { repo, items, total, start } => match name {
                "nodes" => Ok(Out::List(items.iter().map(|i| Obj::Item(repo.clone(), Box::new(i.clone()))).collect())),
                "edges" => Ok(Out::List(items.iter().map(|i| Obj::Edge(repo.clone(), Box::new(i.clone()))).collect())),
                "totalCount" | "issueCount" => val(*total),
                "pageInfo" => val(page_info(*start, start + items.len(), *total)),
                _ => val(Value::Null),
            },
            Obj::Repos { all, total, start } => match name {
                "nodes" => Ok(Out::List(all.iter().map(|r| Obj::Repo(Box::new(r.clone()))).collect())),
                "totalCount" | "repositoryCount" => val(*total),
                "pageInfo" => val(page_info(*start, start + all.len(), *total)),
                _ => val(Value::Null),
            },
            Obj::Changed(inner) => match (name, &**inner) {
                ("clientMutationId", _) => val(Value::Null),
                (_, Obj::Repo(r)) => obj(Obj::Repo(r.clone())),
                (_, Obj::Item(r, i)) => obj(Obj::Item(r.clone(), i.clone())),
                _ => val(Value::Null),
            },
            Obj::Owner => match name {
                "repositories" => self.repos(args),
                _ => val(owner().get(name).cloned().unwrap_or(Value::Null)),
            },
        }
    }
}

pub struct Answer {
    pub status: u16,
    pub kind: &'static str,
    pub body: Vec<u8>,
    /// Whether another page follows.
    pub more: bool,
}

fn answer(status: u16, v: Value) -> Answer {
    Answer { status, kind: "application/json; charset=utf-8", body: v.to_string().into(), more: false }
}

impl Api<'_> {
    pub fn graphql(&mut self, body: &[u8]) -> Answer {
        let json: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        answer(200, gql::answer(&json, self))
    }

    pub fn rest(&mut self, method: &str, path: &str, accept: &str, body: &[u8]) -> Answer {
        match self.route(method, path, accept, body) {
            Ok(a) => a,
            Err(e) => {
                let status = match e.kind {
                    "NOT_FOUND" => 404,
                    "UNPROCESSABLE" => 422,
                    "CONFLICT" => 409,
                    "NOT_THERE" => 501,
                    _ => 500,
                };
                answer(status, json!({ "message": e.text }))
            }
        }
    }

    fn route(&mut self, method: &str, path: &str, accept: &str, body: &[u8]) -> Res<Answer> {
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let parts: Vec<String> = path.trim_matches('/').split('/').map(unescape).collect();
        let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
        let query: Args = query.split('&').filter_map(|p| p.split_once('=')).map(|(k, v)| (unescape(k), unescape(&v.replace('+', " ")).into())).collect();
        let given: Value = serde_json::from_slice(body).unwrap_or(json!({}));
        let none = Args::new();
        let a = given.as_object().unwrap_or(&none);
        let forge = self.forge;
        let missing = || {
            fail("NOT_THERE", format!("GH Local Proxy: {method} {path} does not exist for local repositories. Nothing was sent to GitHub."))
        };
        let raw = |kind, text: String| Answer { status: 200, kind, body: text.into(), more: false };
        let ok = |v: Value| Ok(answer(200, v));

        let (repo, rest) = match (method, parts.as_slice()) {
            ("GET", ["user"]) => return ok(rest_user(me())),
            ("GET", ["users" | "orgs", o]) if o.eq_ignore_ascii_case(LOCAL_OWNER) => return ok(rest_owner()),
            ("GET", ["users" | "orgs", _, "repos"]) => {
                let all = self.names.iter().filter_map(|n| forge.repo(n).ok()).map(|r| self.rest_repo(&r)).collect();
                return Ok(paged(all, &query));
            }
            ("POST", ["user", "repos"] | ["orgs", _, "repos"]) => {
                let extra = ["auto_init", "gitignore_template", "license_template"];
                if extra.iter().any(|k| a.get(*k).is_some_and(|v| v.as_bool() != Some(false) && v.as_str() != Some(""))) {
                    return Err(invalid("Local repositories start empty. Leave out --add-readme, --gitignore and --license."));
                }
                let r = self.new_repo(a, if parts[0] == "orgs" { parts[1] } else { "" })?;
                return Ok(answer(201, self.rest_repo(&r)));
            }
            (_, ["repos", o, name, rest @ ..]) if o.eq_ignore_ascii_case(LOCAL_OWNER) => (forge.repo(name)?, rest),
            _ => return Err(missing()),
        };
        let r = repo.name.as_str();
        if method != "GET" {
            self.touched.push(r.to_owned());
        }
        let number = |n: &str| n.parse::<u64>().map_err(|_| missing());
        let issue = |n: &str| forge.item(r, number(n)?);
        let pull = |n: &str| match issue(n)? {
            i if i.pull.is_some() => Ok(i),
            _ => Err(fail("NOT_FOUND", format!("#{n} is an issue, not a pull request"))),
        };
        let state = |mut items: Vec<Item>| {
            let s = text(&query, "state");
            items.retain(|i| s == "all" || (i.state() == "OPEN") == (s != "closed"));
            items
        };
        match (method, rest) {
            ("GET", []) => ok(self.rest_repo(&repo)),
            ("PATCH", []) => {
                let mut repo = repo.clone();
                if a.contains_key("name") || a.contains_key("private") || a.contains_key("visibility") {
                    return Err(fail("NOT_THERE", "GH Local Proxy: local repositories cannot be renamed or published."));
                }
                if let Some(d) = a.get("description").and_then(Value::as_str) {
                    repo.description = d.into();
                }
                if let Some(h) = a.get("homepage").and_then(Value::as_str) {
                    repo.homepage = h.into();
                }
                if let Some(b) = a.get("default_branch").and_then(Value::as_str) {
                    forge.tip(r, b).ok_or_else(|| invalid(format!("The branch {b} does not exist")))?;
                    git(&forge.dir(r), &["symbolic-ref", "HEAD", &format!("refs/heads/{b}")]).map_err(|e| fail("INTERNAL", e))?;
                }
                forge.save_repo(&repo)?;
                ok(self.rest_repo(&repo))
            }
            // The only copy. Too much for one command.
            ("DELETE", []) => Err(fail("NOT_THERE", "GH Local Proxy: gh cannot delete local repositories, because there is no other copy. Delete the folder yourself; the app shows where it is.")),
            ("GET", ["issues"]) => {
                let mut items = state(forge.items(r)?);
                let labels = text(&query, "labels");
                items.retain(|i| labels.split(',').all(|l| l.is_empty() || i.labels.iter().any(|k| k.eq_ignore_ascii_case(l))));
                Ok(paged(items.iter().map(|i| self.rest_issue(&repo, i)).collect(), &query))
            }
            ("POST", ["issues"]) => {
                let i = Item { title: text(a, "title").into(), body: text(a, "body").into(), labels: texts(a.get("labels")), assignees: texts(a.get("assignees")), ..Default::default() };
                let i = forge.create(r, i)?;
                Ok(answer(201, self.rest_issue(&repo, &i)))
            }
            ("GET", ["issues", n]) => ok(self.rest_issue(&repo, &issue(n)?)),
            ("PATCH", ["issues" | "pulls", n]) => {
                let mut i = issue(n)?;
                if let Some(t) = a.get("title").and_then(Value::as_str) {
                    i.title = t.into();
                }
                if let Some(b) = a.get("body").and_then(Value::as_str) {
                    i.body = b.into();
                }
                if a.contains_key("labels") {
                    i.labels = texts(a.get("labels"));
                    forge.check_labels(&repo, &mut i.labels)?;
                }
                if a.contains_key("assignees") {
                    i.assignees = texts(a.get("assignees"));
                }
                forge.save(r, &mut i)?;
                let i = match text(a, "state") {
                    "closed" => forge.close(r, i.number, &text(a, "state_reason").to_uppercase())?,
                    "open" if i.closed.is_some() => forge.reopen(r, i.number)?,
                    _ => i,
                };
                ok(if rest[0] == "pulls" { self.rest_pull(&repo, &i) } else { self.rest_issue(&repo, &i) })
            }
            ("GET", ["issues", n, "comments"]) => {
                let i = issue(n)?;
                Ok(paged(i.comments.iter().map(|c| rest_comment(r, &i, c)).collect(), &query))
            }
            ("POST", ["issues", n, "comments"]) => {
                let c = forge.comment(r, number(n)?, text(a, "body"))?;
                Ok(answer(201, rest_comment(r, &issue(n)?, &c)))
            }
            ("POST", ["issues", n, "labels"]) => {
                let mut i = issue(n)?;
                i.labels.extend(texts(a.get("labels")));
                forge.check_labels(&repo, &mut i.labels)?;
                forge.save(r, &mut i)?;
                ok(self.rest_issue(&repo, &i)["labels"].clone())
            }
            ("DELETE", ["issues", n, "labels", l]) => {
                let mut i = issue(n)?;
                i.labels.retain(|k| !k.eq_ignore_ascii_case(l));
                forge.save(r, &mut i)?;
                ok(self.rest_issue(&repo, &i)["labels"].clone())
            }
            ("GET", ["pulls"]) => {
                let mut items = state(forge.items(r)?);
                let head = text(&query, "head").rsplit(':').next().unwrap_or("").to_owned();
                let base = text(&query, "base");
                items.retain(|i| i.pull.as_ref().is_some_and(|p| (head.is_empty() || p.head == head) && (base.is_empty() || p.base == base)));
                Ok(paged(items.iter().map(|i| self.rest_pull(&repo, i)).collect(), &query))
            }
            ("POST", ["pulls"]) => {
                let draft = a.get("draft").and_then(Value::as_bool).unwrap_or(false);
                let p = Pull { base: text(a, "base").into(), head: text(a, "head").into(), draft, ..Default::default() };
                let i = forge.create(r, Item { title: text(a, "title").into(), body: text(a, "body").into(), pull: Some(p), ..Default::default() })?;
                Ok(answer(201, self.rest_pull(&repo, &i)))
            }
            ("GET", ["pulls", n]) => {
                let i = pull(n)?;
                let (from, to) = forge.range(r, i.pull.as_ref().unwrap());
                let dir = forge.dir(r);
                let said = |e| fail("INTERNAL", e);
                // Diffs end with a newline, which the helper cuts off.
                if accept.contains("diff") {
                    return Ok(raw("application/vnd.github.v3.diff; charset=utf-8", git(&dir, &["diff", &from, &to]).map_err(said)? + "\n"));
                }
                if accept.contains("patch") {
                    let range = format!("{from}..{to}");
                    return Ok(raw("application/vnd.github.v3.patch; charset=utf-8", git(&dir, &["format-patch", "--stdout", &range]).map_err(said)? + "\n"));
                }
                ok(self.rest_pull(&repo, &i))
            }
            ("GET", ["pulls", n, "files"]) => {
                let i = Obj::Item(r.into(), Box::new(pull(n)?));
                let Out::Val(v) = self.field(&i, "files", &none)? else { return Err(missing()) };
                let one = |f: &Value| {
                    let status = match f["changeType"].as_str() {
                        Some("ADDED") => "added",
                        Some("DELETED") => "removed",
                        _ => "modified",
                    };
                    let (add, del) = (f["additions"].as_u64().unwrap_or(0), f["deletions"].as_u64().unwrap_or(0));
                    json!({ "filename": f["path"], "status": status, "additions": add, "deletions": del, "changes": add + del })
                };
                Ok(paged(v["nodes"].as_array().into_iter().flatten().map(one).collect(), &query))
            }
            ("GET", ["pulls", n, "commits"]) => {
                let i = pull(n)?;
                let one = |c: Value| json!({ "sha": c["oid"], "commit": { "message": c["message"], "author": c["author"] } });
                Ok(paged(self.commits(r, i.pull.as_ref().unwrap()).into_iter().map(one).collect(), &query))
            }
            // Inline comments on lines are not kept.
            ("GET", ["pulls", n, "comments"]) => pull(n).map(|_| paged(vec![], &query)),
            ("GET", ["pulls", n, "reviews"]) => {
                let i = pull(n)?;
                let one = |v: &Review| json!({ "id": v.id, "user": rest_user(&v.author), "body": v.body, "state": v.state, "submitted_at": time(v.at), "commit_id": v.commit });
                Ok(paged(i.pull.iter().flat_map(|p| &p.reviews).map(one).collect(), &query))
            }
            ("PUT", ["pulls", n, "merge"]) => {
                let word = |k: &str| a.get(k).and_then(Value::as_str);
                let method = text(a, "merge_method").to_uppercase();
                forge.merge(r, number(n)?, &method, word("commit_title"), word("commit_message"), word("sha"))?;
                let i = pull(n)?;
                ok(json!({ "sha": i.pull.unwrap().merge_commit, "merged": true, "message": "Pull Request successfully merged" }))
            }
            ("GET", ["labels"]) => Ok(paged(repo.labels.iter().map(|l| rest_label(r, l)).collect(), &query)),
            ("POST", ["labels"]) => {
                let mut repo = repo.clone();
                let name = text(a, "name").trim().to_owned();
                if name.is_empty() {
                    return Err(invalid("The label needs a name"));
                }
                if repo.labels.iter().any(|l| l.name.eq_ignore_ascii_case(&name)) {
                    let errors = json!([{ "resource": "Label", "code": "already_exists", "field": "name" }]);
                    return Ok(answer(422, json!({ "message": "Validation Failed", "errors": errors })));
                }
                let color = Some(text(a, "color")).filter(|c| !c.is_empty()).unwrap_or("ededed").trim_start_matches('#').to_owned();
                let l = Label { name, color, description: text(a, "description").into() };
                repo.labels.push(l.clone());
                forge.save_repo(&repo)?;
                Ok(answer(201, rest_label(r, &l)))
            }
            (_, ["labels", name]) => {
                let mut repo = repo.clone();
                let place = repo.labels.iter().position(|l| l.name.eq_ignore_ascii_case(name)).ok_or_else(|| fail("NOT_FOUND", format!("There is no label {name}")))?;
                let old = repo.labels[place].name.clone();
                let new = match method {
                    "GET" => return ok(rest_label(r, &repo.labels[place])),
                    "DELETE" => {
                        repo.labels.remove(place);
                        None
                    }
                    "PATCH" => {
                        let l = &mut repo.labels[place];
                        for (key, to) in [("new_name", &mut l.name), ("color", &mut l.color), ("description", &mut l.description)] {
                            if let Some(v) = a.get(key).and_then(Value::as_str).filter(|v| key == "description" || !v.is_empty()) {
                                *to = v.trim_start_matches('#').into();
                            }
                        }
                        Some(l.clone())
                    }
                    _ => return Err(missing()),
                };
                forge.save_repo(&repo)?;
                for mut i in forge.items(r)?.into_iter().filter(|i| i.labels.contains(&old)) {
                    i.labels.retain(|l| *l != old);
                    i.labels.extend(new.iter().map(|l| l.name.clone()));
                    forge.save(r, &mut i)?;
                }
                match new {
                    Some(l) => ok(rest_label(r, &l)),
                    None => Ok(Answer { status: 204, kind: "application/json", body: vec![], more: false }),
                }
            }
            ("GET", ["branches"]) => {
                let list = git(&forge.dir(r), &["for-each-ref", "--format=%(refname:short) %(objectname)", "refs/heads"]).unwrap_or_default();
                let one = |l: &str| l.split_once(' ').map(|(n, o)| json!({ "name": n, "commit": { "sha": o }, "protected": false }));
                Ok(paged(list.lines().filter_map(one).collect(), &query))
            }
            // How `gh pr merge --delete-branch` cleans up.
            ("DELETE", ["git", "refs", name @ ..]) => {
                // gh writes the slashes as %2F.
                let name = name.join("/");
                let branch = name.strip_prefix("heads/").ok_or_else(missing)?.to_owned();
                let dir = forge.dir(r);
                forge.tip(r, &branch).ok_or_else(|| invalid("Reference does not exist"))?;
                if git(&dir, &["symbolic-ref", "--short", "HEAD"]).is_ok_and(|h| h == branch) {
                    return Err(invalid("The default branch cannot be deleted"));
                }
                git(&dir, &["update-ref", "-d", &format!("refs/heads/{branch}")]).map_err(|e| fail("INTERNAL", e))?;
                forge.after_push(r);
                Ok(Answer { status: 204, kind: "application/json", body: vec![], more: false })
            }
            (_, ["actions", rest @ ..]) => self.actions(&repo, method, rest, &query, a).unwrap_or_else(|| Err(missing())),
            ("GET", ["check-runs", n, "annotations"]) => {
                let (run, job) = self.find_job(r, n)?;
                let one = |n: &runs::Note| json!({ "path": n.path, "start_line": n.line, "end_line": n.line, "annotation_level": n.level, "message": n.message });
                Ok(paged(run.jobs[job].notes.iter().map(one).collect(), &query))
            }
            // How gh shows a workflow file.
            ("GET", ["contents", path @ ..]) => {
                let path = path.join("/");
                let at = Some(text(&query, "ref")).filter(|r| !r.is_empty()).unwrap_or("HEAD");
                let content = git(&forge.dir(r), &["cat-file", "blob", &format!("{at}:{path}")]).map_err(|_| fail("NOT_FOUND", "Not Found"))?;
                use base64::Engine;
                let coded = base64::engine::general_purpose::STANDARD.encode(content + "\n");
                ok(json!({ "type": "file", "name": path.rsplit('/').next(), "path": path, "encoding": "base64", "content": coded }))
            }
            ("GET", ["readme"]) => {
                let dir = forge.dir(r);
                let files = git(&dir, &["ls-tree", "--name-only", "HEAD"]).unwrap_or_default();
                let name = files.lines().find(|f| f.to_ascii_lowercase().starts_with("readme")).ok_or_else(|| fail("NOT_FOUND", "Not Found"))?;
                let content = git(&dir, &["cat-file", "blob", &format!("HEAD:{name}")]).map_err(|e| fail("INTERNAL", e))?;
                use base64::Engine;
                let coded = base64::engine::general_purpose::STANDARD.encode(content);
                ok(json!({ "name": name, "path": name, "encoding": "base64", "content": coded, "html_url": format!("{}/blob/HEAD/{name}", web(r)) }))
            }
            _ => Err(missing()),
        }
    }

    fn find_job(&self, repo: &str, text: &str) -> Res<(Run, usize)> {
        let id: u64 = text.parse().unwrap_or(0);
        let run = self.find_run(repo, &(id / 1000).to_string())?;
        let at = (id % 1000) as usize;
        if at < run.jobs.len() { Ok((run, at)) } else { Err(fail("NOT_FOUND", "Not Found")) }
    }

    fn find_run(&self, repo: &str, id: &str) -> Res<Run> {
        let run = self.forge.run(id.parse().unwrap_or(0))?;
        if run.repo.eq_ignore_ascii_case(repo) { Ok(run) } else { Err(fail("NOT_FOUND", "Not Found")) }
    }

    /// Workflow files on the default branch, and those that only ran elsewhere.
    pub fn workflows(&self, r: &Repo) -> Vec<(String, String)> {
        let name = |(path, source): (String, String)| {
            let n = crate::flow::read(&path, &source).map_or(path.clone(), |f| f.name);
            (path, n)
        };
        let mut all: Vec<(String, String)> = runs::files(&self.forge.dir(&r.name), "HEAD").into_iter().map(name).collect();
        for run in self.forge.runs(&r.name).unwrap_or_default() {
            if !all.iter().any(|(p, _)| *p == run.path) {
                all.push((run.path, run.workflow));
            }
        }
        all
    }

    /// `gh run` and `gh workflow`. None for what does not exist here.
    fn actions(&mut self, repo: &Repo, method: &str, rest: &[&str], query: &Args, a: &Args) -> Option<Res<Answer>> {
        let forge = self.forge;
        let r = repo.name.as_str();
        let ok = |v: Value| Ok(answer(200, v));
        let done = |status| Ok(Answer { status, kind: "application/json", body: vec![], more: false });
        let list = |key: &str, all: Vec<Value>| {
            let total = all.len();
            let p = paged(all, query);
            let items: Value = serde_json::from_slice(&p.body).unwrap_or_default();
            Ok(Answer { more: p.more, ..answer(200, json!({ "total_count": total, key: items })) })
        };
        let zip = |files: Vec<(String, Vec<u8>)>| Ok(Answer { status: 200, kind: "application/zip", body: crate::zip::pack(&files), more: false });
        let flow_id = |path: &str| number_id(&id(r, "workflows", path));
        let show = |(path, name): &(String, String)| {
            let state = if repo.stopped.contains(path) { "disabled_manually" } else { "active" };
            json!({
                "id": flow_id(path), "node_id": id(r, "workflows", path), "name": name, "path": path, "state": state,
                "html_url": format!("{}/blob/HEAD/{path}", web(r)), "created_at": time(repo.created), "updated_at": time(repo.created),
            })
        };
        let find = |me: &Self, n: &str| {
            let hit = |p: &str| flow_id(p).to_string() == n || p == n || p.rsplit('/').next() == Some(n);
            me.workflows(repo).into_iter().find(|(p, _)| hit(p)).ok_or_else(|| fail("NOT_FOUND", format!("There is no workflow {n}")))
        };
        let on = || match repo.workflows {
            true => Ok(()),
            false => Err(invalid(format!("Workflows are off for {LOCAL_OWNER}/{r}. Turn them on in GH Local Proxy, under Local repositories."))),
        };
        let run_list = |only: Option<String>| {
            let mut all = forge.runs(r)?;
            let wants = |k: &str, v: &str| Some(text(query, k)).is_none_or(|w| w.is_empty() || w.eq_ignore_ascii_case(v));
            let status = text(query, "status");
            let created = text(query, "created");
            all.retain(|r| {
                only.as_ref().is_none_or(|p| *p == r.path)
                    && wants("branch", &r.branch)
                    && wants("event", &r.event)
                    && wants("actor", me())
                    && wants("head_sha", &r.head_sha)
                    && (status.is_empty() || status == r.status || status == r.conclusion)
                    && (created.is_empty() || dated(created, r.created))
            });
            list("workflow_runs", all.iter().map(|r| rest_run(r)).collect())
        };
        // Older attempts are not kept.
        let attempt = |id: &str, n: &str| match self.find_run(r, id)? {
            run if run.attempt.to_string() == n => Ok(run),
            _ => Err(fail("NOT_FOUND", "Only the newest attempt is kept")),
        };
        let logs = |run: Run| {
            let mut files = Vec::new();
            for (i, j) in run.jobs.iter().enumerate() {
                // gh looks for exactly these names.
                let clean = j.name.replace(['/', ':'], "");
                let units: Vec<u16> = clean.encode_utf16().take(90).collect();
                let name = String::from_utf16_lossy(&units).trim().to_owned();
                for s in 0..j.steps.len() {
                    if let Ok(data) = std::fs::read(runs::log_file(forge.home(), &run, i, s + 1)) {
                        files.push((format!("{name}/{}_step.txt", s + 1), data));
                    }
                }
            }
            zip(files)
        };
        let artifact = |run: &Run, i: usize| {
            let a = &run.artifacts[i];
            let id = run.id * 1000 + i as u64;
            json!({
                "id": id, "node_id": format!("{LOCAL_OWNER}/{r}/artifacts/{id}"), "name": a.name, "size_in_bytes": a.size, "expired": false, "created_at": time(a.created),
                "archive_download_url": format!("https://api.github.com/repos/{LOCAL_OWNER}/{r}/actions/artifacts/{id}/zip"),
                "workflow_run": { "id": run.id, "head_branch": run.branch, "head_sha": run.head_sha },
            })
        };
        let artifacts = |runs: Vec<Run>| {
            let name = text(query, "name");
            let all = runs.iter().flat_map(|run| (0..run.artifacts.len()).map(|i| artifact(run, i)));
            list("artifacts", all.filter(|a| name.is_empty() || a["name"] == name).collect())
        };
        let jobs = |run: Run| list("jobs", (0..run.jobs.len()).map(|i| rest_job(&run, i)).collect());

        Some(match (method, rest) {
            ("GET", ["runs"]) => run_list(None),
            ("GET", ["workflows", n, "runs"]) => find(self, n).and_then(|(p, _)| run_list(Some(p))),
            ("GET", ["runs", n]) => self.find_run(r, n).and_then(|run| ok(rest_run(&run))),
            ("GET", ["runs", n, "attempts", at]) => attempt(n, at).and_then(|run| ok(rest_run(&run))),
            ("GET", ["runs", n, "jobs"]) => self.find_run(r, n).and_then(jobs),
            ("GET", ["runs", n, "attempts", at, "jobs"]) => attempt(n, at).and_then(jobs),
            ("GET", ["runs", n, "logs"]) => self.find_run(r, n).and_then(logs),
            ("GET", ["runs", n, "attempts", at, "logs"]) => attempt(n, at).and_then(logs),
            ("GET", ["runs", n, "artifacts"]) => self.find_run(r, n).and_then(|run| artifacts(vec![run])),
            ("GET", ["artifacts"]) => forge.runs(r).and_then(artifacts),
            ("GET", ["artifacts", n, "zip"]) => (|| {
                let n: u64 = n.parse().unwrap_or(0);
                let run = self.find_run(r, &(n / 1000).to_string())?;
                let a = run.artifacts.get((n % 1000) as usize).ok_or_else(|| fail("NOT_FOUND", "Not Found"))?;
                let all = crate::flow::walk(&runs::folder(forge.home(), run.id).join("artifacts").join(&a.name));
                zip(all.into_iter().filter_map(|(n, p)| Some((n, std::fs::read(p).ok()?))).collect())
            })(),
            ("GET", ["jobs", n]) => self.find_job(r, n).and_then(|(run, i)| ok(rest_job(&run, i))),
            ("GET", ["jobs", n, "logs"]) => self.find_job(r, n).map(|(run, i)| {
                let steps = 1..=run.jobs[i].steps.len();
                let body = steps.filter_map(|s| std::fs::read(runs::log_file(forge.home(), &run, i, s)).ok()).flatten().collect();
                Answer { status: 200, kind: "text/plain; charset=utf-8", body, more: false }
            }),
            ("POST", ["runs", n, "cancel" | "force-cancel"]) => self.find_run(r, n).and_then(|run| match run.done() {
                true => Err(fail("CONFLICT", "Cannot cancel a workflow run that is completed.")),
                false => {
                    self.cancel.push(run.id);
                    Ok(answer(202, json!({})))
                }
            }),
            ("DELETE", ["runs", n]) => self.find_run(r, n).and_then(|run| match run.done() {
                true => forge.delete_run(run.id).and_then(|()| done(204)),
                false => Err(invalid("The run is still going. Cancel it first.")),
            }),
            ("POST", ["runs", n, what @ ("rerun" | "rerun-failed-jobs")]) => (|| {
                on()?;
                let run = self.find_run(r, n)?;
                let again: Vec<String> = match *what {
                    "rerun" => run.jobs.iter().map(|j| j.key.clone()).collect(),
                    _ => run.jobs.iter().filter(|j| !matches!(j.conclusion.as_str(), "success" | "skipped")).map(|j| j.key.clone()).collect(),
                };
                self.rerun(run, again)
            })(),
            ("POST", ["jobs", n, "rerun"]) => (|| {
                on()?;
                let (run, i) = self.find_job(r, n)?;
                let key = run.jobs[i].key.clone();
                self.rerun(run, vec![key])
            })(),
            ("GET", ["workflows"]) => list("workflows", self.workflows(repo).iter().map(show).collect()),
            ("GET", ["workflows", n]) => find(self, n).and_then(|w| ok(show(&w))),
            ("PUT", ["workflows", n, what @ ("enable" | "disable")]) => find(self, n).and_then(|(p, _)| {
                let mut repo = repo.clone();
                repo.stopped.retain(|s| *s != p);
                if *what == "disable" {
                    repo.stopped.push(p);
                }
                forge.save_repo(&repo)?;
                done(204)
            }),
            ("POST", ["workflows", n, "dispatches"]) => (|| {
                on()?;
                let (path, _) = find(self, n)?;
                if repo.stopped.contains(&path) {
                    return Err(invalid("The workflow is disabled. Enable it with gh workflow enable."));
                }
                let run = runs::dispatch(forge, repo, &path, text(a, "ref"), a.get("inputs").unwrap_or(&Value::Null))?;
                self.launch.push(run);
                let url = format!("https://api.github.com/repos/{LOCAL_OWNER}/{r}/actions/runs/{run}");
                ok(json!({ "workflow_run_id": run, "run_url": url, "html_url": format!("{}/actions/runs/{run}", web(r)) }))
            })(),
            _ => return None,
        })
    }

    /// Runs the given jobs again, and what comes after them.
    fn rerun(&mut self, mut run: Run, mut again: Vec<String>) -> Res<Answer> {
        if !run.done() {
            return Err(invalid("This workflow run is still going."));
        }
        let flow = crate::flow::read(&run.path, &run.source).map_err(|_| invalid("The workflow file has a mistake. Fix it and push."))?;
        again.extend(flow.jobs().map(|(k, _)| k.clone()).filter(|k| flow.ancestors(k).iter().any(|a| again.contains(a))).collect::<Vec<_>>());
        if again.is_empty() {
            return Err(invalid("No job failed."));
        }
        let mut jobs = Vec::new();
        for (key, about) in flow.jobs() {
            match again.contains(key) {
                true => jobs.push(runs::waiting(key, about)),
                false => jobs.extend(run.jobs.iter().filter(|j| j.key == *key).cloned()),
            }
        }
        // Logs of jobs that stay move along, as their place can change.
        for (i, j) in jobs.iter().enumerate().filter(|(_, j)| j.status == "completed") {
            let old = run.jobs.iter().position(|o| o.name == j.name).unwrap_or(i);
            let next = Run { attempt: run.attempt + 1, id: run.id, ..Default::default() };
            for s in 1..=j.steps.len() {
                let _ = std::fs::copy(runs::log_file(self.forge.home(), &run, old, s), runs::log_file(self.forge.home(), &next, i, s));
            }
        }
        let _ = std::fs::remove_dir_all(runs::folder(self.forge.home(), run.id).join("artifacts"));
        run.artifacts.clear();
        run.jobs = jobs;
        run.attempt += 1;
        (run.status, run.conclusion, run.started, run.updated) = ("queued".into(), String::new(), now(), now());
        self.forge.save_run(&run)?;
        self.launch.push(run.id);
        Ok(answer(201, json!({})))
    }

    pub fn rest_repo(&self, r: &Repo) -> Value {
        let dir = self.forge.dir(&r.name);
        let open = self.forge.items(&r.name).unwrap_or_default().iter().filter(|i| i.state() == "OPEN").count();
        json!({
            "id": number_id(&r.name), "node_id": id(&r.name, "repo", &r.name), "name": r.name, "full_name": format!("{LOCAL_OWNER}/{}", r.name),
            "owner": rest_owner(), "private": true, "visibility": "private", "description": r.description, "homepage": r.homepage,
            "html_url": web(&r.name), "clone_url": format!("{}.git", web(&r.name)), "ssh_url": format!("git@github.com:{LOCAL_OWNER}/{}.git", r.name),
            "url": format!("https://api.github.com/repos/{LOCAL_OWNER}/{}", r.name), "created_at": time(r.created), "fork": false, "archived": false,
            "default_branch": git(&dir, &["symbolic-ref", "--short", "HEAD"]).unwrap_or_default(), "open_issues_count": open, "has_issues": true,
            "permissions": { "admin": true, "push": true, "pull": true },
        })
    }

    fn rest_issue(&self, r: &Repo, i: &Item) -> Value {
        let n = &r.name;
        let mut v = json!({
            "id": number_id(&id(n, "items", i.number)), "node_id": id(n, "items", i.number), "number": i.number, "title": i.title, "body": i.body,
            "state": if i.state() == "OPEN" { "open" } else { "closed" }, "state_reason": if i.reason.is_empty() { Value::Null } else { i.reason.to_lowercase().into() },
            "user": rest_user(&i.author), "comments": i.comments.len(), "html_url": item_url(n, i),
            "url": format!("https://api.github.com/repos/{LOCAL_OWNER}/{n}/issues/{}", i.number),
            "labels": i.labels.iter().filter_map(|k| r.labels.iter().find(|l| l.name == *k)).map(|l| rest_label(n, l)).collect::<Vec<_>>(),
            "assignees": i.assignees.iter().map(|a| rest_user(a)).collect::<Vec<_>>(), "assignee": i.assignees.first().map(|a| rest_user(a)),
            "milestone": null, "locked": false, "author_association": "OWNER",
            "created_at": time(i.created), "updated_at": time(i.updated), "closed_at": i.closed.map(time),
        });
        if i.pull.is_some() {
            v["pull_request"] = json!({ "url": format!("https://api.github.com/repos/{LOCAL_OWNER}/{n}/pulls/{}", i.number), "html_url": item_url(n, i) });
        }
        v
    }

    pub fn rest_pull(&self, r: &Repo, i: &Item) -> Value {
        let mut v = self.rest_issue(r, i);
        let Some(p) = &i.pull else { return v };
        let side = |name: &str, sha: &str| json!({ "ref": name, "sha": sha, "label": format!("{LOCAL_OWNER}:{name}"), "user": rest_owner(), "repo": self.rest_repo(r) });
        let base = if p.merged.is_some() { p.base_oid.clone() } else { self.forge.tip(&r.name, &p.base).unwrap_or_default() };
        v["draft"] = p.draft.into();
        v["head"] = side(&p.head, &p.head_oid);
        v["base"] = side(&p.base, &base);
        v["merged"] = p.merged.is_some().into();
        v["merged_at"] = p.merged.map_or(Value::Null, |t| time(t).into());
        v["merge_commit_sha"] = if p.merged.is_some() { p.merge_commit.as_str().into() } else { Value::Null };
        v["mergeable"] = if i.state() == "OPEN" { self.forge.mergeable(&r.name, p).into() } else { Value::Null };
        v["url"] = v["pull_request"]["url"].take();
        v.as_object_mut().unwrap().remove("pull_request");
        v
    }
}

fn job_url(r: &Run, i: usize) -> String {
    format!("{}/actions/runs/{}/job/{}", web(&r.repo), r.id, r.job_id(i))
}

fn or_null(s: &str) -> Value {
    if s.is_empty() { Value::Null } else { s.into() }
}

fn rest_run(r: &Run) -> Value {
    let api = format!("https://api.github.com/repos/{LOCAL_OWNER}/{}/actions/runs/{}", r.repo, r.id);
    json!({
        "id": r.id, "node_id": id(&r.repo, "runs", r.id), "name": r.workflow, "display_title": r.title, "path": r.path, "event": r.event,
        "status": r.status, "conclusion": or_null(&r.conclusion), "workflow_id": number_id(&id(&r.repo, "workflows", &r.path)),
        "run_number": r.number, "run_attempt": r.attempt, "head_branch": r.branch, "head_sha": r.head_sha,
        "created_at": time(r.created), "updated_at": time(r.updated), "run_started_at": time(r.started),
        "html_url": format!("{}/actions/runs/{}", web(&r.repo), r.id), "url": api, "jobs_url": format!("{api}/jobs"), "logs_url": format!("{api}/logs"),
        "head_commit": { "id": r.head_sha, "message": r.title }, "actor": rest_user(me()), "triggering_actor": rest_user(me()),
        "head_repository": { "name": r.repo, "owner": rest_owner() }, "repository": { "name": r.repo, "owner": rest_owner() },
    })
}

fn rest_job(r: &Run, i: usize) -> Value {
    let j = &r.jobs[i];
    // gh wants a time everywhere; this is how it writes "none".
    let when = |t: f64| if t > 0.0 { time(t) } else { "0001-01-01T00:00:00Z".into() };
    let one = |(n, s): (usize, &runs::Step)| {
        json!({
            "name": s.name, "number": n + 1, "status": s.status, "conclusion": or_null(&s.conclusion),
            "started_at": when(s.started), "completed_at": when(s.completed),
        })
    };
    json!({
        "id": r.job_id(i), "run_id": r.id, "run_attempt": r.attempt, "name": j.name, "status": j.status, "conclusion": or_null(&j.conclusion),
        "started_at": when(j.started), "completed_at": when(j.completed), "html_url": job_url(r, i), "head_sha": r.head_sha, "workflow_name": r.workflow,
        "steps": j.steps.iter().enumerate().map(one).collect::<Vec<_>>(), "runner_name": "This PC", "labels": [],
    })
}

/// `>=2026-01-01` and the like. Compares days, or moments when given.
fn dated(rule: &str, at: f64) -> bool {
    let at = time(at);
    let cut = |d: &str| at[..d.len().min(at.len())].to_owned();
    if let Some((a, b)) = rule.split_once("..") {
        return (a == "*" || cut(a).as_str() >= a) && (b == "*" || cut(b).as_str() <= b);
    }
    let sign = rule.len() - rule.trim_start_matches(['<', '>', '=']).len();
    let (sign, day) = rule.split_at(sign);
    let order = cut(day).as_str().cmp(day);
    match sign {
        ">" => order.is_gt(),
        ">=" => order.is_ge(),
        "<" => order.is_lt(),
        "<=" => order.is_le(),
        _ => order.is_eq(),
    }
}

fn unescape(s: &str) -> String {
    let (b, mut out, mut i) = (s.as_bytes(), Vec::new(), 0);
    while i < b.len() {
        let hex = (b[i] == b'%').then(|| s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())).flatten();
        out.push(hex.unwrap_or(b[i]));
        i += if hex.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn paged(all: Vec<Value>, query: &Args) -> Answer {
    let number = |k: &str, or: usize| text(query, k).parse().unwrap_or(or).max(1);
    let (size, at) = (number("per_page", 30).min(100), number("page", 1));
    let start = (at - 1).saturating_mul(size).min(all.len());
    let end = (start + size).min(all.len());
    let mut a = answer(200, all[start..end].into());
    a.more = end < all.len();
    a
}

fn rest_user(login: &str) -> Value {
    json!({ "login": login, "id": number_id(login), "node_id": user(login)["id"], "type": "User", "html_url": format!("https://github.com/{login}") })
}

/// An organisation on purpose: for a user, `gh repo create` would make some
/// repositories under the signed-in GitHub account instead.
fn rest_owner() -> Value {
    json!({ "login": LOCAL_OWNER, "id": number_id(LOCAL_OWNER), "node_id": owner()["id"], "type": "Organization", "html_url": owner()["url"] })
}

fn rest_label(repo: &str, l: &Label) -> Value {
    json!({ "id": number_id(&id(repo, "labels", &l.name)), "node_id": id(repo, "labels", &l.name), "name": l.name, "color": l.color, "description": l.description, "default": false })
}

fn rest_comment(repo: &str, i: &Item, c: &Comment) -> Value {
    json!({
        "id": c.id, "node_id": comment(repo, i, c)["id"], "user": rest_user(&c.author), "body": c.body, "created_at": time(c.created),
        "updated_at": time(c.created), "html_url": comment(repo, i, c)["url"], "author_association": "OWNER",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_words() {
        let item = |number, title: &str, labels: &[&str], open: bool| Item {
            number,
            title: title.into(),
            labels: labels.iter().map(|s| s.to_string()).collect(),
            closed: (!open).then_some(1.0),
            author: "ann".into(),
            ..Default::default()
        };
        let all = [item(3, "Crash on start", &["bug"], true), item(2, "Add a crash log", &["good first issue"], true), item(1, "Old crash", &["bug"], false)];
        let find = |q: &str| {
            let mut l = all.to_vec();
            search(q, &mut l);
            l.iter().map(|i| i.number).collect::<Vec<_>>()
        };
        assert_eq!(find("repo:local.pc/x is:issue state:open crash"), [3, 2]);
        assert_eq!(find("label:\"good first issue\""), [2]);
        assert_eq!(find("-label:bug"), [2]);
        assert_eq!(find("author:ann state:closed"), [1]);
        assert_eq!(find("sort:created-asc crash"), [1, 2, 3]);
        assert_eq!(find("review-requested:ann"), [0u64; 0]);
        assert_eq!(find("is:pr"), [0u64; 0]);
    }
}
