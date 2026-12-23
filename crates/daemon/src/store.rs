//! Keeps the request log across restarts. Bodies and headers never get here.

use glp_core::{Exchange, now};
use rusqlite::{Connection, params};
use std::path::Path;
use std::sync::mpsc::{Sender, channel};

enum Job {
    Save(Box<Exchange>),
    Flush(Sender<()>),
}

pub struct Store {
    jobs: Sender<Job>,
    recent: std::sync::Mutex<Vec<Exchange>>,
}

impl Store {
    pub fn open(path: &Path, keep_days: u32) -> Result<Self, String> {
        let err = |e: rusqlite::Error| format!("{}: {e}", path.display());
        let db = Connection::open(path).map_err(err)?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS exchange(id INTEGER PRIMARY KEY, started REAL NOT NULL, json TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS exchange_started ON exchange(started);",
        )
        .map_err(err)?;
        let oldest = now() - keep_days as f64 * 86400.0;
        db.execute("DELETE FROM exchange WHERE started < ?1", params![oldest]).map_err(err)?;
        let mut recent: Vec<Exchange> = {
            let mut q = db.prepare("SELECT json FROM exchange ORDER BY id DESC LIMIT 500").map_err(err)?;
            let rows = q.query_map([], |r| r.get::<_, String>(0)).map_err(err)?;
            rows.flatten().filter_map(|j| serde_json::from_str(&j).ok()).collect()
        };
        recent.reverse();
        let (jobs, inbox) = channel();
        std::thread::spawn(move || {
            for job in inbox {
                match job {
                    Job::Save(e) => {
                        let json = serde_json::to_string(&*e).unwrap_or_default();
                        let sql = "INSERT OR REPLACE INTO exchange(id, started, json) VALUES(?1, ?2, ?3)";
                        if let Err(e) = db.execute(sql, params![e.id as i64, e.started, json]) {
                            eprintln!("Could not save to the log: {e}");
                        }
                    }
                    Job::Flush(done) => drop(done.send(())),
                }
            }
        });
        Ok(Self { jobs, recent: recent.into() })
    }

    pub fn recent(&self, max: usize) -> Result<Vec<Exchange>, String> {
        let mut all = std::mem::take(&mut *self.recent.lock().unwrap());
        Ok(all.split_off(all.len().saturating_sub(max)))
    }

    pub fn save(&self, e: Exchange) {
        let _ = self.jobs.send(Job::Save(Box::new(e)));
    }

    pub fn flush(&self) {
        let (tx, rx) = channel();
        let _ = self.jobs.send(Job::Flush(tx));
        let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
    }
}
