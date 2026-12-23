use crate::{store::Store, tls::Authority};
use bytes::Bytes;
use glp_core::{throttle::Throttle, *};
use hyper::HeaderMap;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::{Notify, Semaphore, oneshot, watch};

const KEEP_EXCHANGES: usize = 2000;
const KEEP_DETAILS: usize = 300;
const CACHE_BYTES: usize = 64 << 20;

pub struct State {
    pub home: PathBuf,
    pub socket: PathBuf,
    pub started: f64,
    pub control_token: String,
    pub settings: watch::Sender<Settings>,
    pub throttle: Mutex<Throttle>,
    pub slots: Mutex<(u32, Arc<Semaphore>)>,
    pub turns: Mutex<HashMap<(String, String), Arc<tokio::sync::Mutex<()>>>>,
    pub client: reqwest::Client,
    pub authority: Authority,
    pub store: Store,
    pub stop: Notify,
    /// Pushes that git is delivering now, by ticket.
    pub pushes: Mutex<HashMap<String, Delivery>>,
    /// Local repositories on their way to GitHub.
    pub plays: Mutex<HashMap<String, crate::play::Playback>>,
    /// Shown by our own requests that the person approved already.
    /// Folders that gh was last used in for local repositories.
    pub callers: Mutex<Vec<std::path::PathBuf>>,
    pub passes: Mutex<crate::there::Passes>,
    /// What GitHub runs, by the local repository.
    pub there: Mutex<HashMap<String, crate::there::There>>,
    pub there_turn: tokio::sync::Mutex<()>,
    /// Pushes that wait to be sent to GitHub.
    pub queue: Mutex<crate::queue::Queue>,
    pub mirrors: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub local: Mutex<BTreeMap<String, glp_core::LocalRepo>>,
    forge: Mutex<crate::forge::Forge>,
    /// Branches and tags of local repositories, as last seen.
    /// When the app last asked.
    pub app_seen: Mutex<f64>,
    pub push_contact: Mutex<Option<PushContact>>,
    pub refs: Mutex<HashMap<String, BTreeMap<String, String>>>,
    /// Runs that are going, with their stop signal.
    pub running: Mutex<HashMap<u64, tokio_util::sync::CancellationToken>>,
    /// Jobs share the computer.
    pub job_slots: Semaphore,
    pub groups: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub batches: crate::batch::Batches,
    log: Mutex<Log>,
    cache: Mutex<Cache>,
}

#[derive(Default)]
pub struct Delivery {
    /// Decided at the start: keep it here, or pass it on right away.
    pub hold: bool,
    /// Set once the hook has reported what is in it.
    pub waiting: Option<u64>,
}

#[derive(Default)]
pub struct Log {
    rev: u64,
    next_id: u64,
    pub items: VecDeque<Exchange>,
    details: VecDeque<(u64, Detail)>,
    held: HashMap<u64, oneshot::Sender<bool>>,
    pub stats: Stats,
    pub repos: BTreeMap<String, RepoView>,
    pub clients: BTreeMap<String, u64>,
    pub listening: String,
    pub listen_error: Option<String>,
}

#[derive(Clone)]
pub struct Cached {
    pub at: f64,
    pub account: String,
    pub etag: Option<String>,
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Bytes,
}

#[derive(Default)]
struct Cache {
    map: HashMap<[u8; 32], Cached>,
    order: VecDeque<[u8; 32]>,
    bytes: usize,
}

pub fn random_token() -> String {
    let mut raw = [0u8; 18];
    getrandom::fill(&mut raw).expect("the system has no random numbers");
    raw.iter().map(|b| format!("{b:02x}")).collect()
}

impl State {
    pub fn open(home: PathBuf) -> Result<Self, String> {
        let file = home.join("settings.json");
        let mut settings: Settings = match std::fs::read(&file) {
            Ok(raw) => serde_json::from_slice(&raw).map_err(|e| format!("{}: {e}", file.display()))?,
            Err(_) => Settings::default(),
        };
        if settings.access_key.is_empty() {
            settings.access_key = random_token();
        }
        if settings.git_key.is_empty() {
            settings.git_key = random_token();
        }
        let store = Store::open(&home.join("log.sqlite"), settings.keep_days)?;
        let queue = crate::queue::Queue::open(&home, settings.keep_days)?;
        let mut items: VecDeque<Exchange> = store.recent(500)?.into();
        items.retain(|e| !queue.all.contains_key(&e.id));
        items.extend(queue.all.values().map(|w| w.exchange.clone()));
        let next_id = items.iter().map(|e| e.id).max().unwrap_or(0).max(queue.last) + 1;
        let mut log = Log { next_id, items, ..Default::default() };
        // The app asks for changes since 0, so history needs a revision too.
        for (i, item) in log.items.iter_mut().enumerate() {
            item.rev = i as u64 + 1;
        }
        log.rev = log.items.len() as u64;
        for i in 0..log.items.len() {
            let e = log.items[i].clone();
            log.count_repo(&e);
        }
        // Compressed answers are passed on untouched, and redirects are the
        // client's business. A system proxy could point back at us.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .http1_only()
            .connect_timeout(std::time::Duration::from_secs(20))
            .build()
            .map_err(|e| e.to_string())?;
        let state = Self {
            socket: home.join("gh.sock"),
            authority: Authority::open(&home)?,
            started: now(),
            control_token: random_token(),
            slots: Mutex::new((
                settings.throttle.max_concurrent,
                Arc::new(Semaphore::new(settings.throttle.max_concurrent.max(1) as usize)),
            )),
            settings: watch::channel(settings).0,
            throttle: Default::default(),
            turns: Default::default(),
            client,
            store,
            stop: Notify::new(),
            pushes: Default::default(),
            plays: Default::default(),
            callers: Default::default(),
            passes: Default::default(),
            there: Default::default(),
            there_turn: Default::default(),
            queue: Mutex::new(queue),
            mirrors: Default::default(),
            local: Default::default(),
            forge: Mutex::new(crate::forge::Forge::open(&home)?),
            app_seen: Default::default(),
            push_contact: Default::default(),
            refs: Default::default(),
            running: Default::default(),
            job_slots: Semaphore::new(2),
            groups: Default::default(),
            batches: Default::default(),
            log: Mutex::new(log),
            cache: Default::default(),
            home,
        };
        state.save_settings()?;
        Ok(state)
    }

    /// Take this before `local`, never after.
    /// One failed request must not lock out the ones after it.
    pub fn forge(&self) -> MutexGuard<'_, crate::forge::Forge> {
        self.forge.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn log(&self) -> MutexGuard<'_, Log> {
        self.log.lock().unwrap()
    }

    fn save_settings(&self) -> Result<(), String> {
        let text = serde_json::to_string_pretty(&*self.settings.borrow()).unwrap();
        std::fs::write(self.home.join("settings.json"), text).map_err(|e| format!("Could not save settings: {e}"))
    }

    pub fn change_settings(&self, mut new: Settings) -> Result<(), String> {
        if new.port < 1024 {
            return Err("Pick a port from 1024 up.".into());
        }
        if new.access_key.trim().is_empty() {
            new.access_key = random_token();
        }
        // Git already has this key in its settings.
        new.git_key = self.settings.borrow().git_key.clone();
        new.repo_folder = new.repo_folder.trim().to_owned();
        if !new.repo_folder.is_empty() {
            let f = std::path::Path::new(&new.repo_folder);
            if !f.is_absolute() {
                return Err("Give the whole path of the folder, such as D:\\Repos.".into());
            }
            std::fs::create_dir_all(f).map_err(|e| format!("{}: {e}", f.display()))?;
        }
        new.batch_ms = new.batch_ms.min(10_000);
        new.throttle.max_concurrent = new.throttle.max_concurrent.clamp(1, 100);
        self.settings.send_replace(new);
        self.save_settings()
    }

    /// Places for requests in flight. A changed setting starts a fresh pool;
    /// requests under way finish on the old one.
    pub fn slots(&self) -> Arc<Semaphore> {
        let wanted = self.settings.borrow().throttle.max_concurrent.max(1);
        let mut slots = self.slots.lock().unwrap();
        if slots.0 != wanted {
            *slots = (wanted, Arc::new(Semaphore::new(wanted as usize)));
        }
        slots.1.clone()
    }

    /// One at a time for each copy of a repository on GitHub.
    pub fn mirror(&self, repo: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.mirrors.lock().unwrap().entry(repo.to_ascii_lowercase()).or_default().clone()
    }

    pub fn cached(&self, key: &[u8; 32]) -> Option<Cached> {
        self.cache.lock().unwrap().map.get(key).cloned()
    }

    pub fn remember(&self, key: [u8; 32], entry: Cached) {
        if entry.body.len() > CACHE_BYTES / 8 {
            return;
        }
        let mut c = self.cache.lock().unwrap();
        c.bytes += entry.body.len();
        match c.map.insert(key, entry) {
            Some(old) => c.bytes -= old.body.len(),
            None => c.order.push_back(key),
        }
        while c.bytes > CACHE_BYTES {
            let Some(oldest) = c.order.pop_front() else { break };
            if let Some(old) = c.map.remove(&oldest) {
                c.bytes -= old.body.len();
            }
        }
    }

    /// After a write, answers from memory could be wrong. ETags stay valid.
    pub fn expire(&self, account: &str) {
        self.batches.expire(account);
        for entry in self.cache.lock().unwrap().map.values_mut() {
            if entry.account == account {
                entry.at = 0.0;
            }
        }
    }

    pub fn snapshot(&self, since: u64) -> Snapshot {
        *self.app_seen.lock().unwrap() = now();
        let settings = self.settings.borrow().clone();
        let quotas = self.throttle.lock().unwrap().view(now(), &settings.throttle);
        let log = self.log();
        Snapshot {
            version: env!("CARGO_PKG_VERSION").into(),
            build: glp_core::Build::this(),
            started: self.started,
            rev: log.rev,
            listening: log.listening.clone(),
            listen_error: log.listen_error.clone(),
            lan_addresses: lan_addresses(),
            socket: self.socket.display().to_string(),
            ca_path: self.authority.cert_path.display().to_string(),
            stats: log.stats.clone(),
            quotas,
            repos: log.repos.values().cloned().collect(),
            clients: log.clients.clone(),
            push_contact: self.push_contact.lock().unwrap().clone(),
            local: {
                let mut all: Vec<_> = self.local.lock().unwrap().values().cloned().collect();
                all.iter_mut().for_each(|r| r.missing = !std::path::Path::new(&r.path).exists());
                // In the usual folder, a missing one was deleted.
                let usual = self.home.join("repos");
                all.retain(|r| !r.missing || !std::path::Path::new(&r.path).starts_with(&usual));
                all
            },
            repo_folder: crate::local::folder(self).display().to_string(),
            changed: log.items.iter().filter(|e| e.rev > since).cloned().collect(),
            settings,
        }
    }
}

/// The one that this computer uses itself comes first. The others are often of
/// virtual machines.
fn lan_addresses() -> Vec<String> {
    let all = if_addrs::get_if_addrs().unwrap_or_default();
    // This sends nothing. It only asks which way it would go.
    let way = std::net::UdpSocket::bind("0.0.0.0:0").and_then(|s| s.connect("192.0.2.1:9").and_then(|()| s.local_addr()));
    let main = way.map(|a| a.ip().to_string()).unwrap_or_default();
    let mut found: Vec<String> = all
        .iter()
        .filter(|i| !i.is_loopback() && !i.is_link_local())
        .filter(|i| i.ip().is_ipv4())
        .map(|i| i.ip().to_string())
        .collect();
    found.sort_by_key(|ip| *ip != main);
    found
}

impl Log {
    pub fn add(&mut self, mut e: Exchange) -> u64 {
        e.id = self.next_id;
        self.next_id += 1;
        self.rev += 1;
        e.rev = self.rev;
        self.stats.requests += 1;
        self.stats.writes += e.write as u64;
        *self.clients.entry(e.client.clone()).or_default() += 1;
        let id = e.id;
        self.items.push_back(e);
        while self.items.len() > KEEP_EXCHANGES {
            // Those that wait for the user can be old.
            let Some(i) = self.items.iter().position(|e| e.phase != Phase::Held) else { break };
            self.items.remove(i);
        }
        id
    }

    pub fn update(&mut self, id: u64, change: impl FnOnce(&mut Exchange)) -> Option<Exchange> {
        self.rev += 1;
        let rev = self.rev;
        let e = self.items.iter_mut().rev().find(|e| e.id == id)?;
        change(e);
        e.rev = rev;
        Some(e.clone())
    }

    pub fn count_repo(&mut self, e: &Exchange) {
        let Some(name) = &e.repo else { return };
        let r = self.repos.entry(name.to_ascii_lowercase()).or_default();
        r.name = name.clone();
        r.requests += 1;
        r.writes += e.write as u64;
        r.failed += (e.phase == Phase::Failed || e.status.is_some_and(|s| s >= 400)) as u64;
        r.last = r.last.max(e.started);
        if e.folder.is_some() {
            r.folder = e.folder.clone();
        }
    }

    pub fn detail(&mut self, id: u64) -> &mut Detail {
        if let Some(i) = self.details.iter().position(|(d, _)| *d == id) {
            return &mut self.details[i].1;
        }
        self.details.push_back((id, Detail::default()));
        if self.details.len() > KEEP_DETAILS {
            self.details.pop_front();
        }
        &mut self.details.back_mut().unwrap().1
    }

    pub fn find_detail(&self, id: u64) -> Option<Detail> {
        self.details.iter().find(|(d, _)| *d == id).map(|(_, d)| d.clone())
    }

    pub fn hold(&mut self, id: u64) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel();
        self.held.insert(id, tx);
        rx
    }

    pub fn unhold(&mut self, id: u64) {
        self.held.remove(&id);
    }

    /// False when the request is no longer waiting.
    pub fn decide(&mut self, id: u64, approve: bool) -> bool {
        self.held.remove(&id).is_some_and(|tx| tx.send(approve).is_ok())
    }
}
