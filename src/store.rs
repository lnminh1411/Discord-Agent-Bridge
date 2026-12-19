//! SQLite state: conversation ids and settings (kv), scheduled message
//! deletions (survive a restart), and attention embeds still waiting for a click.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::sync::Mutex;

pub struct Store {
    db: Mutex<Connection>,
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let db = Connection::open(path)?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS deletions (channel INTEGER NOT NULL, message INTEGER NOT NULL, due INTEGER NOT NULL, PRIMARY KEY(channel, message));
             CREATE TABLE IF NOT EXISTS pending_ui (channel INTEGER NOT NULL, message INTEGER NOT NULL, PRIMARY KEY(channel, message));",
        )?;
        Ok(Store { db: Mutex::new(db) })
    }

    pub fn get(&self, k: &str) -> Option<String> {
        let db = self.db.lock().unwrap();
        db.query_row("SELECT v FROM kv WHERE k=?1", params![k], |r| r.get(0)).optional().ok().flatten()
    }

    pub fn set(&self, k: &str, v: &str) {
        let db = self.db.lock().unwrap();
        if let Err(e) = db.execute("INSERT INTO kv(k,v) VALUES(?1,?2) ON CONFLICT(k) DO UPDATE SET v=excluded.v", params![k, v]) {
            tracing::warn!("kv set {k}: {e}");
        }
    }


    /// Schedule (or move) a message's deletion.
    pub fn schedule_delete(&self, channel: u64, message: u64, due: i64) {
        let db = self.db.lock().unwrap();
        if let Err(e) = db.execute(
            "INSERT INTO deletions(channel,message,due) VALUES(?1,?2,?3) ON CONFLICT(channel,message) DO UPDATE SET due=excluded.due",
            params![channel as i64, message as i64, due],
        ) {
            tracing::warn!("schedule_delete: {e}");
        }
    }

    pub fn is_scheduled(&self, channel: u64, message: u64) -> bool {
        let db = self.db.lock().unwrap();
        db.query_row("SELECT 1 FROM deletions WHERE channel=?1 AND message=?2", params![channel as i64, message as i64], |_| Ok(()))
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    pub fn due_deletions(&self, now: i64) -> Vec<(u64, u64)> {
        let db = self.db.lock().unwrap();
        let mut st = match db.prepare("SELECT channel, message FROM deletions WHERE due<=?1 ORDER BY due LIMIT 50") {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        st.query_map(params![now], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)))
            .map(|it| it.flatten().collect())
            .unwrap_or_default()
    }

    pub fn unschedule(&self, channel: u64, message: u64) {
        let db = self.db.lock().unwrap();
        let _ = db.execute("DELETE FROM deletions WHERE channel=?1 AND message=?2", params![channel as i64, message as i64]);
    }

    pub fn add_pending(&self, channel: u64, message: u64) {
        let db = self.db.lock().unwrap();
        let _ = db.execute("INSERT OR IGNORE INTO pending_ui(channel,message) VALUES(?1,?2)", params![channel as i64, message as i64]);
    }

    pub fn remove_pending(&self, channel: u64, message: u64) {
        let db = self.db.lock().unwrap();
        let _ = db.execute("DELETE FROM pending_ui WHERE channel=?1 AND message=?2", params![channel as i64, message as i64]);
    }

    pub fn take_pending(&self, channel: u64) -> Vec<u64> {
        let db = self.db.lock().unwrap();
        let out: Vec<u64> = match db.prepare("SELECT message FROM pending_ui WHERE channel=?1") {
            Ok(mut st) => st
                .query_map(params![channel as i64], |r| Ok(r.get::<_, i64>(0)? as u64))
                .map(|it| it.flatten().collect())
                .unwrap_or_default(),
            Err(_) => vec![],
        };
        let _ = db.execute("DELETE FROM pending_ui WHERE channel=?1", params![channel as i64]);
        out
    }
}
