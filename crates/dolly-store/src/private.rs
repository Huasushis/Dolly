//! Commits to a module's own data.

use crate::action::wall_clock;
use crate::attachment::Needs;
use crate::{Flush, Output, Result, Store, StoreError, hex};
use dolly_graph::split_address;
use dolly_wire::{ErrorCode, MAX_STATE, MAX_VALUE, Message, Rejection};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// One atomic change by a module.
#[derive(Debug, Clone, Default)]
pub struct Commit {
    pub generation: u64,
    /// Version this commit creates.
    pub version: u64,
    pub state: Value,
    /// Changes to current values, committed with private state and message queues.
    pub current: BTreeMap<String, Value>,
    /// Token of a waiting message or action to consume.
    pub take: Option<String>,
    /// Local output name and message to queue.
    pub send: Option<(String, Message)>,
    /// All attachments the module wants to be able to read later. Unchanged if
    /// absent.
    pub hold: Option<Vec<String>>,
    /// Inputs at which this process accepts attachments.
    pub accepts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Committed {
    /// Reference of the queued message.
    pub staged: Option<String>,
    /// Hub, input port and position of the consumed message.
    pub consumed: Option<(String, String, u64)>,
    /// Number of the action that was carried out.
    pub action: Option<u64>,
    /// The same commit had succeeded before; nothing changed now.
    pub repeated: bool,
}

fn reject<T>(code: ErrorCode, message: impl Into<String>) -> Result<T> {
    Err(StoreError::Rejected(Rejection::new(code, message)))
}

/// An outside sender cannot consume an input of the loop whose space it needs.
#[derive(PartialEq, Eq)]
pub(crate) enum Admission {
    Open,
    Reply,
    Wait,
}

/// Even the smallest byte limit admits a single maximum-size message.
pub(crate) fn guaranteed_places(items: u64, bytes: u64) -> u64 {
    items.min((bytes / MAX_VALUE as u64).max(1))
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
        let mut command = json!([state, c.take, sent]);
        if let Some(hold) = &c.hold {
            command.as_array_mut().expect("made above").push(json!(hold));
        }
        if !c.current.is_empty() {
            // Preserve the digest of all older commands, including ones with a hold list.
            command.as_array_mut().expect("made above").push(json!({"current":c.current}));
        }
        let command = command.to_string();
        let command = hex(&Sha256::digest(command.as_bytes()));
        let staged = |s: &Store| c.send.as_ref().map(|_| s.reference(module, c.version));

        if c.version == current.version && c.version > 0 {
            if command != current.command {
                let text = format!("version {} was created by a different command", c.version);
                return reject(ErrorCode::Conflict, text);
            }
            return Ok(Committed {
                staged: staged(self),
                consumed: None,
                action: None,
                repeated: true,
            });
        }
        if c.version != current.version + 1 {
            let text = format!("the next version is {}", current.version + 1);
            return reject(ErrorCode::Version, text);
        }

        let changes = self.prepare_values(module, c)?;
        let action = c.take.as_ref().and_then(|t| self.is_action_token(module, t));
        let message = c.take.as_ref().filter(|_| action.is_none());
        let taken = message.map(|t| self.find_token(module, t)).transpose()?;
        let port = c.send.as_ref().map(|(local, _)| format!("{module}.{local}"));
        if let (Some(port), Some(body)) = (&port, &body) {
            self.check_send(port, body.len() as u64, taken.as_ref())?;
        }
        let mut needs = self.needs(module, c)?;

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
        needs.finished.clone_from(&finished);
        let flush = if self.deferred { Flush::Later } else { Flush::Now };
        self.transact(flush, |w, mirror| {
            if let Some((hub, input)) = &taken {
                w.one(
                    "UPDATE subscription SET consumed = consumed + 1 WHERE hub = ?1 AND port = ?2",
                    (hub, input),
                )?;
                if mirror.peeked_source.get(input) == Some(hub) {
                    w.one("DELETE FROM meta WHERE key = 'peeked_source/' || ?1", [input])?;
                }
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
            if let Some(number) = action {
                w.one(
                    "UPDATE action SET state = 'done', finished = ?2, version = ?3
                     WHERE number = ?1 AND state = 'waiting'",
                    (number as i64, wall_clock() as i64, c.version as i64),
                )?;
            }
            for (port, next) in &changes {
                next.save(w, port)?;
            }
            needs.write(w, mirror)?;
            w.one(
                "UPDATE module SET version = ?2, state = ?3, command = ?4 WHERE name = ?1",
                (module, c.version as i64, &state, &command),
            )
        })?;
        self.unflushed |= flush == Flush::Later;

        let mirror = &mut self.mirror;
        for (port, next) in changes {
            next.install(mirror, port);
        }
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
            if mirror.peeked_source.get(&input) == Some(&hub) {
                mirror.peeked_source.remove(&input);
            }
            self.arrivals.remove(&(hub, input));
        }
        if let (Some(port), Some(body)) = (port, body) {
            for hub in &self.plan.routes[&port] {
                mirror.hubs.get_mut(hub).expect("a checked route").staged += 1;
            }
            let output = mirror.outputs.get_mut(&port).expect("checked above");
            output.queue.push_back((c.version, body.len() as u64));
            output.bytes += body.len() as u64;
        }
        if action.is_some() {
            mirror.actions.get_mut(module).expect("found above").pop_front();
            mirror.forget_empty_actions(module);
        }
        needs.carry_out(mirror);
        let current = mirror.modules.get_mut(module).expect("found above");
        current.version = c.version;
        current.state = Arc::from(state);
        current.command = command;
        Ok(Committed { staged: staged(self), consumed, action, repeated: false })
    }

    /// What this commit changes about the attachments that are needed.
    fn needs(&self, module: &str, c: &Commit) -> Result<Needs> {
        let mut needs = Needs::default();
        let holder = |id: u64| self.mirror.attachments[&id].holders.get(module).copied();
        let mut wanted = BTreeSet::new();
        if let Some(hold) = &c.hold {
            for handle in hold {
                wanted.insert(self.complete_and_readable(module, &c.accepts, handle)?);
            }
            for id in wanted.iter().filter(|id| holder(**id) != Some(true)) {
                needs.hold.push((module.to_string(), *id, Some(true)));
            }
            for id in self.mirror.attachments.keys() {
                if holder(*id) == Some(true) && !wanted.contains(id) {
                    needs.hold.push((module.to_string(), *id, None));
                }
            }
        }
        if let Some((_, message)) = &c.send {
            let ids = self.mentions(module, &c.accepts, message)?;
            // What was stored to be sent is not needed by its sender any more.
            for id in ids.iter().filter(|id| holder(**id) == Some(false) && !wanted.contains(id)) {
                needs.hold.push((module.to_string(), *id, None));
            }
            needs.mention = Some(((Arc::from(module), c.version), ids));
        }
        Ok(needs)
    }

    /// Whether a message shown to a process is still first on its subscription,
    /// even if a different source of the input now has a message too.
    pub fn has_head(&self, module: &str, input: &str, token: &str) -> bool {
        self.source_of(&format!("{module}.{input}"), token).is_some()
    }

    /// Before answering the first peek on an input with several sources,
    /// save which source to show even if another hub receives a message.
    pub fn remember_head(&mut self, module: &str, input: &str, token: &str) -> Result<()> {
        let port = format!("{module}.{input}");
        let Some(hub) = self.source_of(&port, token).cloned() else {
            return reject(ErrorCode::NotHead, "the message is no longer waiting");
        };
        if self.mirror.subscriptions[&port].len() == 1
            || self.mirror.peeked_source.get(&port) == Some(&hub)
        {
            return Ok(());
        }
        if self.mirror.peeked_source.contains_key(&port) {
            return reject(ErrorCode::NotHead, "a different message was already shown");
        }
        self.transact(Flush::Now, |w, _| {
            w.one("INSERT INTO meta VALUES ('peeked_source/' || ?1, ?2)", (&port, &hub))
        })?;
        self.mirror.peeked_source.insert(port, hub);
        Ok(())
    }

    fn source_of(&self, port: &str, token: &str) -> Option<&String> {
        self.mirror.subscriptions.get(port)?.iter().find_map(|(hub, s)| {
            (s.items() > 0 && self.token(hub, port, s.consumed + 1) == token).then_some(hub)
        })
    }

    /// Finds the subscription whose first waiting message has this token.
    fn find_token(&self, module: &str, token: &str) -> Result<(String, String)> {
        for input in &self.graph.ports[module].inputs {
            let port = format!("{module}.{input}");
            if let Some(hub) = self.source_of(&port, token) {
                return Ok((hub.clone(), port));
            }
        }
        reject(ErrorCode::NotHead, "the token does not name a first waiting message")
    }

    // Leave one place along each paced path for a reply. Count the entire
    // path, so moving a message from a hub to an input creates no new credit.
    // Empty queues always take one message, even with a smaller byte limit.
    pub(crate) fn admission(&self, port: &str) -> Admission {
        if self.plan.loop_of_hub.is_empty() {
            return Admission::Open;
        }
        let limits = self.queue_limits();
        let queue = guaranteed_places(limits.queue_items, limits.queue_bytes);
        let mut result = Admission::Open;
        for name in &self.plan.routes[port] {
            let Some(&index) = self.plan.loop_of_hub.get(name) else { continue };
            let group = &self.plan.loops[index];
            if !matches!(group.policy, dolly_graph::LoopPolicy::Pace(_)) {
                continue;
            }
            let hub = &self.graph.hubs[name];
            let capacity = 2 * queue + guaranteed_places(hub.capacity, limits.hub_bytes);
            let state = &self.mirror.hubs[name];
            let reserved = hub.to.iter().any(|input| {
                let receiver = split_address(input).0;
                group.members.binary_search_by(|m| m.as_str().cmp(receiver)).is_ok()
                    && state.staged + (state.head - self.mirror.subscriptions[input][name].consumed)
                        >= capacity - 1
            });
            if reserved {
                // A single publication can lead into several loops. Room
                // reserved by a different loop is never ours to spend.
                if self.plan.loop_of_output.get(port) != Some(&index) {
                    return Admission::Wait;
                }
                result = Admission::Reply;
            }
        }
        result
    }

    // A message on a shared hub uses the same capacity regardless of its
    // sender. Taking it frees a place even if it came from outside the loop.
    fn is_loop_message(&self, output: &str, hub: &str) -> bool {
        self.plan
            .loop_of_output
            .get(output)
            .is_some_and(|index| self.plan.loop_of_hub.get(hub) == Some(index))
    }

    /// Check the exact head chosen for this input. A shared input may also
    /// receive messages from outside the loop.
    pub fn can_reply(&self, module: &str, output: &str, input: &str, token: &str) -> bool {
        let port = format!("{module}.{input}");
        let out = format!("{module}.{output}");
        self.source_of(&port, token).is_some_and(|hub| self.is_loop_message(&out, hub))
    }

    fn check_send(&self, port: &str, bytes: u64, taken: Option<&(String, String)>) -> Result<()> {
        let (module, local) = split_address(port);
        if !self.graph.ports[module].outputs.iter().any(|p| p == local) {
            return reject(ErrorCode::Denied, format!("{local:?} is not an output of this module"));
        }
        let Some(output) = self.mirror.outputs.get(port) else {
            return reject(ErrorCode::NoRoute, format!("output {local:?} is not connected"));
        };
        if self.sealed.contains(port) {
            let text = format!("the connections of {local:?} are being changed");
            return reject(ErrorCode::WouldBlock, text);
        }
        let items = output.queue.len() as u64;
        let fits = items == 0
            || (items < self.queue_limits().queue_items
                && output.bytes + bytes <= self.queue_limits().queue_bytes);
        if !fits {
            return reject(ErrorCode::WouldBlock, format!("the queue of {local:?} is full"));
        }
        match self.admission(port) {
            Admission::Open => {}
            Admission::Reply if taken.is_some_and(|(hub, _)| self.is_loop_message(port, hub)) => {}
            _ => {
                return reject(
                    ErrorCode::WouldBlock,
                    "room is reserved for a reply within the loop",
                );
            }
        }
        if self.is_full()? {
            return reject(ErrorCode::WouldBlock, "the storage limit of the instance is reached");
        }
        Ok(())
    }

    /// Whether a message of the largest permitted size fits.
    pub(crate) fn accepts_any(&self, port: &str) -> bool {
        let open = |_: &&Output| !self.sealed.contains(port);
        self.mirror.outputs.get(port).filter(open).is_some_and(|o| {
            let items = o.queue.len() as u64;
            items == 0
                || (items < self.queue_limits().queue_items
                    && o.bytes + MAX_VALUE as u64 <= self.queue_limits().queue_bytes)
        })
    }
}
