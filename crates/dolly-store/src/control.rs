//! Changes made by the host or an operator rather than by a module.

use crate::action::{Requested, wall_clock};
use crate::attachment::Needs;
use crate::pace::{Balance, Bucket};
use crate::{Flush, Limits, Result, Store, StoreError, Writer, exchange, load};
use dolly_graph::{Graph, LoopPolicy, Plan, compile, split_address};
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
    fn temporary_holds(&self, module: &str) -> Needs {
        let mut needs = Needs::default();
        for (&id, attachment) in &self.mirror.attachments {
            if attachment.holders.get(module) == Some(&false) {
                needs.hold.push((module.to_string(), id, None));
            }
        }
        needs
    }

    fn release_temporary_holds(&mut self, needs: Needs) -> Result<()> {
        if !needs.hold.is_empty() {
            self.transact(Flush::Now, |w, mirror| needs.write(w, mirror))?;
            needs.carry_out(&mut self.mirror);
        }
        Ok(())
    }

    /// Release temporary holds after the last request of this connection.
    /// A later generation keeps its uploads. The caller must also check that
    /// the module was not removed and replaced by another with the same name.
    pub fn release_uploads(&mut self, module: &str, generation: u64) -> Result<()> {
        if self.module(module)?.generation != generation {
            return Ok(());
        }
        self.release_temporary_holds(self.temporary_holds(module))
    }

    /// Release temporary uploads left by a previous worker. Call only with
    /// exclusive access before serving any module. Each module commits separately,
    /// so a retry after an interruption releases only the remaining uploads.
    pub fn release_abandoned_uploads(&mut self) -> Result<()> {
        // Scan once. Each transaction is bounded by the upload limit of one module.
        let mut by_module = BTreeMap::<String, Needs>::new();
        for (&id, attachment) in &self.mirror.attachments {
            for (module, &lasting) in &attachment.holders {
                if !lasting {
                    let needs = by_module.entry(module.clone()).or_default();
                    needs.hold.push((module.clone(), id, None));
                }
            }
        }
        for needs in by_module.into_values() {
            self.release_temporary_holds(needs)?;
        }
        Ok(())
    }

    /// Counts a new process of a module and returns its generation. Commits
    /// that carry an older generation are refused from now on.
    pub fn start_generation(&mut self, module: &str) -> Result<u64> {
        let next = self.module(module)?.generation + 1;
        let needs = self.temporary_holds(module);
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

    /// Replace an acceptance with the observed result. A delayed observation
    /// must never overwrite a finished operation or a reused identifier.
    pub fn finish_operation(
        &mut self,
        operation: &Operation,
        accepted: &Value,
        result: &Value,
    ) -> Result<()> {
        if accepted["pending"] != true || result["pending"] == true {
            return refuse("only a pending operation can be completed");
        }
        let sql = "UPDATE operation SET result = ?4
                   WHERE id = ?1 AND request = ?2 AND result = ?3";
        let parameters = (
            &operation.id,
            dolly_json::canonical(&operation.request),
            dolly_json::canonical(accepted),
            dolly_json::canonical(result),
        );
        self.transact(Flush::Now, |w, _| {
            if w.run(sql, parameters)? == 1 {
                Ok(())
            } else {
                refuse("the accepted operation is no longer current")
            }
        })
    }

    /// Which modules are allowed to exchange messages, even when they have
    /// nothing to send or receive at the moment.
    pub fn unpaused(&self) -> impl Iterator<Item = &str> {
        self.mirror.modules.iter().filter(|(_, m)| !m.paused).map(|(n, _)| n.as_str())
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
                if matches!(self.mirror.balances[index], Balance::Pace(_)) {
                    return refuse("a paced loop replenishes automatically and cannot be refilled");
                }
                if !(1..=1_000_000).contains(budget) {
                    return refuse("a budget must be in 1..=1000000");
                }
                self.transact(Flush::Now, |w, _| {
                    let parameters = (sorted.join(","), *budget as i64);
                    w.one("UPDATE loop SET remaining = ?2 WHERE members = ?1", parameters)?;
                    record(w, operation, &result)
                })?;
                self.mirror.balances[index] = Balance::Budget(*budget);
            }
            Change::Configure { base, configuration, limits } => {
                self.check_base(*base, limits)?;
                self.check_queues(&self.graph, &self.plan, limits)?;
                self.with_limits(limits, |store| {
                    store.transact(Flush::Now, |w, _| {
                        write_configuration(w, base + 1, configuration, limits)?;
                        record(w, operation, &result)
                    })
                })?;
                self.cfg = base + 1;
                self.configuration = configuration.clone();
                self.unseal();
            }
            Change::Reconnect { base, configuration, limits, graph, identities, discard } => {
                self.check_base(*base, limits)?;
                let plan = compile(graph)?;
                self.check_queues(graph, &plan, limits)?;
                let mut result = result;
                if *discard {
                    let left = self.left_over(graph, &plan);
                    result["discarded"] =
                        left.into_iter().filter_map(|(_, n)| n).sum::<u64>().into();
                }
                self.with_limits(limits, |store| {
                    store.reconnect(graph, plan, identities, *discard, |w| {
                        write_configuration(w, base + 1, configuration, limits)?;
                        record(w, operation, &result)
                    })
                })?;
                self.cfg = base + 1;
                self.configuration = configuration.clone();
                return Ok(Outcome { result, repeated: false });
            }
            Change::Request { module, action, values, within } => {
                self.check_request(module, values)?;
                let number = self.next_action()?;
                let expires = within.map(crate::action::expiry).transpose()?;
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

    /// SQLite sets the page limit on the connection, outside the transaction.
    /// Restore it explicitly if the change fails.
    fn with_limits(
        &mut self,
        limits: &Limits,
        change: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        let resize = self.limits.store_bytes != limits.store_bytes;
        if resize {
            load::set_page_limit(&self.db, limits.store_bytes)?;
        }
        if let Err(error) = change(self) {
            if resize {
                load::set_page_limit(&self.db, self.limits.store_bytes)?;
            }
            return Err(error);
        }
        self.limits = limits.clone();
        Ok(())
    }

    // An outbox can stay only on its original route, with at least one
    // original reader. Use the same rule for checking limits and committing.
    fn keeps_outbox(&self, plan: &Plan, port: &str) -> bool {
        let Some(route) = self.plan.routes.get(port) else { return false };
        plan.routes.get(port) == Some(route)
            && route.iter().any(|hub| {
                self.graph.hubs[hub]
                    .to
                    .iter()
                    .any(|reader| plan.sources.get(reader).is_some_and(|hubs| hubs.contains(hub)))
            })
    }

    /// The new limits must fit the queues that survive the change.
    fn check_queues(&self, graph: &Graph, plan: &Plan, limits: &Limits) -> Result<()> {
        let mut reasons = self.queue_obstacles(plan, limits);
        reasons.extend(self.reply_obstacles(graph, plan, limits));
        if reasons.is_empty() { Ok(()) } else { refuse(reasons.join("; ")) }
    }

    pub(super) fn queue_obstacles(&self, plan: &Plan, limits: &Limits) -> Vec<String> {
        let mut reasons = Vec::new();
        // Any single message may occupy an otherwise empty queue.
        let too_large = |items: u64, bytes: u64| {
            items > limits.queue_items || (items > 1 && bytes > limits.queue_bytes)
        };
        for (port, output) in &self.mirror.outputs {
            if too_large(output.queue.len() as u64, output.bytes) && self.keeps_outbox(plan, port) {
                reasons.push(format!("{port} exceeds the queue limit"));
            }
        }
        for (port, sources) in &self.mirror.subscriptions {
            for (hub, reader) in sources {
                if too_large(reader.items(), reader.bytes)
                    && plan.sources.get(port).is_some_and(|hubs| hubs.contains(hub))
                {
                    reasons.push(format!("{port} exceeds the queue limit for messages from {hub}"));
                }
            }
        }
        // A removed reader no longer holds messages on the hub. New readers
        // begin at the current end, so only retained subscriptions count.
        for (name, state) in &self.mirror.hubs {
            let received = self.graph.hubs[name]
                .to
                .iter()
                .filter(|port| plan.sources.get(*port).is_some_and(|hubs| hubs.contains(name)))
                .map(|port| self.mirror.subscriptions[port][name].received)
                .min()
                .unwrap_or(state.head);
            if state.head - received > 1 {
                let bytes: u64 = state
                    .items
                    .iter()
                    .skip((received - state.base) as usize)
                    .map(|i| i.bytes)
                    .sum();
                if bytes > limits.hub_bytes {
                    reasons.push(format!("hub {name} exceeds the byte limit"));
                }
            }
        }
        reasons
    }

    /// Names everything that still holds messages and would be affected by
    /// switching to `graph`. The switch is possible when the list is empty.
    pub fn obstacles(&self, graph: &Graph) -> Result<Vec<String>> {
        self.obstacles_with_limits(graph, &self.limits)
    }

    /// Also include queues too large for a proposed change of limits.
    pub fn obstacles_with_limits(&self, graph: &Graph, limits: &Limits) -> Result<Vec<String>> {
        let plan = compile(graph)?;
        let (mut reasons, _) = self.remaining(graph, &plan, false);
        reasons.extend(self.queue_obstacles(&plan, limits));
        reasons.extend(self.reply_obstacles(graph, &plan, limits));
        Ok(reasons)
    }

    // A new limit cannot recover an already saturated cycle. Check only
    // retained queues and report cycles, not individual busy branches.
    fn reply_obstacles(&self, graph: &Graph, plan: &Plan, limits: &Limits) -> Vec<String> {
        use crate::private::guaranteed_places;
        if !plan.loops.iter().any(|l| matches!(l.policy, LoopPolicy::Pace(_))) {
            return Vec::new();
        }
        let queue = guaranteed_places(limits.queue_items, limits.queue_bytes);
        let old_queue = guaranteed_places(self.limits.queue_items, self.limits.queue_bytes);
        // A change to a module's behaviour may itself break a prior wait.
        // Do not prevent such a repair, or an unrelated rate edit.
        let affected: BTreeSet<_> = plan
            .loop_of_hub
            .iter()
            .filter_map(|(name, &index)| {
                let group = &plan.loops[index];
                if !matches!(group.policy, LoopPolicy::Pace(_)) {
                    return None;
                }
                let same = self.plan.loop_of_hub.get(name).is_some_and(|&i| {
                    let old = &self.plan.loops[i];
                    matches!(old.policy, LoopPolicy::Pace(_)) && old.members == group.members
                });
                (!same
                    || queue < old_queue
                    || guaranteed_places(graph.hubs[name].capacity, limits.hub_bytes)
                        < guaranteed_places(self.graph.hubs[name].capacity, self.limits.hub_bytes))
                .then_some(index)
            })
            .collect();
        if affected.is_empty() {
            return Vec::new();
        }
        let mut full = graph.clone();
        full.hubs.retain(|name, hub| {
            let Some(&index) = plan.loop_of_hub.get(name) else { return false };
            if !affected.contains(&index) {
                return false;
            }
            let Some(state) = self.mirror.hubs.get(name) else { return false };
            let capacity = 2 * queue + guaranteed_places(hub.capacity, limits.hub_bytes);
            // Already accepted fan-out can fill the hub before an internal
            // sender gets another turn. Include all surviving output queues.
            let staged: u64 = hub
                .from
                .iter()
                .filter(|p| self.keeps_outbox(plan, p))
                .map(|p| self.mirror.outputs[p].queue.len() as u64)
                .sum();
            hub.to.retain(|p| {
                self.mirror
                    .subscriptions
                    .get(p)
                    .and_then(|sources| sources.get(name))
                    .is_some_and(|r| staged + (state.head - r.consumed) >= capacity)
            });
            !hub.from.is_empty() && !hub.to.is_empty()
        });
        dolly_graph::loops(&full).into_iter().map(|members| format!(
            "no reply space in the loop of {}. Consume a message first or increase capacity",
            members.join(", ")
        )).collect()
    }

    fn gains_reader(&self, graph: &Graph, name: &str) -> bool {
        graph.hubs.get(name).is_some_and(|hub| {
            hub.to.iter().any(|port| {
                !self
                    .mirror
                    .subscriptions
                    .get(port)
                    .is_some_and(|sources| sources.contains_key(name))
            })
        })
    }

    /// Messages affected by rewiring, with the count lost on explicit discard.
    /// No count means that a reader staying on the hub still needs the message.
    fn left_over(&self, graph: &Graph, plan: &Plan) -> Vec<(String, Option<u64>)> {
        let mut found = Vec::new();
        let keeps = |port: &String, hub: &String| {
            plan.sources.get(port).is_some_and(|hubs| hubs.contains(hub))
        };
        for (port, output) in self.mirror.outputs.iter().filter(|(_, o)| !o.queue.is_empty()) {
            let number = output.queue.len() as u64;
            let route = self.plan.routes.get(port);
            // They were sent while these readers were connected, so it does not
            // matter that they are not on the hub yet.
            let mut losing = 0;
            let mut staying = false;
            let mut gaining = false;
            for hub in route.into_iter().flatten() {
                gaining |= self.gains_reader(graph, hub);
                for reader in &self.graph.hubs[hub].to {
                    if keeps(reader, hub) {
                        staying = true;
                    } else {
                        losing += 1;
                    }
                }
            }
            let moved = plan.routes.get(port) != route;
            if !moved && gaining && staying {
                // Publishing after the switch would also deliver old data to
                // the new subscriber, even though the hub name did not change.
                found.push((
                    format!("{port} must publish {number} messages before adding readers"),
                    None,
                ));
            } else if moved || losing > 0 {
                let lost = if moved { number } else { number * losing };
                found.push((format!("{port} has {number} unpublished messages"), Some(lost)));
            }
        }
        for (port, sources) in &self.mirror.subscriptions {
            for (hub, s) in sources {
                let left = self.mirror.hubs[hub].head - s.consumed;
                if !keeps(port, hub) && left > 0 {
                    found.push((
                        format!("{port} has {left} unread messages from {hub}"),
                        Some(left),
                    ));
                }
            }
        }
        found
    }

    /// What prevents the change, and which readers must keep working to allow it.
    fn remaining(
        &self,
        graph: &Graph,
        plan: &Plan,
        discard: bool,
    ) -> (Vec<String>, BTreeSet<String>) {
        let mut reasons = Vec::new();
        let mut busy = BTreeSet::new();
        for (text, lost) in self.left_over(graph, plan) {
            if !discard || lost.is_none() {
                reasons.push(text);
            }
        }
        if !discard {
            for (name, port) in self.lost_readers(graph) {
                if self.mirror.hubs[name].head > self.mirror.subscriptions[port][name].consumed {
                    busy.insert(split_address(port).0.to_string());
                }
            }
        }
        let removing = self.mirror.modules.keys().any(|m| !graph.ports.contains_key(m));
        for (name, hub) in &graph.hubs {
            let Some(state) = self.mirror.hubs.get(name) else { continue };
            // A publication needs its sender's identity until the last reader
            // consumes it. Discard never skips messages for a reader that stays.
            let mut last = None;
            if removing {
                last = state
                    .items
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, item)| !graph.ports.contains_key(item.module.as_ref()));
            }
            for port in &hub.to {
                let Some(reader) = self.mirror.subscriptions.get(port).and_then(|s| s.get(name))
                else {
                    continue;
                };
                let waiting = state.head - reader.received;
                if let Some((offset, item)) = last
                    && reader.consumed < state.base + offset as u64 + 1
                {
                    reasons.push(format!(
                        "{port} must consume the messages from {} on {name} before the sender is removed",
                        item.module
                    ));
                } else if waiting > hub.capacity {
                    reasons.push(format!(
                        "{port} has {waiting} messages waiting on {name}, more than the new capacity"
                    ));
                } else {
                    continue;
                }
                busy.insert(split_address(port).0.to_string());
            }
        }
        (reasons, busy)
    }

    fn reconnect(
        &mut self,
        graph: &Graph,
        new_plan: Plan,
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
        let (obstacles, _) = self.remaining(graph, &new_plan, discard);
        if !obstacles.is_empty() {
            return refuse(format!("messages must be consumed first: {}", obstacles.join("; ")));
        }
        let old_graph = self.graph.clone();
        let discard_outputs: BTreeSet<_> = self
            .mirror
            .outputs
            .iter()
            .filter(|(port, output)| {
                !output.queue.is_empty() && !self.keeps_outbox(&new_plan, port)
            })
            .map(|(port, _)| port.clone())
            .collect();
        let clock = self.pacing.clock;
        let budgets = |plan: &Plan| {
            plan.loops
                .iter()
                .filter_map(|l| match l.policy {
                    LoopPolicy::Budget(amount) => Some((l.members.join(","), amount)),
                    _ => None,
                })
                .collect::<BTreeSet<_>>()
        };
        let old_budgets = budgets(&self.plan);
        let new_budgets = budgets(&new_plan);
        let paced: Vec<_> = new_plan
            .loops
            .iter()
            .filter_map(|l| match l.policy {
                LoopPolicy::Pace(pace) => {
                    Some((l.members.join(","), pace, self.prior_pace(&l.members)))
                }
                _ => None,
            })
            .collect();
        let had_pace = self.plan.loops.len() != old_budgets.len();
        let (updated, now) = self.transact(Flush::Now, |w, mirror| {
            // A disconnected output can still exist. A removed output must not
            // leave a value for a future output with the same name.
            for port in mirror.current.keys() {
                let (owner, local) = dolly_graph::split_address(port);
                if !graph.ports.get(owner).is_some_and(|p| p.outputs.iter().any(|o| o == local)) {
                    w.one("DELETE FROM meta WHERE key='current/' || ?1", [port])?;
                }
            }
            for name in old_graph.ports.keys().filter(|n| !graph.ports.contains_key(*n)) {
                w.one("DELETE FROM module WHERE name = ?1", [name])?;
                w.run(
                    "DELETE FROM meta WHERE key IN ('last_move/' || ?1, 'expired_through/' || ?1)",
                    [name],
                )?;
                w.run("DELETE FROM holder WHERE module = ?1", [name])?;
                w.run(
                    "UPDATE action SET state = 'cancelled', finished = ?2
                     WHERE module = ?1 AND state = 'waiting'",
                    (name, wall_clock() as i64),
                )?;
            }
            // Only if something is discarded. Otherwise these are empty.
            for (port, output) in &mirror.outputs {
                if let Some((last, _)) = output.queue.back()
                    && discard_outputs.contains(port)
                {
                    // An absent outbox entry no longer proves publication.
                    // Bound the history to one expiry position per sender.
                    let module = split_address(port).0;
                    if identities.contains_key(module) {
                        w.run(
                            "INSERT INTO meta VALUES ('expired_through/' || ?1, ?2)
                               ON CONFLICT(key) DO UPDATE SET value = excluded.value
                               WHERE CAST(value AS INTEGER) < CAST(excluded.value AS INTEGER)",
                            (module, last.to_string()),
                        )?;
                    }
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
                    // Tokens name a sequence on a hub and input. A later hub
                    // with the same name must never reuse those positions.
                    if mirror.hubs[name].head > 0 {
                        w.one(
                            "INSERT INTO meta VALUES ('hub_head/' || ?1, ?2)",
                            (name, mirror.hubs[name].head.to_string()),
                        )?;
                    }
                    w.one("DELETE FROM hub WHERE name = ?1", [name])?;
                }
            }
            for (name, hub) in &graph.hubs {
                let old = old_graph.hubs.get(name);
                let head = match mirror.hubs.get(name) {
                    Some(state) => state.head as i64,
                    None => {
                        let sql = "SELECT coalesce((SELECT value FROM meta
                                   WHERE key = 'hub_head/' || ?1), '0')";
                        let saved: String = w.transaction.query_row(sql, [name], |r| r.get(0))?;
                        let head =
                            saved.parse::<i64>().ok().filter(|n| *n >= 0).ok_or_else(|| {
                                StoreError::Corrupt(format!("invalid head for {name}"))
                            })?;
                        w.one("INSERT INTO hub VALUES (?1, ?2)", (name, head))?;
                        w.run("DELETE FROM meta WHERE key = 'hub_head/' || ?1", [name])?;
                        head
                    }
                };
                // A new reader starts after everything published before.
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
            for (port, hub) in &mirror.peeked_source {
                if !new_plan.sources.get(port).is_some_and(|hubs| hubs.contains(hub)) {
                    w.one("DELETE FROM meta WHERE key = 'peeked_source/' || ?1", [port])?;
                }
            }
            // With a single source the head was unambiguous, so a client
            // could already have seen it without a separate database write.
            // Keep that head when an additional source first becomes eligible.
            for (port, sources) in &mirror.subscriptions {
                if sources.len() == 1
                    && !mirror.peeked_source.contains_key(port)
                    && let Some((hub, source)) = sources.first_key_value()
                    && source.items() > 0
                    && new_plan.sources.get(port).is_some_and(|h| h.len() > 1 && h.contains(hub))
                {
                    w.one("INSERT INTO meta VALUES ('peeked_source/' || ?1, ?2)", (port, hub))?;
                }
            }
            for (members, _) in old_budgets.difference(&new_budgets) {
                w.one("DELETE FROM loop WHERE members = ?1", [members])?;
            }
            for (members, budget) in new_budgets.difference(&old_budgets) {
                w.one("INSERT INTO loop VALUES (?1, ?2)", (members, *budget as i64))?;
            }
            if had_pace {
                w.run("DELETE FROM meta WHERE key GLOB 'pace/*'", [])?;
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
            also(w)?;
            // Time spent waiting for the write lock belongs to the old policy.
            let now = clock.now();
            for (members, pace, prior) in &paced {
                let bucket = match *prior {
                    Some((index, since)) => {
                        mirror.balances[index].with_rate(*pace, now.saturating_sub(since))
                    }
                    None => Bucket::new(*pace),
                };
                w.one("INSERT INTO meta VALUES ('pace/' || ?1, ?2)", (members, bucket.encode()))?;
            }
            // A failed reload must roll back the change as well. Otherwise
            // the running instance keeps the old view of a new database.
            Ok((load::mirror(&w.transaction, graph, &new_plan)?, now))
        })?;
        self.mirror = updated;
        self.moves = exchange::moves(graph);
        self.graph = graph.clone();
        self.pacing.reconnect(&new_plan, now);
        self.plan = new_plan;
        self.arrivals.clear();
        self.unseal();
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
        self.prepare_change(graph, &self.limits.clone(), false)
    }

    /// Check queues before suspending processes. While they exit, prevent
    /// new messages from invalidating the check, even with discard enabled.
    pub fn prepare_change(
        &mut self,
        graph: &Graph,
        limits: &Limits,
        discard: bool,
    ) -> Result<Vec<String>> {
        let plan = compile(graph)?;
        let (obstacles, busy) = self.remaining(graph, &plan, discard);
        if discard && !obstacles.is_empty() {
            return refuse(format!("messages must be consumed first: {}", obstacles.join("; ")));
        }
        let mut sealed = self.changed_outputs(graph)?;
        sealed.retain(|port| !busy.contains(split_address(port).0));
        if obstacles.is_empty() {
            self.check_queues(graph, &plan, limits)?;
            self.pending_queue_limits = Some(Limits {
                queue_items: limits.queue_items.min(self.limits.queue_items),
                queue_bytes: limits.queue_bytes.min(self.limits.queue_bytes),
                hub_bytes: limits.hub_bytes.min(self.limits.hub_bytes),
                store_bytes: self.limits.store_bytes,
            });
        }
        self.sealed = sealed;
        Ok(obstacles)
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
            if smaller || losing.contains(name.as_str()) || self.gains_reader(graph, name) {
                found.extend(hub.from.iter().cloned());
            }
        }
        Ok(found)
    }

    /// Gives up a change that [`drain`](Self::drain) prepared.
    pub fn unseal(&mut self) {
        self.sealed.clear();
        self.pending_queue_limits = None;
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
