use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// User settings, stored as `settings.json` in the home folder.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub port: u16,
    /// Accept clients from other machines. Off means loopback only.
    pub lan: bool,
    /// Password other machines must send as proxy password.
    pub access_key: String,
    pub throttle: ThrottleSettings,
    /// Revalidate repeated GETs with their ETag. An unchanged answer is free.
    pub etag_cache: bool,
    /// Answer an identical read from memory for this many seconds. 0 is off.
    pub reuse_secs: u32,
    /// Overlapping identical reads share one request, and GraphQL reads that
    /// pile up go out as one.
    pub batch: bool,
    /// How long reads gather at most while another one is under way.
    pub batch_ms: u32,
    /// Keep writes waiting until they are approved in the app.
    pub hold_writes: bool,
    pub keep_days: u32,
    /// Keep git pushes here until they are sent from the app. Git does not wait.
    pub hold_pushes: bool,
    /// Proves that a push comes from this user's git. Kept in git's settings.
    pub git_key: String,
    /// Where new local repositories go. Empty is `repos` in the home folder.
    pub repo_folder: String,
    /// `gh repo create` makes the repository on this computer.
    pub work_locally: bool,
    /// The app asks GitHub once a day whether there is a new version.
    pub look_for_updates: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            port: 9418,
            lan: false,
            access_key: String::new(),
            throttle: ThrottleSettings::default(),
            etag_cache: true,
            reuse_secs: 0,
            batch: true,
            batch_ms: 1000,
            hold_writes: false,
            keep_days: 7,
            hold_pushes: true,
            git_key: String::new(),
            repo_folder: String::new(),
            work_locally: false,
            look_for_updates: true,
        }
    }
}

/// Defaults stay below GitHub's published secondary limits:
/// 100 concurrent, 900 REST points and 2000 GraphQL points a minute.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThrottleSettings {
    pub enabled: bool,
    pub max_concurrent: u32,
    pub rest_points_per_min: u32,
    pub graphql_points_per_min: u32,
    pub write_gap_ms: u32,
    /// Start spreading requests out when this share of the quota is left.
    pub reserve_percent: u32,
    /// Give up and answer 429 instead of waiting longer than this.
    pub max_wait_secs: u32,
}

impl Default for ThrottleSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_concurrent: 20,
            rest_points_per_min: 700,
            graphql_points_per_min: 1500,
            write_gap_ms: 1000,
            reserve_percent: 15,
            max_wait_secs: 600,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Held,
    Throttled,
    Sent,
    Done,
    Failed,
    Rejected,
    /// Another push of the same branch took its place.
    Replaced,
    /// The client hung up before there was an answer.
    Abandoned,
    /// Encrypted tunnel; only sizes are known.
    Tunnel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Served {
    GitHub,
    /// GitHub said "not modified"; costs no quota.
    Revalidated,
    /// Answered from memory without asking GitHub.
    Memory,
    /// About a local repository, answered here.
    Local,
    /// The same read was under way already.
    Shared,
    /// Sent together with other reads.
    Batch,
}

/// One request as shown in the app. `rev` grows on every change.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Exchange {
    pub id: u64,
    pub rev: u64,
    pub started: f64,
    pub method: String,
    pub host: String,
    pub path: String,
    /// GraphQL operation name.
    pub operation: Option<String>,
    pub write: bool,
    pub resource: String,
    pub repo: Option<String>,
    pub client: String,
    /// The `gh` command, when the caller runs on this machine.
    pub command: Option<String>,
    pub folder: Option<String>,
    /// Short hash that tells credentials apart. Never the credential.
    pub account: String,
    pub phase: Phase,
    pub served: Served,
    pub status: Option<u16>,
    pub wait_ms: u64,
    pub wait_reason: Option<String>,
    pub total_ms: u64,
    pub bytes_up: u64,
    pub bytes_down: u64,
    pub error: Option<String>,
    /// How many reads were sent together. 0 when it went alone.
    #[serde(default)]
    pub batch: u32,
    /// What happened to a push so far, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<PushStep>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PushStep {
    pub at: f64,
    pub what: String,
}

/// Headers and bodies. Kept in memory only.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Detail {
    pub request_headers: Vec<(String, String)>,
    pub request_body: String,
    pub response_headers: Vec<(String, String)>,
    pub response_body: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuotaView {
    pub account: String,
    pub resource: String,
    pub limit: u32,
    pub remaining: u32,
    pub reset: f64,
    pub blocked_until: Option<f64>,
    pub pacing: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Stats {
    pub requests: u64,
    pub writes: u64,
    pub revalidated: u64,
    pub from_memory: u64,
    pub throttled: u64,
    pub wait_ms: u64,
    pub limit_hits: u64,
    /// Reads answered along with an identical one.
    pub shared: u64,
    /// Reads that were sent together, in so many requests.
    pub batched: u64,
    pub batches: u64,
    pub bytes_down: u64,
}

impl Stats {
    /// Requests that GitHub never got to see.
    pub fn saved(&self) -> u64 {
        self.from_memory + self.shared + self.batched.saturating_sub(self.batches)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RepoView {
    pub name: String,
    pub folder: Option<String>,
    pub requests: u64,
    pub writes: u64,
    pub failed: u64,
    pub last: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub version: String,
    #[serde(default)]
    pub build: Build,
    pub started: f64,
    pub rev: u64,
    pub listening: String,
    pub listen_error: Option<String>,
    pub lan_addresses: Vec<String>,
    pub socket: String,
    pub ca_path: String,
    pub settings: Settings,
    pub stats: Stats,
    pub quotas: Vec<QuotaView>,
    pub repos: Vec<RepoView>,
    #[serde(default)]
    pub local: Vec<LocalRepo>,
    /// Where new local repositories go now.
    #[serde(default)]
    pub repo_folder: String,
    /// The last time git came by to push to GitHub, also with nothing to send.
    #[serde(default)]
    pub push_contact: Option<PushContact>,
    /// Requests per client name.
    pub clients: BTreeMap<String, u64>,
    /// Only the exchanges that changed since the asked revision.
    pub changed: Vec<Exchange>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PushContact {
    pub repo: String,
    pub at: f64,
    /// Why GitHub could not be asked.
    pub error: Option<String>,
}

/// A push that arrived, sent by the hook to the daemon.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Push {
    /// Ties the hook to the connection it serves.
    pub ticket: String,
    pub repo: String,
    /// Where GitHub is reached.
    #[serde(default)]
    pub upstream: String,
    /// Such as "push main" or "force push main".
    pub summary: String,
    /// Commits and diff, as shown for approval.
    pub text: String,
    /// For a repository kept on this computer. Never held.
    #[serde(default)]
    pub local: bool,
    #[serde(default)]
    pub changes: Vec<PushChange>,
}

/// A branch or tag. All zeros stand for one that is not there.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PushChange {
    pub name: String,
    pub old: String,
    pub new: String,
}

/// Owner of the repositories kept on this computer. GitHub allows no dots in
/// owner names, so it can never be somebody's account there.
pub const LOCAL_OWNER: &str = "local.pc";

/// A repository kept on this computer.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LocalRepo {
    pub name: String,
    pub path: String,
    /// The branch a clone starts on. None while nothing was pushed.
    pub branch: Option<String>,
    pub branches: usize,
    /// Newest commit: its first line and time.
    pub subject: String,
    pub updated: f64,
    /// Issues and pull requests, newest first.
    #[serde(default)]
    pub items: Vec<LocalItem>,
    /// Whether workflows may run. Only the app can change it.
    #[serde(default)]
    pub run_workflows: bool,
    /// Workflow files on the default branch.
    #[serde(default)]
    pub workflows: usize,
    /// Newest first.
    #[serde(default)]
    pub runs: Vec<LocalRun>,
    /// Its workflow files.
    #[serde(default)]
    pub flows: Vec<LocalFlow>,
    /// GitHub is being asked about them, or told to switch one.
    pub flows_asking: bool,
    /// Why GitHub did not switch the last one.
    pub flows_error: Option<String>,
    /// The project folder it was made from.
    #[serde(default)]
    pub project: Option<Project>,
    /// What GitHub has not got yet.
    #[serde(default)]
    pub outbox: Outbox,
    /// Was there before and is used where it is.
    #[serde(default)]
    pub in_place: bool,
    /// Its folder cannot be found now, perhaps on a drive that is not there.
    #[serde(default)]
    pub missing: bool,
}

/// Everything that happened in a local repository since GitHub last heard.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Outbox {
    pub count: usize,
    /// The first of them, in words.
    pub steps: Vec<String>,
    /// `owner/name` on GitHub. Empty until it was sent once.
    pub target: String,
    /// gh was told to make a public one.
    pub public: bool,
    pub running: bool,
    /// Steps that this or the last playback did.
    pub done: usize,
    pub error: Option<String>,
    /// The branches with something new for GitHub.
    #[serde(default)]
    pub branches: Vec<OutBranch>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OutBranch {
    pub name: String,
    /// Goes along. Otherwise it stays here until someone says so.
    pub goes: bool,
    /// The pull request on its way that cannot do without it.
    pub needed: Option<u64>,
}

/// Whether a branch goes to GitHub with the rest.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BranchChoice {
    pub name: String,
    pub goes: bool,
}

/// How to send it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PushAll {
    /// `owner/name` or a name on GitHub, when it is not the usual one.
    pub to: Option<String>,
    /// Whether a new repository is public. As gh was told, if not given.
    pub public: Option<bool>,
    /// Go on in a repository that has something in it.
    pub existing: bool,
    /// Leave out the step that comes next.
    pub skip: bool,
}

/// A folder in which someone works, next to its local repository.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub path: String,
    pub branch: String,
    /// Files with changes that are not committed.
    pub changed: usize,
    /// Commits that are not pushed to the local repository.
    pub ahead: usize,
    pub missing: bool,
    /// The names of its remotes for the local repository and for GitHub, or
    /// empty.
    #[serde(default)]
    pub here: String,
    #[serde(default)]
    pub hub: String,
    /// `owner/name` on GitHub, from the address of `origin`.
    #[serde(default)]
    pub origin: String,
    /// `git push` goes to the local repository.
    #[serde(default)]
    pub pushes_here: bool,
}

/// A workflow run of a local repository.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LocalRun {
    pub id: u64,
    pub title: String,
    pub workflow: String,
    pub event: String,
    pub branch: String,
    /// queued, in_progress or completed.
    pub status: String,
    /// success, failure, cancelled or skipped.
    pub conclusion: String,
    pub started: f64,
    pub updated: f64,
}

/// A workflow file of a local repository.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LocalFlow {
    pub path: String,
    pub name: String,
    /// Starts by itself, as long as the repository runs workflows at all.
    pub on: bool,
    /// Its gh may act on GitHub as the person who is signed in.
    pub login: bool,
    /// Whether GitHub runs it too. None if it is not there, or nobody asked yet.
    pub github: Option<bool>,
}

/// Changes what a workflow may do. What is not given stays.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FlowChange {
    /// Its path, or only the name of the file.
    pub file: String,
    pub on: Option<bool>,
    pub login: Option<bool>,
    /// Whether GitHub runs it. Happens afterwards, see `LocalRepo::flows_asking`.
    pub github: Option<bool>,
}

/// A look into a run, with the end of one step's log.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunDetail {
    pub id: u64,
    pub status: String,
    pub conclusion: String,
    pub jobs: Vec<RunJob>,
    pub artifacts: Vec<String>,
    /// What the log is of, as places in the lists.
    pub job: usize,
    pub step: usize,
    pub log: String,
    /// The log is longer and only its end is here.
    pub cut: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunJob {
    pub name: String,
    pub status: String,
    pub conclusion: String,
    pub started: f64,
    pub completed: f64,
    /// Errors and warnings.
    pub notes: Vec<String>,
    pub steps: Vec<RunStep>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunStep {
    pub name: String,
    pub status: String,
    pub conclusion: String,
    pub started: f64,
    pub completed: f64,
}

/// What to look at. The daemon picks what is of interest now if not given.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Look {
    pub run: u64,
    pub job: Option<usize>,
    pub step: Option<usize>,
}

/// An issue or pull request of a local repository.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LocalItem {
    pub number: u64,
    pub title: String,
    /// OPEN, CLOSED or MERGED.
    pub state: String,
    pub pull: bool,
    pub author: String,
    pub labels: Vec<String>,
    pub comments: usize,
    pub updated: f64,
}

/// Where the app finds the daemon. Stored as `control.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Control {
    pub port: u16,
    pub token: String,
    pub pid: u32,
}

/// The version with the commit, for the command line.
pub const VERSION: &str = env!("GLP_VERSION");

/// Tells one build of a version from another.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Build {
    /// Short, with a plus when there were changes that are in no commit.
    /// Empty when it was not built from a repository.
    pub commit: String,
    pub at: f64,
}

impl Build {
    /// The one this program is of.
    pub fn this() -> Self {
        Self { commit: env!("GLP_COMMIT").into(), at: env!("GLP_BUILT").parse().unwrap_or(0.0) }
    }
}
