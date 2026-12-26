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
    /// Earlier managers omitted the sequence condition even when given.
    pub records_seq: bool,
    /// Only when this instance's receipt proves the entire operation.
    pub worker_iid: Option<String>,
    /// Name of the operator.
    pub by: String,
    /// `accepted`, `applied`, `rejected` or `unknown`.
    pub state: String,
    pub result: Value,
}

#[derive(Debug, Clone)]
pub struct StoredPlan {
    pub iid: String,
    /// A deployment can change without changing the worker's configuration.
    pub seq: u64,
    pub base: u64,
    pub template: Value,
    /// The package, release and digest reviewed for each module.
    pub packages: Value,
    /// Contents of the new deployment file, if it changes too. Null: none.
    pub deployment: Option<Value>,
}

#[derive(Debug, Serialize)]
pub struct Event {
    pub id: i64,
    /// Seconds since 1970.
    pub at: i64,
    pub instance: String,
    /// Name of the operator who asked for it. Empty if nobody did.
    pub by: String,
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
        let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version == 0 {
            db.execute_batch(
                "BEGIN;
                 ALTER TABLE operation ADD COLUMN by TEXT NOT NULL DEFAULT '';
                 ALTER TABLE event ADD COLUMN by TEXT NOT NULL DEFAULT '';
                 ALTER TABLE plan ADD COLUMN deployment TEXT;
                 CREATE TABLE layout(iid TEXT PRIMARY KEY, places TEXT NOT NULL) STRICT;
                 PRAGMA user_version = 1;
                 COMMIT;",
            )?;
        }
        if version < 2 {
            // Plans made by an older manager have no proof of which deployment
            // was reviewed. An instance starts at 1, so 0 always needs a new plan.
            db.execute_batch(
                "BEGIN;
                 ALTER TABLE plan ADD COLUMN seq INTEGER NOT NULL DEFAULT 0;
                 PRAGMA user_version = 2;
                 COMMIT;",
            )?;
        }
        if version < 3 {
            db.execute_batch(
                "BEGIN;
                 ALTER TABLE plan ADD COLUMN packages TEXT;
                 ALTER TABLE operation ADD COLUMN records_seq INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE operation ADD COLUMN worker_iid TEXT;
                 PRAGMA user_version = 3;
                 COMMIT;",
            )?;
        }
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
        Ok(())
    }

    pub fn remove(&self, record: &Record) -> Result<()> {
        let transaction = self.db.unchecked_transaction()?;
        // Registering the same directory again starts its sequence at 1.
        self.db.execute("DELETE FROM plan WHERE iid = ?", [&record.iid])?;
        self.db.execute("DELETE FROM layout WHERE iid = ?", [&record.iid])?;
        self.db.execute("DELETE FROM instance WHERE iid = ?", [&record.iid])?;
        transaction.commit()
    }

    fn set_deployment(&self, iid: &str, deployment: &Value) -> Result<()> {
        let sql = "UPDATE instance SET deployment = ?, seq = seq + 1 WHERE iid = ?";
        self.db.execute(sql, params![deployment.to_string(), iid]).map(drop)
    }

    /// No worker can recover an intent on behalf of the manager. The receipt,
    /// event and change of intent must therefore share a transaction.
    pub fn intend(&self, record: &Record, by: &str, id: &str, request: &Value) -> Result<()> {
        let transaction = self.db.unchecked_transaction()?;
        self.record_request(by, id, &record.name, request, None)?;
        let result = if request["cmd"] == "deploy" {
            self.set_deployment(&record.iid, &request["args"]["deploy"])?;
            serde_json::json!({"effective": "at the next start"})
        } else {
            let seq = self.change_intent(&record.iid, request)?;
            serde_json::json!({"seq": seq})
        };
        self.conclude(id, "applied", &result)?;
        transaction.commit()
    }

    fn change_intent(&self, iid: &str, request: &Value) -> Result<u64> {
        let up = request["cmd"] != "stop";
        let replace = request["cmd"] == "restart";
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

    /// Notes something that nobody asked for.
    pub fn event(&self, instance: &str, kind: &str, detail: &Value) -> Result<()> {
        self.event_by("", instance, kind, detail)
    }

    pub fn event_by(&self, by: &str, instance: &str, kind: &str, detail: &Value) -> Result<()> {
        self.db.execute(
            "INSERT INTO event(at, instance, by, kind, detail) VALUES(?, ?, ?, ?, ?)",
            params![now(), instance, by, kind, detail.to_string()],
        )?;
        let last = self.db.last_insert_rowid();
        self.db.execute("DELETE FROM event WHERE id <= ?", [last - self.keep.events]).map(drop)
    }

    /// The first events after a number, or the latest ones without it. Oldest
    /// first. `instance` is a name; empty for all.
    pub fn events(&self, instance: &str, after: Option<u64>, limit: u64) -> Result<Vec<Event>> {
        let order = if after.is_some() { "ASC" } else { "DESC" };
        let sql = format!(
            "SELECT id, at, instance, by, kind, detail FROM (
                 SELECT * FROM event WHERE id > ?1 AND (?2 = '' OR instance = ?2)
                 ORDER BY id {order} LIMIT ?3) ORDER BY id"
        );
        let mut statement = self.db.prepare_cached(&sql)?;
        let read = |row: &Row| {
            Ok(Event {
                id: row.get(0)?,
                at: row.get(1)?,
                instance: row.get(2)?,
                by: row.get(3)?,
                kind: row.get(4)?,
                detail: json(&row.get::<_, String>(5)?),
            })
        };
        let after = after.unwrap_or(0).min(i64::MAX as u64);
        statement.query_map(params![after, instance, limit], read)?.collect()
    }

    pub fn operation(&self, id: &str) -> Result<Option<StoredOperation>> {
        let sql = "SELECT request, state, result, by, records_seq, worker_iid FROM operation WHERE id = ?";
        let read = |row: &Row| {
            Ok(StoredOperation {
                request: json(&row.get::<_, String>(0)?),
                state: row.get(1)?,
                result: json(&row.get::<_, String>(2)?),
                by: row.get(3)?,
                records_seq: row.get(4)?,
                worker_iid: row.get(5)?,
            })
        };
        self.db.query_row(sql, [id], read).optional()
    }

    /// Stores a request before anything is done about it, together with the
    /// event that tells who made it.
    pub fn accept(
        &self,
        by: &str,
        id: &str,
        instance: &str,
        request: &Value,
        worker_iid: Option<&str>,
    ) -> Result<()> {
        let transaction = self.db.unchecked_transaction()?;
        self.record_request(by, id, instance, request, worker_iid)?;
        transaction.commit()
    }

    fn record_request(
        &self,
        by: &str,
        id: &str,
        instance: &str,
        request: &Value,
        worker_iid: Option<&str>,
    ) -> Result<()> {
        let sql =
            "INSERT INTO operation(id, request, state, result, at, by, records_seq, worker_iid)
                   VALUES(?, ?, 'accepted', 'null', ?, ?, 1, ?)";
        self.db.execute(sql, params![id, request.to_string(), now(), by, worker_iid])?;
        let command = request["cmd"].as_str().unwrap_or_default();
        self.event_by(by, instance, command, &serde_json::json!({"op": id}))
    }

    pub fn conclude(&self, id: &str, state: &str, result: &Value) -> Result<()> {
        let sql = "UPDATE operation SET state = ?, result = ? WHERE id = ?";
        self.db.execute(sql, params![state, result.to_string(), id]).map(drop)
    }

    pub fn conclude_deployment(
        &self,
        id: &str,
        result: &Value,
        iid: &str,
        deployment: &Value,
    ) -> Result<()> {
        let transaction = self.db.unchecked_transaction()?;
        self.set_deployment(iid, deployment)?;
        self.conclude(id, "applied", result)?;
        transaction.commit()
    }

    /// When a plan made now can no longer be carried out, in seconds since 1970.
    pub fn plan_expiry(&self) -> i64 {
        now() + self.keep.plan_minutes * 60
    }

    pub fn add_plan(&self, id: &str, plan: &StoredPlan) -> Result<()> {
        self.db.execute(
            "INSERT INTO plan(id, iid, base, template, at, deployment, seq, packages)
             VALUES(?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                id,
                plan.iid,
                plan.base,
                plan.template.to_string(),
                now(),
                plan.deployment.as_ref().map(Value::to_string),
                plan.seq,
                plan.packages.to_string()
            ],
        )?;
        let oldest = now() - self.keep.plan_minutes * 60;
        self.db.execute("DELETE FROM plan WHERE at < ?", [oldest]).map(drop)
    }

    pub fn plan(&self, id: &str) -> Result<Option<StoredPlan>> {
        let sql = "SELECT iid, base, template, deployment, seq, packages
                   FROM plan WHERE id = ? AND at >= ?";
        let read = |row: &Row| {
            Ok(StoredPlan {
                iid: row.get(0)?,
                base: row.get(1)?,
                template: json(&row.get::<_, String>(2)?),
                deployment: row.get::<_, Option<String>>(3)?.map(|text| json(&text)),
                seq: row.get(4)?,
                packages: row.get::<_, Option<String>>(5)?.map_or(Value::Null, |text| json(&text)),
            })
        };
        self.db.query_row(sql, params![id, now() - self.keep.plan_minutes * 60], read).optional()
    }

    pub fn layout(&self, iid: &str) -> Result<Value> {
        let sql = "SELECT places FROM layout WHERE iid = ?";
        let text: Option<String> = self.db.query_row(sql, [iid], |row| row.get(0)).optional()?;
        Ok(text.map_or_else(|| Value::Object(Default::default()), |text| json(&text)))
    }

    pub fn set_layout(&self, iid: &str, places: &Value) -> Result<()> {
        let sql = "INSERT INTO layout VALUES(?1, ?2) ON CONFLICT(iid) DO UPDATE SET places = ?2";
        self.db.execute(sql, params![iid, places.to_string()]).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_registry_of_the_first_version_is_taken_over() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("registry.db");
        let old = Connection::open(&file).unwrap();
        old.execute_batch(
            "CREATE TABLE operation(id TEXT PRIMARY KEY, request TEXT NOT NULL,
                 state TEXT NOT NULL, result TEXT NOT NULL, at INTEGER NOT NULL) STRICT;
             CREATE TABLE event(id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL,
                 instance TEXT NOT NULL, kind TEXT NOT NULL, detail TEXT NOT NULL) STRICT;
             INSERT INTO event(at, instance, kind, detail) VALUES(1, 'a', 'start', '\"o1\"');",
        )
        .unwrap();
        old.execute("INSERT INTO operation VALUES('o1', '{}', 'applied', '1', ?)", [now()])
            .unwrap();
        drop(old);
        for _ in 0..2 {
            let r = Registry::open(&file, &Settings::default()).unwrap();
            assert_eq!(r.operation("o1").unwrap().unwrap().state, "applied");
            assert_eq!(r.events("a", None, 9).unwrap()[0].kind, "start");
        }
        let r = Registry::open(&file, &Settings::default()).unwrap();
        r.accept("web 1", "o2", "a", &serde_json::json!({"cmd": "stop"}), None).unwrap();
        r.event("b", "failed", &Value::Null).unwrap();
        let events = r.events("a", None, 1).unwrap();
        assert_eq!((events[0].kind.as_str(), events[0].by.as_str()), ("stop", "web 1"));
        let kinds = |events: Vec<Event>| events.into_iter().map(|e| e.kind).collect::<Vec<_>>();
        assert_eq!(kinds(r.events("", Some(1), 9).unwrap()), ["stop", "failed"]);
        assert_eq!(kinds(r.events("", None, 2).unwrap()), ["stop", "failed"]);
        assert_eq!(kinds(r.events("", Some(0), 1).unwrap()), ["start"]);
    }
}
