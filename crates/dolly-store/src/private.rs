//! Commits to a module's own data.

use crate::{Flush, Result, Store, StoreError, hex};
use dolly_graph::split_address;
use dolly_wire::{ErrorCode, MAX_STATE, MAX_VALUE, Message, Rejection};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// One atomic change by a module.
#[derive(Debug, Clone)]
pub struct Commit {
    pub generation: u64,
    /// Version this commit creates.
    pub version: u64,
    pub state: Value,
    /// Token of a waiting message to consume.
    pub take: Option<String>,
    /// Local output name and message to queue.
    pub send: Option<(String, Message)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Committed {
    /// Reference of the queued message.
    pub staged: Option<String>,
    /// Hub, input port and position of the consumed message.
    pub consumed: Option<(String, String, u64)>,
    /// The same commit had succeeded before; nothing changed now.
    pub repeated: bool,
}

fn reject<T>(code: ErrorCode, message: impl Into<String>) -> Result<T> {
    Err(StoreError::Rejected(Rejection::new(code, message)))
}

impl Store {
    pub fn commit(&mut self, module: &str, c: &Commit) -> Result<Committed> {
        let current = self.module(module)?;
        if c.generation != current.generation {
            return reject(ErrorCode::Fenced, "a newer process has taken over this module");
        }
        let state = dolly_json::canonical(&c.state);
        if state.len() > MAX_STATE {
            return reject(ErrorCode::TooLarge, format!("state exceeds {MAX_STATE} bytes"));
        }
        let body = match &c.send {
            None => None,
            Some((_, m)) => match m.encode() {
                Ok(text) => Some(text),
                Err(e) => return reject(ErrorCode::TooLarge, e.to_string()),
            },
        };
        // The token stands for a fixed position and does not depend on the
        // process, so the digest recognises a repetition after a restart.
        let sent = c.send.as_ref().map(|(port, _)| json!([port, body]));
        let command = json!([state, c.take, sent]).to_string();
        let command = hex(&Sha256::digest(command.as_bytes()));
        let staged = |s: &Store| c.send.as_ref().map(|_| s.reference(module, c.version));

        if c.version == current.version && c.version > 0 {
            if command != current.command {
                let text = format!("version {} was created by a different command", c.version);
                return reject(ErrorCode::Conflict, text);
            }
            return Ok(Committed { staged: staged(self), consumed: None, repeated: true });
        }
        if c.version != current.version + 1 {
            let text = format!("the next version is {}", current.version + 1);
            return reject(ErrorCode::Version, text);
        }

        let taken = c.take.as_ref().map(|t| self.find_token(module, t)).transpose()?;
        let port = c.send.as_ref().map(|(local, _)| format!("{module}.{local}"));
        if let (Some(port), Some(body)) = (&port, &body) {
            self.check_send(port, body.len() as u64)?;
        }

        // Messages that no subscription needs any more after this commit.
        let mut finished = Vec::new();
        let mut new_base = None;
        if let Some((hub, input)) = &taken {
            let others = self.graph.hubs[hub].to.iter().filter(|p| *p != input);
            let slowest = others.map(|p| self.mirror.subscriptions[p][hub].consumed).min();
            let mine = self.mirror.subscriptions[input][hub].consumed + 1;
            let base = slowest.map_or(mine, |s| s.min(mine));
            let state = &self.mirror.hubs[hub];
            if base > state.base {
                new_base = Some(base);
                let item = state.item(base);
                let key = (item.module.clone(), item.version);
                if self.mirror.references[&key] == 1 {
                    finished.push(key);
                }
            }
        }
        let several = |port: &String| self.mirror.subscriptions[port].len() > 1;
        let turn = taken
            .as_ref()
            .filter(|(hub, port)| several(port) && self.mirror.last_source.get(port) != Some(hub));

        let turn = turn.cloned();
        let flush = if self.deferred { Flush::Later } else { Flush::Now };
        self.transact(flush, |w, _| {
            if let Some((hub, input)) = &taken {
                w.one(
                    "UPDATE subscription SET consumed = consumed + 1 WHERE hub = ?1 AND port = ?2",
                    (hub, input),
                )?;
                if let Some(base) = new_base {
                    w.one(
                        "DELETE FROM delivery WHERE hub = ?1 AND sequence <= ?2",
                        (hub, base as i64),
                    )?;
                }
            }
            if let Some((hub, input)) = &turn {
                w.one(
                    "INSERT OR REPLACE INTO last_source(port, hub) VALUES (?1, ?2)",
                    (input, hub),
                )?;
            }
            for (sender, version) in &finished {
                w.one(
                    "DELETE FROM message WHERE module = ?1 AND version = ?2",
                    (&**sender, *version as i64),
                )?;
            }
            if let (Some(port), Some(body)) = (&port, &body) {
                w.one(
                    "INSERT INTO message(module, version, port, body) VALUES (?1, ?2, ?3, ?4)",
                    (module, c.version as i64, port, body),
                )?;
                w.one(
                    "INSERT INTO outbox(port, version) VALUES (?1, ?2)",
                    (port, c.version as i64),
                )?;
            }
            w.one(
                "UPDATE module SET version = ?2, state = ?3, command = ?4 WHERE name = ?1",
                (module, c.version as i64, &state, &command),
            )
        })?;
        self.unflushed |= flush == Flush::Later;

        let mirror = &mut self.mirror;
        let mut consumed = None;
        if let Some((hub, input)) = taken {
            let subscriptions = mirror.subscriptions.get_mut(&input).expect("found above");
            let subscription = subscriptions.get_mut(&hub).expect("found above");
            let state = mirror.hubs.get_mut(&hub).expect("found above");
            subscription.consumed += 1;
            consumed = Some((hub.clone(), input.clone(), subscription.consumed));
            subscription.bytes -= state.item(subscription.consumed).bytes;
            if let Some(base) = new_base {
                while state.base < base {
                    let item = state.items.pop_front().expect("items follow the base");
                    state.base += 1;
                    let key = (item.module, item.version);
                    let count = mirror.references.get_mut(&key).expect("counted when published");
                    *count -= 1;
                    if *count == 0 {
                        mirror.references.remove(&key);
                    }
                }
            }
            if let Some((hub, input)) = turn {
                mirror.last_source.insert(input, hub);
            }
            self.arrivals.remove(&(hub, input));
        }
        if let (Some(port), Some(body)) = (port, body) {
            let output = mirror.outputs.get_mut(&port).expect("checked above");
            output.queue.push_back((c.version, body.len() as u64));
            output.bytes += body.len() as u64;
        }
        let current = mirror.modules.get_mut(module).expect("found above");
        current.version = c.version;
        current.state = Arc::from(state);
        current.command = command;
        Ok(Committed { staged: staged(self), consumed, repeated: false })
    }

    /// Finds the subscription whose first waiting message has this token.
    fn find_token(&self, module: &str, token: &str) -> Result<(String, String)> {
        for input in &self.graph.ports[module].inputs {
            let port = format!("{module}.{input}");
            for (hub, s) in self.mirror.subscriptions.get(&port).into_iter().flatten() {
                if s.items() > 0 && self.token(hub, &port, s.consumed + 1) == token {
                    return Ok((hub.clone(), port));
                }
            }
        }
        reject(ErrorCode::NotHead, "the token does not name a first waiting message")
    }

    fn check_send(&self, port: &str, bytes: u64) -> Result<()> {
        let (module, local) = split_address(port);
        if !self.graph.ports[module].outputs.iter().any(|p| p == local) {
            return reject(ErrorCode::Denied, format!("{local:?} is not an output of this module"));
        }
        let Some(output) = self.mirror.outputs.get(port) else {
            return reject(ErrorCode::NoRoute, format!("output {local:?} is not connected"));
        };
        let items = output.queue.len() as u64;
        let fits = items == 0
            || (items < self.limits.queue_items && output.bytes + bytes <= self.limits.queue_bytes);
        if !fits {
            return reject(ErrorCode::WouldBlock, format!("the queue of {local:?} is full"));
        }
        if self.is_full()? {
            return reject(ErrorCode::WouldBlock, "the storage limit of the instance is reached");
        }
        Ok(())
    }

    /// Whether a message of the largest permitted size fits.
    pub(crate) fn accepts_any(&self, port: &str) -> bool {
        self.mirror.outputs.get(port).is_some_and(|o| {
            let items = o.queue.len() as u64;
            items == 0
                || (items < self.limits.queue_items
                    && o.bytes + MAX_VALUE as u64 <= self.limits.queue_bytes)
        })
    }
}
