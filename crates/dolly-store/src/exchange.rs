//! Publish and receive: the two moves between a module's private queues and
//! the hubs.

use crate::{Flush, Item, Mirror, Result, Store, StoreError, Writer};
use dolly_graph::Graph;
use dolly_wire::{ErrorCode, Rejection};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kind {
    Receive { hub: String, port: String },
    Publish { port: String },
}

/// A move that the connections permit, whether or not it is possible now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Move {
    /// `R/hub/Instance.input` or `T/Instance.output`. A module takes turns
    /// among its moves in byte order of these names.
    pub name: String,
    pub kind: Kind,
}

/// What [`Store::exchange`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exchange {
    /// New exchanges of this module are suspended.
    Paused,
    /// Nothing was possible, for example because another module took the last
    /// free place first. Nothing changed.
    Idle,
    Published {
        port: String,
        /// The commit that queued the message.
        version: u64,
        /// Hubs and the position the message got there.
        hubs: Vec<(String, u64)>,
    },
    Received {
        hub: String,
        port: String,
        sequence: u64,
        /// Every subscription has now received one more message, so the
        /// writers of the hub gained a free place.
        freed: bool,
    },
}

pub(crate) fn moves(graph: &Graph) -> BTreeMap<String, Vec<Move>> {
    let mut all: BTreeMap<String, Vec<Move>> =
        graph.ports.keys().map(|m| (m.clone(), Vec::new())).collect();
    let mut add = |port: &str, name: String, kind: Kind| {
        let module = dolly_graph::split_address(port).0;
        let list = all.get_mut(module).expect("a checked graph");
        if !list.iter().any(|m| m.name == name) {
            list.push(Move { name, kind });
        }
    };
    for (hub, h) in &graph.hubs {
        for port in &h.to {
            let kind = Kind::Receive { hub: hub.clone(), port: port.clone() };
            add(port, format!("R/{hub}/{port}"), kind);
        }
        for port in &h.from {
            add(port, format!("T/{port}"), Kind::Publish { port: port.clone() });
        }
    }
    for list in all.values_mut() {
        list.sort_by(|a, b| a.name.cmp(&b.name));
    }
    all
}

impl Mirror {
    /// Save the choice in the same transaction as the exchange. Outputs with
    /// only one possible move need no further writes after the first turn.
    fn save_turn(&self, w: &Writer, module: &str, name: &str) -> Result<()> {
        if self.last_move.get(module).is_none_or(|last| last != name) {
            w.one(
                "INSERT OR REPLACE INTO meta(key, value) VALUES ('last_move/' || ?1, ?2)",
                (module, name),
            )?;
        }
        Ok(())
    }
}

impl Store {
    fn is_possible(&self, kind: &Kind) -> bool {
        match kind {
            Kind::Publish { port } => {
                if self.pending_queue_limits.is_some() && self.sealed.contains(port) {
                    return false;
                }
                let Some((_, bytes)) = self.mirror.outputs[port].queue.front() else {
                    return false;
                };
                let charged = self.plan.loop_of_output.get(port);
                if charged.is_some_and(|l| self.mirror.budgets[*l] == 0) {
                    return false;
                }
                self.plan.routes[port].iter().all(|hub| self.has_room(hub, *bytes))
            }
            Kind::Receive { hub, port } => {
                let s = &self.mirror.subscriptions[port][hub];
                let state = &self.mirror.hubs[hub];
                s.received < state.head
                    && s.items() < self.queue_limits().queue_items
                    && (s.items() == 0
                        || s.bytes + state.item(s.received + 1).bytes
                            <= self.queue_limits().queue_bytes)
            }
        }
    }

    /// Whether a hub can take a message of this size now.
    pub(crate) fn has_room(&self, hub: &str, bytes: u64) -> bool {
        let waiting = self.mirror.waiting(&self.graph, hub);
        waiting.items < self.graph.hubs[hub].capacity
            && (waiting.items == 0 || waiting.bytes + bytes <= self.queue_limits().hub_bytes)
    }

    /// Whether an exchange for this module would do something.
    pub fn can_exchange(&self, module: &str) -> bool {
        self.mirror.modules.get(module).is_some_and(|m| !m.paused)
            && self.moves[module].iter().any(|m| self.is_possible(&m.kind))
    }

    /// Performs at most one publish or receive, continuing after the last
    /// successful move so that no direction starves another.
    pub fn exchange(&mut self, module: &str, generation: u64) -> Result<Exchange> {
        let current = self.module(module)?;
        if current.generation != generation {
            let rejection = Rejection::new(ErrorCode::Fenced, "the module has a newer generation");
            return Err(StoreError::Rejected(rejection));
        }
        if current.paused {
            return Ok(Exchange::Paused);
        }
        let last = self.mirror.last_move.get(module).map_or("", String::as_str);
        let possible = || self.moves[module].iter().filter(|m| self.is_possible(&m.kind));
        let Some(next) = possible().find(|m| m.name.as_str() > last).or_else(|| possible().next())
        else {
            return Ok(Exchange::Idle);
        };
        let Move { name, kind } = next.clone();
        let done = match kind {
            Kind::Publish { port } => self.publish(module, port, &name)?,
            Kind::Receive { hub, port } => self.receive(module, hub, port, &name)?,
        };
        self.mirror.last_move.insert(module.to_string(), name);
        self.unflushed = true;
        Ok(done)
    }

    fn publish(&mut self, module: &str, port: String, name: &str) -> Result<Exchange> {
        let (version, bytes) = *self.mirror.outputs[&port].queue.front().expect("is_possible");
        let hubs = self.plan.routes[&port].clone();
        let charged = self.plan.loop_of_output.get(&port).copied();
        let members = charged.map(|l| self.plan.loops[l].members.join(","));
        self.transact(Flush::Later, |w, mirror| {
            for hub in &hubs {
                let sequence = mirror.hubs[hub].head as i64 + 1;
                w.one("UPDATE hub SET head = ?2 WHERE name = ?1", (hub, sequence))?;
                w.one(
                    "INSERT INTO delivery(hub, sequence, module, version) VALUES (?1, ?2, ?3, ?4)",
                    (hub, sequence, module, version as i64),
                )?;
            }
            if let Some(members) = &members {
                w.one(
                    "UPDATE loop SET remaining = remaining - 1 WHERE members = ?1 AND remaining > 0",
                    [members],
                )?;
            }
            w.one("DELETE FROM outbox WHERE port = ?1 AND version = ?2", (&port, version as i64))?;
            mirror.save_turn(w, module, name)
        })?;
        let mirror = &mut self.mirror;
        let output = mirror.outputs.get_mut(&port).expect("is_possible");
        output.queue.pop_front();
        output.bytes -= bytes;
        let sender: Arc<str> = Arc::from(module);
        for hub in &hubs {
            let state = mirror.hubs.get_mut(hub).expect("a checked graph");
            state.head += 1;
            state.items.push_back(Item { module: sender.clone(), version, bytes });
        }
        mirror.references.insert((sender, version), hubs.len());
        if let Some(l) = charged {
            mirror.budgets[l] -= 1;
        }
        let positions = hubs.into_iter().map(|h| {
            let head = mirror.hubs[&h].head;
            (h, head)
        });
        let hubs = positions.collect();
        Ok(Exchange::Published { port, version, hubs })
    }

    fn receive(&mut self, module: &str, hub: String, port: String, name: &str) -> Result<Exchange> {
        self.transact(Flush::Later, |w, mirror| {
            w.one(
                "UPDATE subscription SET received = received + 1 WHERE hub = ?1 AND port = ?2",
                (&hub, &port),
            )?;
            mirror.save_turn(w, module, name)
        })?;
        let before = self.mirror.received_by_all(&self.graph, &hub);
        let sources = self.mirror.subscriptions.get_mut(&port).expect("a checked graph");
        let subscription = sources.get_mut(&hub).expect("a checked graph");
        subscription.received += 1;
        subscription.bytes += self.mirror.hubs[&hub].item(subscription.received).bytes;
        let sequence = subscription.received;
        let freed = self.mirror.received_by_all(&self.graph, &hub) > before;
        Ok(Exchange::Received { hub, port, sequence, freed })
    }
}
