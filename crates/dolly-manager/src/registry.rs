//! What the manager remembers: known instances, what they should be doing,
//! and the results of operations. It never contains data of an instance.

use crate::settings::{Keep, Restarts, Settings};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub type Result<T> = rusqlite::Result<T>;

const FIRST_DELAY_MS: u64 = 250;

#[derive(Debug, Clone, Serialize)]
pub struct Record {
    pub iid: String,
    pub name: String,
    pub root: PathBuf,
    /// Contents of the deployment file, or null.
    pub deployment: Value,
    /// Whether the instance should be running.
    pub up: bool,
    /// Moves with every accepted change of intent.
    pub seq: u64,
    /// The run this manager started and has not seen end.
    pub epoch: Option<String>,
    /// The run that should be replaced by a new one.
    pub ending: Option<String>,
    /// Why no further run is started until someone looks at it.
    pub blocked: Option<String>,
    /// Unexpected ends in this boot, in milliseconds since the boot.
    #[serde(skip)]
    pub failures: Vec<u64>,
}

#[derive(Debug, Clone)]
pub struct StoredOperation {
    pub request: Value,
    /// `accepted`, `applied`, `rejected` or `unknown`.
    pub state: String,
    pub result: Value,
}

#[derive(Debug, Clone)]
pub struct StoredPlan {
    pub iid: String,
    pub base: u64,
    pub template: Value,
}

#[derive(Debug, Serialize)]
pub struct Event {
    pub id: i64,
    /// Seconds since 1970.
    pub at: i64,
    pub instance: String,
    pub kind: String,
    pub detail: Value,
}

pub struct Registry {
    db: Connection,
    /// Identifies this start of the machine. Times since boot from an earlier
    /// one mean nothing.
    boot: String,
    restarts: Restarts,
    keep: Keep,
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64
}

/// Milliseconds since the machine started, including time asleep.
pub fn uptime_ms() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    t.tv_sec as u64 * 1000 + t.tv_nsec as u64 / 1_000_000
}

fn json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_default()
}

const COLUMNS: &str =
    "iid, name, root, deployment, up, seq, epoch, ending, blocked, boot, failures";

impl Registry {
    pub fn open(path: &Path, settings: &Settings) -> Result<Registry> {
        let db = Connection::open(path)?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "FULL")?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS instance(
                 iid TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, root TEXT NOT NULL UNIQUE,
                 deployment TEXT NOT NULL, up INTEGER NOT NULL, seq INTEGER NOT NULL,
                 epoch TEXT, ending TEXT, blocked TEXT,
                 boot TEXT NOT NULL, failures TEXT NOT NULL) STRICT;
             CREATE TABLE IF NOT EXISTS operation(
                 id TEXT PRIMARY KEY, request TEXT NOT NULL, state TEXT NOT NULL,
                 result TEXT NOT NULL, at INTEGER NOT NULL) STRICT;
             CREATE TABLE IF NOT EXISTS event(
                 id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL,
                 instance TEXT NOT NULL, kind TEXT NOT NULL, detail TEXT NOT NULL) STRICT;
             CREATE TABLE IF NOT EXISTS plan(
                 id TEXT PRIMARY KEY, iid TEXT NOT NULL, base INTEGER NOT NULL,
                 template TEXT NOT NULL, at INTEGER NOT NULL) STRICT;",
        )?;
        let keep = settings.keep.clone();
        db.execute("DELETE FROM operation WHERE at < ?", [now() - keep.operation_days * 86_400])?;
        db.execute("DELETE FROM plan WHERE at < ?", [now() - keep.plan_minutes * 60])?;
        // An operation that was being carried out when the manager ended.
        db.execute("UPDATE operation SET state = 'unknown' WHERE state = 'accepted'", [])?;
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
        let restarts = settings.restarts.clone();
        Ok(Registry { db, boot: boot.trim().to_string(), restarts, keep })
    }

    fn record(&self, row: &Row) -> Result<Record> {
        let same_boot = row.get::<_, String>(9)? == self.boot;
        let failures = if same_boot {
            serde_json::from_str(&row.get::<_, String>(10)?).unwrap_or_default()
        } else {
            Vec::new()
        };
        Ok(Record {
            iid: row.get(0)?,
            name: row.get(1)?,
            root: PathBuf::from(row.get::<_, String>(2)?),
            deployment: json(&row.get::<_, String>(3)?),
            up: row.get(4)?,
            seq: row.get(5)?,
            epoch: row.get(6)?,
            ending: row.get(7)?,
            blocked: row.get(8)?,
            failures,
        })
    }

    pub fn list(&self) -> Result<Vec<Record>> {
        let sql = format!("SELECT {COLUMNS} FROM instance ORDER BY name");
        let mut statement = self.db.prepare_cached(&sql)?;
        statement.query_map([], |row| self.record(row))?.collect()
    }

    /// By name or identity.
    pub fn find(&self, instance: &str) -> Result<Option<Record>> {
        let sql = format!("SELECT {COLUMNS} FROM instance WHERE iid = ?1 OR name = ?1");
        self.db.query_row(&sql, [instance], |row| self.record(row)).optional()
    }

    pub fn add(&self, iid: &str, name: &str, root: &Path, deployment: &Value) -> Result<()> {
        self.db.execute(
            "INSERT INTO instance VALUES(?, ?, ?, ?, 0, 1, NULL, NULL, NULL, ?, '[]')",
            params![iid, name, root.to_string_lossy(), deployment.to_string(), self.boot],
        )?;
        self.event(name, "registered", &Value::Null)
    }

    pub fn remove(&self, record: &Record) -> Result<()> {
        self.db.execute("DELETE FROM instance WHERE iid = ?", [&record.iid])?;
        self.event(&record.name, "forgotten", &Value::Null)
    }

    pub fn set_deployment(&self, iid: &str, deployment: &Value) -> Result<()> {
        let sql = "UPDATE instance SET deployment = ?, seq = seq + 1 WHERE iid = ?";
        self.db.execute(sql, params![deployment.to_string(), iid]).map(drop)
    }

    /// Changes what an instance should be doing. Asking for a run is also the
    /// review that ends a block. `replace` ends the current run first.
    pub fn intend(&self, iid: &str, up: bool, replace: bool) -> Result<u64> {
        self.db.query_row(
            "UPDATE instance SET up = ?1, seq = seq + 1, blocked = NULL, boot = ?4,
                 failures = '[]', ending = CASE WHEN ?2 THEN epoch ELSE ending END
             WHERE iid = ?3 RETURNING seq",
            params![up, replace, iid, self.boot],
            |row| row.get(0),
        )
    }

    /// Stores the identity of a run before its process exists.
    pub fn reserve(&self, record: &Record, epoch: &str) -> Result<()> {
        let sql = "UPDATE instance SET epoch = ?, ending = NULL WHERE iid = ?";
        self.db.execute(sql, [epoch, &record.iid])?;
        self.event(&record.name, "starting", &epoch.into())
    }

    /// Notes that the last run is over. An unexpected end counts as a failure.
    pub fn ended(&self, record: &Record) -> Result<()> {
        let expected = !record.up || record.ending == record.epoch;
        let mut failures = record.failures.clone();
        let mut blocked = record.blocked.clone();
        if !expected {
            let now = uptime_ms();
            failures.retain(|t| now.saturating_sub(*t) < self.restarts.within_seconds * 1000);
            failures.push(now);
            if failures.len() >= self.restarts.failures {
                blocked = Some(format!("ended unexpectedly {} times", failures.len()));
            }
        }
        self.db.execute(
            "UPDATE instance SET epoch = NULL, ending = NULL, blocked = ?, boot = ?, failures = ?
             WHERE iid = ?",
            params![
                blocked,
                self.boot,
                serde_json::to_string(&failures).expect("numbers serialize"),
                record.iid
            ],
        )?;
        let kind = match (expected, &blocked) {
            (true, _) => "stopped",
            (false, None) => "failed",
            (false, Some(_)) => "blocked",
        };
        self.event(&record.name, kind, &serde_json::json!(record.epoch))
    }

    /// When the next run may start, in milliseconds since boot.
    pub fn next_start(record: &Record) -> u64 {
        match record.failures.last() {
            None => 0,
            Some(last) => {
                let delay = FIRST_DELAY_MS << (record.failures.len() - 1).min(5);
                // Up to a quarter more, different for each instance: what made
                // many of them fail together should not make them start together.
                let spread = record.iid.bytes().map(u64::from).sum::<u64>() % 64;
                last + delay + delay * spread / 256
            }
        }
    }

    pub fn event(&self, instance: &str, kind: &str, detail: &Value) -> Result<()> {
        self.db.execute(
            "INSERT INTO event(at, instance, kind, detail) VALUES(?, ?, ?, ?)",
            params![now(), instance, kind, detail.to_string()],
        )?;
        let last = self.db.last_insert_rowid();
        self.db.execute("DELETE FROM event WHERE id <= ?", [last - self.keep.events]).map(drop)
    }

    pub fn events(&self, after: i64, limit: i64) -> Result<Vec<Event>> {
        let sql =
            "SELECT id, at, instance, kind, detail FROM event WHERE id > ? ORDER BY id LIMIT ?";
        let mut statement = self.db.prepare_cached(sql)?;
        let read = |row: &Row| {
            Ok(Event {
                id: row.get(0)?,
                at: row.get(1)?,
                instance: row.get(2)?,
                kind: row.get(3)?,
                detail: json(&row.get::<_, String>(4)?),
            })
        };
        statement.query_map([after, limit], read)?.collect()
    }

    pub fn operation(&self, id: &str) -> Result<Option<StoredOperation>> {
        let sql = "SELECT request, state, result FROM operation WHERE id = ?";
        let read = |row: &Row| {
            Ok(StoredOperation {
                request: json(&row.get::<_, String>(0)?),
                state: row.get(1)?,
                result: json(&row.get::<_, String>(2)?),
            })
        };
        self.db.query_row(sql, [id], read).optional()
    }

    pub fn accept(&self, id: &str, request: &Value) -> Result<()> {
        let sql = "INSERT INTO operation VALUES(?, ?, 'accepted', 'null', ?)";
        self.db.execute(sql, params![id, request.to_string(), now()]).map(drop)
    }

    pub fn conclude(&self, id: &str, state: &str, result: &Value) -> Result<()> {
        let sql = "UPDATE operation SET state = ?, result = ? WHERE id = ?";
        self.db.execute(sql, params![state, result.to_string(), id]).map(drop)
    }

    pub fn add_plan(&self, id: &str, plan: &StoredPlan) -> Result<()> {
        self.db.execute(
            "INSERT INTO plan VALUES(?, ?, ?, ?, ?)",
            params![id, plan.iid, plan.base, plan.template.to_string(), now()],
        )?;
        let oldest = now() - self.keep.plan_minutes * 60;
        self.db.execute("DELETE FROM plan WHERE at < ?", [oldest]).map(drop)
    }

    pub fn plan(&self, id: &str) -> Result<Option<StoredPlan>> {
        let sql = "SELECT iid, base, template FROM plan WHERE id = ? AND at >= ?";
        let read = |row: &Row| {
            Ok(StoredPlan {
                iid: row.get(0)?,
                base: row.get(1)?,
                template: json(&row.get::<_, String>(2)?),
            })
        };
        self.db.query_row(sql, params![id, now() - self.keep.plan_minutes * 60], read).optional()
    }
}
