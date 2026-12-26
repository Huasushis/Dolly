//! Requests of an operator to one module, such as "clear the cache".
//!
//! They wait next to the module's private queues and are consumed by the same
//! kind of commit as a message, so the module carries out each one exactly
//! once, together with the change of its state.

use crate::{Flush, Mirror, Result, Store, StoreError, Writer, hex};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

/// Requests that one module may have waiting.
const MAX_WAITING: usize = 16;
/// Bytes of the values of one request. They are part of an answer to a module
/// that also contains its state.
const MAX_VALUES: usize = 65_536;
/// Finished requests that are kept to answer questions about them.
const KEPT: i64 = 1000;

/// The first waiting request of a module.
#[derive(Debug, Clone, PartialEq)]
pub struct Requested {
    pub number: u64,
    pub name: String,
    pub values: Value,
    /// Seconds since 1970 after which a module that has not seen it does not
    /// get it any more.
    pub(crate) expires: Option<u64>,
}

/// A request with the token that a commit consumes it with.
#[derive(Debug, PartialEq)]
pub struct PendingAction {
    pub token: String,
    pub requested: Requested,
}

impl PendingAction {
    pub fn can_expire(&self) -> bool {
        self.requested.expires.is_some()
    }
}

/// What became of a request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ActionRecord {
    pub number: u64,
    pub module: String,
    pub name: String,
    pub values: Value,
    /// `waiting`, `done`, `expired`, or `cancelled` with its module.
    pub state: String,
    /// Seconds since 1970.
    pub requested: u64,
    pub finished: Option<u64>,
    /// The version of the module that carried it out.
    pub version: Option<u64>,
}

fn since_epoch() -> Duration {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default()
}

/// Seconds since 1970, for people. Nothing depends on this clock being right,
/// except when a request expires.
pub(crate) fn wall_clock() -> u64 {
    since_epoch().as_secs()
}

/// The database stores whole seconds. Round a positive deadline up so a
/// request made just before the next second gets its entire waiting time.
pub(crate) fn expiry(within: u64) -> Result<u64> {
    let now = since_epoch();
    let start = now.as_secs() + u64::from(within > 0 && now.subsec_nanos() != 0);
    if within > i64::MAX as u64 - start {
        return Err(StoreError::Refused(
            "the expiry time of the action is too far in the future".into(),
        ));
    }
    Ok(start + within)
}

impl Store {
    /// Stores a request within the transaction of an operation.
    pub(crate) fn check_request(&self, module: &str, values: &Value) -> Result<()> {
        self.module(module)?;
        if dolly_json::canonical(values).len() > MAX_VALUES {
            let text = format!("the values of an action are limited to {MAX_VALUES} bytes");
            return Err(StoreError::Refused(text));
        }
        let waiting = self.mirror.actions.get(module).map_or(0, |q| q.len());
        if waiting >= MAX_WAITING {
            let text = format!("{waiting} actions are waiting for module {module} already");
            return Err(StoreError::Refused(text));
        }
        Ok(())
    }

    pub(crate) fn next_action(&self) -> Result<u64> {
        let sql = "SELECT coalesce(max(number), 0) + 1 FROM action";
        Ok(self.db.query_row(sql, [], |r| r.get::<_, i64>(0))? as u64)
    }

    pub(crate) fn write_request(w: &Writer, module: &str, r: &Requested) -> Result<()> {
        w.one(
            "INSERT INTO action(number, module, name, value, state, requested, expires)
             VALUES (?1, ?2, ?3, ?4, 'waiting', ?5, ?6)",
            (
                r.number as i64,
                module,
                &r.name,
                dolly_json::canonical(&r.values),
                wall_clock() as i64,
                r.expires.map(|t| t as i64),
            ),
        )?;
        let sql = "DELETE FROM action WHERE state <> 'waiting' AND number <= ?1";
        w.run(sql, [r.number as i64 - KEPT]).map(drop)
    }

    fn action_token(&self, module: &str, number: u64) -> String {
        let identity = &self.mirror.modules[module].identity;
        hex(&self.keyed(&[b"action", identity.as_bytes(), &number.to_be_bytes()]))
    }

    /// The module, name and values of each action a new release must still accept.
    pub fn waiting_actions(&self) -> impl Iterator<Item = (&str, &str, &Value)> {
        self.mirror.actions.iter().flat_map(|(module, requests)| {
            requests.iter().map(move |r| (module.as_str(), r.name.as_str(), &r.values))
        })
    }

    /// The request that a module should carry out next.
    pub fn action(&self, module: &str) -> Option<Arc<PendingAction>> {
        let requested = self.mirror.actions.get(module)?.front()?.clone();
        let token = self.action_token(module, requested.number);
        Some(Arc::new(PendingAction { token, requested }))
    }

    pub(crate) fn is_action_token(&self, module: &str, token: &str) -> Option<u64> {
        let first = self.mirror.actions.get(module)?.front()?;
        (self.action_token(module, first.number) == token).then_some(first.number)
    }

    /// Before giving a process an action, make sure it cannot expire even if
    /// the worker restarts. A stale token must not affect the next request.
    pub fn acknowledge_action(&mut self, module: &str, token: &str) -> Result<bool> {
        let Some(number) = self.is_action_token(module, token) else { return Ok(false) };
        if self.mirror.actions[module][0].expires.is_some() {
            self.transact(Flush::Now, |w, _| {
                w.one(
                    "UPDATE action SET expires = NULL WHERE number = ?1 AND state = 'waiting'",
                    [number as i64],
                )
            })?;
            self.mirror.actions.get_mut(module).expect("checked above")[0].expires = None;
        }
        Ok(true)
    }

    /// Time until the next request expires; zero if one is late already.
    pub fn next_expiry(&self) -> Option<Duration> {
        let next = self.mirror.actions.values().flatten().filter_map(|r| r.expires).min()?;
        Some(Duration::from_secs(next).saturating_sub(since_epoch()))
    }

    /// Gives up requests whose time has passed. Returns the modules concerned.
    /// The first request of the modules in `given` is known to their process
    /// and stays, however long it takes from now on.
    pub fn expire_actions(&mut self, given: &BTreeSet<String>) -> Result<Vec<String>> {
        let now = wall_clock();
        let late = |r: &Requested| r.expires.is_some_and(|t| t <= now);
        let is_late =
            |(_, queue): &(&String, &std::collections::VecDeque<Requested>)| queue.iter().any(late);
        let modules: Vec<String> =
            self.mirror.actions.iter().filter(is_late).map(|(m, _)| m.clone()).collect();
        if modules.is_empty() {
            return Ok(modules);
        }
        let kept = |module: &String, mirror: &Mirror| {
            let first = mirror.actions.get(module).and_then(|q| q.front());
            first.filter(|_| given.contains(module)).map(|r| r.number)
        };
        self.transact(Flush::Now, |w, mirror| {
            for number in modules.iter().filter_map(|m| kept(m, mirror)) {
                w.one("UPDATE action SET expires = NULL WHERE number = ?1", [number as i64])?;
            }
            w.run(
                "UPDATE action SET state = 'expired', finished = ?1
                 WHERE state = 'waiting' AND expires <= ?1",
                [now as i64],
            )
        })?;
        for module in &modules {
            let kept = kept(module, &self.mirror);
            let queue = self.mirror.actions.get_mut(module).expect("listed above");
            queue.iter_mut().filter(|r| Some(r.number) == kept).for_each(|r| r.expires = None);
            queue.retain(|r| !late(r));
            self.mirror.forget_empty_actions(module);
        }
        Ok(modules)
    }

    /// The latest requests, newest first, or a single one.
    pub fn action_records(&self, number: Option<u64>, limit: u64) -> Result<Vec<ActionRecord>> {
        let mut query = self.db.prepare_cached(
            "SELECT number, module, name, value, state, requested, finished, version FROM action
             WHERE ?1 IS NULL OR number = ?1 ORDER BY number DESC LIMIT ?2",
        )?;
        let mut rows = query.query((number.map(|n| n as i64), limit as i64))?;
        let mut found = Vec::new();
        while let Some(row) = rows.next()? {
            let values: String = row.get(3)?;
            let number = |i: usize| -> rusqlite::Result<Option<u64>> {
                Ok(row.get::<_, Option<i64>>(i)?.map(|n| n as u64))
            };
            found.push(ActionRecord {
                number: number(0)?.unwrap_or_default(),
                module: row.get(1)?,
                name: row.get(2)?,
                values: serde_json::from_str(&values).unwrap_or_default(),
                state: row.get(4)?,
                requested: number(5)?.unwrap_or_default(),
                finished: number(6)?,
                version: number(7)?,
            });
        }
        Ok(found)
    }
}

impl Mirror {
    /// So that the memory looks the same as after reading the file.
    pub(crate) fn forget_empty_actions(&mut self, module: &str) {
        if self.actions.get(module).is_some_and(|q| q.is_empty()) {
            self.actions.remove(module);
        }
    }
}
