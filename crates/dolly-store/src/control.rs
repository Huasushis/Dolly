//! Changes made by the host or an operator rather than by a module.

use crate::action::{Requested, wall_clock};
use crate::attachment::Needs;
use crate::{Flush, Limits, Result, Store, StoreError, Writer, exchange, load};
use dolly_graph::{Graph, Plan, compile, split_address};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Results of control operations that are kept to answer repeated requests.
const KEPT_OPERATIONS: u64 = 1000;
/// Earlier configurations that one can return to.
const KEPT_CONFIGURATIONS: i64 = 100;

/// Identifies one request of an operator. Repeating it with the same id and
/// content returns the first result; reusing the id for something else fails.
#[derive(Debug, Clone, PartialEq)]
pub struct Operation {
    pub id: String,
    pub request: Value,
}

#[derive(Debug, Clone)]
pub enum Change {
    /// Only record the operation. For actions that do not touch stored data.
    Note,
    /// Suspend or permit new exchanges of modules. Private commits continue.
    Pause { modules: Vec<String>, paused: bool },
    /// Set the remaining budget of the loop with these members.
    Refill { members: Vec<String>, budget: u64 },
    /// Replace the configuration without touching connections.
    Configure { base: u64, configuration: Value, limits: Limits },
    /// Replace configuration and connections. Messages that would lose their
    /// place must have been consumed. `identities` covers all modules of the
    /// new graph; existing modules keep theirs.
    Reconnect {
        base: u64,
        configuration: Value,
        limits: Limits,
        graph: Box<Graph>,
        identities: BTreeMap<String, String>,
        /// Lose messages that have no place in the new connections, instead of
        /// refusing the change.
        discard: bool,
    },
    /// Ask a module to carry out one of its actions.
    Request {
        module: String,
        action: String,
        values: Value,
        /// Give up if the module did not get it in this many seconds.
        within: Option<u64>,
    },
}

/// An earlier configuration, or the current one.
#[derive(Debug, Clone, PartialEq)]
pub struct Past {
    pub cfg: u64,
    /// When it became effective, in seconds since 1970.
    pub at: u64,
    pub configuration: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub result: Value,
    /// The operation had been carried out before; nothing changed now.
    pub repeated: bool,
}

fn refuse<T>(message: impl Into<String>) -> Result<T> {
    Err(StoreError::Refused(message.into()))
}

impl Store {
    /// Counts a new process of a module and returns its generation. Commits
    /// that carry an older generation are refused from now on.
    pub fn start_generation(&mut self, module: &str) -> Result<u64> {
        let next = self.module(module)?.generation + 1;
        // What the last process stored but did not send is of no use any more.
        let unused = |a: &crate::attachment::Attachment| a.holders.get(module) == Some(&false);
        let mut needs = Needs::default();
        for (id, _) in self.mirror.attachments.iter().filter(|(_, a)| unused(a)) {
            needs.hold.push((module.to_string(), *id, None));
        }
        self.transact(Flush::Now, |w, mirror| {
            needs.write(w, mirror)?;
            w.one("UPDATE module SET generation = ?2 WHERE name = ?1", (module, next as i64))
        })?;
        needs.carry_out(&mut self.mirror);
        self.mirror.modules.get_mut(module).expect("found above").generation = next;
        Ok(next)
    }

    /// The latest configurations, newest first, or only the one with a number.
    pub fn history(&self, cfg: Option<u64>) -> Result<Vec<Past>> {
        let sql = "SELECT cfg, at, configuration FROM history WHERE ?1 IS NULL OR cfg = ?1
                   ORDER BY cfg DESC";
        let mut query = self.db.prepare_cached(sql)?;
        let mut rows = query.query([cfg.map(|c| c as i64)])?;
        let mut found = Vec::new();
        while let Some(row) = rows.next()? {
            let (cfg, at): (i64, i64) = (row.get(0)?, row.get(1)?);
            let text: String = row.get(2)?;
            let configuration = serde_json::from_str(&text)
                .map_err(|e| StoreError::Corrupt(format!("configuration {cfg}: {e}")))?;
            found.push(Past { cfg: cfg as u64, at: at as u64, configuration });
        }
        Ok(found)
    }

    /// The stored result of an operation, if it was carried out.
    pub fn operation(&self, id: &str) -> Result<Option<(Value, Value)>> {
        let mut query =
            self.db.prepare_cached("SELECT request, result FROM operation WHERE id = ?1")?;
        let mut rows = query.query([id])?;
        let Some(row) = rows.next()? else { return Ok(None) };
        let read = |text: String| {
            serde_json::from_str(&text)
                .map_err(|e| StoreError::Corrupt(format!("operation {id}: {e}")))
        };
        Ok(Some((read(row.get(0)?)?, read(row.get(1)?)?)))
    }

    /// Carries out a change and stores its result in the same transaction.
    pub fn control(
        &mut self,
        operation: Option<&Operation>,
        change: &Change,
        result: Value,
    ) -> Result<Outcome> {
        if let Some(op) = operation
            && let Some((request, result)) = self.operation(&op.id)?
        {
            if request != op.request {
                return refuse(format!("operation {} was used for a different request", op.id));
            }
            return Ok(Outcome { result, repeated: true });
        }
        match change {
            Change::Note => {
                self.transact(Flush::Now, |w, _| record(w, operation, &result))?;
            }
            Change::Pause { modules, paused } => {
                for module in modules {
                    self.module(module)?;
                }
                self.transact(Flush::Now, |w, _| {
                    for module in modules {
                        w.one(
                            "UPDATE module SET paused = ?2 WHERE name = ?1",
                            (module, *paused as i64),
                        )?;
                    }
                    record(w, operation, &result)
                })?;
                for module in modules {
                    self.mirror.modules.get_mut(module).expect("checked above").paused = *paused;
                }
            }
            Change::Refill { members, budget } => {
                let mut sorted = members.clone();
                sorted.sort();
                let Some(index) = self.plan.loops.iter().position(|l| l.members == sorted) else {
                    return refuse(format!("{} is not a loop", members.join(", ")));
                };
                if !(1..=1_000_000).contains(budget) {
                    return refuse("a budget must be in 1..=1000000");
                }
                self.transact(Flush::Now, |w, _| {
                    let parameters = (sorted.join(","), *budget as i64);
                    w.one("UPDATE loop SET remaining = ?2 WHERE members = ?1", parameters)?;
                    record(w, operation, &result)
                })?;
                self.mirror.budgets[index] = *budget;
            }
            Change::Configure { base, configuration, limits } => {
                self.check_base(*base, limits)?;
                self.transact(Flush::Now, |w, _| {
                    write_configuration(w, base + 1, configuration, limits)?;
                    record(w, operation, &result)
                })?;
                self.cfg = base + 1;
                self.configuration = configuration.clone();
                self.limits = limits.clone();
            }
            Change::Reconnect { base, configuration, limits, graph, identities, discard } => {
                self.check_base(*base, limits)?;
                let mut result = result;
                if *discard {
                    let left = self.left_over(&compile(graph)?);
                    result["discarded"] = left.iter().map(|(_, n)| n).sum::<u64>().into();
                }
                self.reconnect(graph, identities, *discard, |w| {
                    write_configuration(w, base + 1, configuration, limits)?;
                    record(w, operation, &result)
                })?;
                self.cfg = base + 1;
                self.configuration = configuration.clone();
                self.limits = limits.clone();
                return Ok(Outcome { result, repeated: false });
            }
            Change::Request { module, action, values, within } => {
                self.check_request(module, values)?;
                let number = self.next_action()?;
                let expires = within.map(|s| wall_clock() + s);
                let (name, values) = (action.clone(), values.clone());
                let request = Requested { number, name, values, expires };
                let mut result = result;
                result["number"] = number.into();
                self.transact(Flush::Now, |w, _| {
                    Store::write_request(w, module, &request)?;
                    record(w, operation, &result)
                })?;
                self.mirror.actions.entry(module.clone()).or_default().push_back(request);
                return Ok(Outcome { result, repeated: false });
            }
        }
        Ok(Outcome { result, repeated: false })
    }

    fn check_base(&self, base: u64, limits: &Limits) -> Result<()> {
        if base != self.cfg {
            return refuse(format!("the configuration is at version {}, not {base}", self.cfg));
        }
        limits.validate().map_err(StoreError::Refused)
    }

    /// Names everything that still holds messages and would be affected by
    /// switching to `graph`. The switch is possible when the list is empty.
    pub fn obstacles(&self, graph: &Graph) -> Result<Vec<String>> {
        let left = self.left_over(&compile(graph)?);
        Ok(left.into_iter().map(|(text, _)| text).chain(self.too_full(graph)).collect())
    }

    /// Messages that have no place in other connections, with their number. A
    /// message counts once for every reader.
    fn left_over(&self, plan: &Plan) -> Vec<(String, u64)> {
        let mut found = Vec::new();
        let keeps = |port: &String, hub: &String| {
            plan.sources.get(port).is_some_and(|hubs| hubs.contains(hub))
        };
        for (port, output) in self.mirror.outputs.iter().filter(|(_, o)| !o.queue.is_empty()) {
            let number = output.queue.len() as u64;
            let route = self.plan.routes.get(port);
            // They were sent while these readers were connected, so it does not
            // matter that they are not on the hub yet.
            let losing = route.into_iter().flatten().map(|hub| {
                self.graph.hubs[hub].to.iter().filter(|reader| !keeps(reader, hub)).count() as u64
            });
            let losing: u64 = losing.sum();
            let moved = plan.routes.get(port) != route;
            if moved || losing > 0 {
                let lost = if moved { number } else { number * losing };
                found.push((format!("{port} has {number} unpublished messages"), lost));
            }
        }
        for (port, sources) in &self.mirror.subscriptions {
            for (hub, s) in sources {
                let left = self.mirror.hubs[hub].head - s.consumed;
                if !keeps(port, hub) && left > 0 {
                    found.push((format!("{port} has {left} unread messages from {hub}"), left));
                }
            }
        }
        found
    }

    /// Hubs that hold more than they may in `graph`. Discarding would not help:
    /// which messages would that be?
    fn too_full(&self, graph: &Graph) -> Vec<String> {
        let mut found = Vec::new();
        for (name, hub) in graph.hubs.iter().filter(|(n, _)| self.graph.hubs.contains_key(*n)) {
            let waiting = self.mirror.waiting(&self.graph, name).items;
            if waiting > hub.capacity {
                found.push(format!("{name} holds {waiting} messages, more than the new capacity"));
            }
        }
        found
    }

    fn reconnect(
        &mut self,
        graph: &Graph,
        identities: &BTreeMap<String, String>,
        discard: bool,
        also: impl FnOnce(&Writer) -> Result<()>,
    ) -> Result<()> {
        if graph.rev != self.graph.rev + 1 {
            return refuse(format!(
                "the next version of the connections is {}",
                self.graph.rev + 1
            ));
        }
        if !identities.keys().eq(graph.ports.keys()) {
            return refuse("every module needs exactly one identity");
        }
        for (name, module) in &self.mirror.modules {
            if identities.get(name).is_some_and(|i| *i != module.identity) {
                return refuse(format!("module {name} cannot change its identity"));
            }
        }
        let obstacles = if discard { self.too_full(graph) } else { self.obstacles(graph)? };
        if !obstacles.is_empty() {
            return refuse(format!("messages must be consumed first: {}", obstacles.join("; ")));
        }
        let new_plan = compile(graph)?;
        let old_graph = self.graph.clone();
        let old_routes = self.plan.routes.clone();
        let old_loops: BTreeSet<_> =
            self.plan.loops.iter().map(|l| (l.members.clone(), l.budget)).collect();
        self.transact(Flush::Now, |w, mirror| {
            for name in old_graph.ports.keys().filter(|n| !graph.ports.contains_key(*n)) {
                w.one("DELETE FROM module WHERE name = ?1", [name])?;
                w.run("DELETE FROM holder WHERE module = ?1", [name])?;
                w.run(
                    "UPDATE action SET state = 'cancelled', finished = ?2
                     WHERE module = ?1 AND state = 'waiting'",
                    (name, wall_clock() as i64),
                )?;
            }
            // Only if something is discarded. Otherwise these are empty.
            for (port, output) in &mirror.outputs {
                if !output.queue.is_empty() && new_plan.routes.get(port) != old_routes.get(port) {
                    w.run("DELETE FROM outbox WHERE port = ?1", [port])?;
                }
            }
            for (name, identity) in identities {
                if !old_graph.ports.contains_key(name) {
                    let sql = "INSERT INTO module VALUES (?1, ?2, 0, 0, 'null', '', 0)";
                    w.one(sql, (name, identity))?;
                }
            }
            for (name, hub) in &old_graph.hubs {
                let kept = graph.hubs.get(name);
                for port in hub.to.iter().filter(|p| !kept.is_some_and(|h| h.to.contains(p))) {
                    w.one("DELETE FROM subscription WHERE hub = ?1 AND port = ?2", (name, port))?;
                }
                if kept.is_none() {
                    // Only something left if it is discarded.
                    w.run("DELETE FROM delivery WHERE hub = ?1", [name])?;
                    w.one("DELETE FROM hub WHERE name = ?1", [name])?;
                }
            }
            for (name, hub) in &graph.hubs {
                let old = old_graph.hubs.get(name);
                if old.is_none() {
                    w.one("INSERT INTO hub VALUES (?1, 0)", [name])?;
                }
                // A new reader starts after everything published before.
                let head = mirror.hubs.get(name).map_or(0, |h| h.head) as i64;
                for port in hub.to.iter().filter(|p| !old.is_some_and(|h| h.to.contains(p))) {
                    let sql = "INSERT INTO subscription VALUES (?1, ?2, ?3, ?3)";
                    w.one(sql, (name, port, head))?;
                }
            }
            for (port, hub) in &mirror.last_source {
                if !new_plan.sources.get(port).is_some_and(|hubs| hubs.contains(hub)) {
                    w.one("DELETE FROM last_source WHERE port = ?1", [port])?;
                }
            }
            for (members, budget) in &old_loops {
                if !new_plan.loops.iter().any(|l| (&l.members, l.budget) == (members, *budget)) {
                    w.one("DELETE FROM loop WHERE members = ?1", [members.join(",")])?;
                }
            }
            for l in &new_plan.loops {
                if !old_loops.contains(&(l.members.clone(), l.budget)) {
                    let parameters = (l.members.join(","), l.budget as i64);
                    w.one("INSERT INTO loop VALUES (?1, ?2)", parameters)?;
                }
            }
            // Removing the slowest reader can finish messages.
            for (name, hub) in &graph.hubs {
                let Some(state) = mirror.hubs.get(name) else { continue };
                let consumed = |p: &String| {
                    let old = mirror.subscriptions.get(p).and_then(|s| s.get(name));
                    old.map_or(state.head, |s| s.consumed)
                };
                let base = hub.to.iter().map(consumed).min().expect("a hub has readers");
                w.run(
                    "DELETE FROM delivery WHERE hub = ?1 AND sequence <= ?2",
                    (name, base as i64),
                )?;
            }
            w.run(
                "DELETE FROM message WHERE NOT EXISTS (SELECT 1 FROM delivery d
                    WHERE d.module = message.module AND d.version = message.version)
                 AND NOT EXISTS (SELECT 1 FROM outbox o
                    WHERE o.port = message.port AND o.version = message.version)",
                [],
            )?;
            for sql in [
                "DELETE FROM mention WHERE NOT EXISTS (SELECT 1 FROM message m
                    WHERE m.module = mention.module AND m.version = mention.version)",
                "DELETE FROM attachment WHERE id NOT IN (SELECT attachment FROM mention)
                    AND id NOT IN (SELECT attachment FROM holder)",
            ] {
                w.run(sql, [])?;
            }
            let text = serde_json::to_string(graph).expect("a graph serializes");
            w.one("UPDATE meta SET value = ?1 WHERE key = 'graph'", [text])?;
            also(w)
        })?;
        self.mirror = load::mirror(&self.db, graph, &new_plan)?;
        self.moves = exchange::moves(graph);
        self.graph = graph.clone();
        self.plan = new_plan;
        self.last_move.clear();
        self.arrivals.clear();
        self.sealed.clear();
        Ok(())
    }

    /// Prepares a change to `graph` while modules continue to work. Outputs
    /// whose messages would be in the way accept nothing more, so that the
    /// messages already there can be consumed. Returns what is left, like
    /// [`obstacles`](Self::obstacles). Call it again after every exchange.
    ///
    /// A module that still has to consume such messages may keep sending the
    /// results, unless it is part of a circle of such modules.
    pub fn drain(&mut self, graph: &Graph) -> Result<Vec<String>> {
        let mut busy: BTreeSet<&str> = BTreeSet::new();
        for (name, port) in self.lost_readers(graph) {
            if self.mirror.hubs[name].head > self.mirror.subscriptions[port][name].consumed {
                busy.insert(split_address(port).0);
            }
        }
        let mut sealed = self.changed_outputs(graph)?;
        sealed.retain(|port| !busy.contains(split_address(port).0));
        self.sealed = sealed;
        self.obstacles(graph)
    }

    /// Pairs of a hub and an input that reads from it now, but not in `graph`.
    fn lost_readers<'a>(&'a self, graph: &'a Graph) -> impl Iterator<Item = (&'a str, &'a String)> {
        self.graph.hubs.iter().flat_map(move |(name, hub)| {
            let kept =
                move |port: &&String| graph.hubs.get(name).is_some_and(|h| h.to.contains(*port));
            hub.to.iter().filter(move |p| !kept(p)).map(move |p| (name.as_str(), p))
        })
    }

    /// Outputs that accept nothing for a moment while the connections change
    /// to `graph`.
    pub fn changed_outputs(&self, graph: &Graph) -> Result<BTreeSet<String>> {
        let plan = compile(graph)?;
        let moved =
            self.plan.routes.iter().filter(|(p, routes)| plan.routes.get(*p) != Some(routes));
        let mut found: BTreeSet<String> = moved.map(|(port, _)| port.clone()).collect();
        let losing: BTreeSet<&str> = self.lost_readers(graph).map(|(hub, _)| hub).collect();
        for (name, hub) in &self.graph.hubs {
            let smaller = graph.hubs.get(name).is_some_and(|h| h.capacity < hub.capacity);
            if smaller || losing.contains(name.as_str()) {
                found.extend(hub.from.iter().cloned());
            }
        }
        Ok(found)
    }

    /// Gives up a change that [`drain`](Self::drain) prepared.
    pub fn unseal(&mut self) {
        self.sealed.clear();
    }
}

fn write_configuration(w: &Writer, cfg: u64, configuration: &Value, limits: &Limits) -> Result<()> {
    let limits = serde_json::to_string(limits).expect("limits serialize");
    for (key, value) in [
        ("cfg", cfg.to_string()),
        ("configuration", dolly_json::canonical(configuration)),
        ("limits", limits),
    ] {
        w.one("UPDATE meta SET value = ?2 WHERE key = ?1", (key, value))?;
    }
    w.one(
        "INSERT INTO history VALUES (?1, ?2, ?3)",
        (cfg as i64, wall_clock() as i64, dolly_json::canonical(configuration)),
    )?;
    w.run("DELETE FROM history WHERE cfg <= ?1", [cfg as i64 - KEPT_CONFIGURATIONS])?;
    Ok(())
}

fn record(w: &Writer, operation: Option<&Operation>, result: &Value) -> Result<()> {
    let Some(op) = operation else { return Ok(()) };
    w.one(
        "INSERT INTO operation(id, number, request, result)
         VALUES (?1, (SELECT coalesce(max(number), 0) + 1 FROM operation), ?2, ?3)",
        (&op.id, dolly_json::canonical(&op.request), dolly_json::canonical(result)),
    )?;
    let sql = "DELETE FROM operation WHERE number <= (SELECT max(number) FROM operation) - ?1";
    w.run(sql, [KEPT_OPERATIONS as i64])?;
    Ok(())
}
