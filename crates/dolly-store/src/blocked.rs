//! Why messages do not move. For people who look for the cause.

use crate::{
    Store,
    pace::{Balance, milliseconds},
};
use serde::Serialize;
use std::collections::BTreeMap;

/// What keeps the first message of an output's queue from being published.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "because", rename_all = "kebab-case")]
pub enum Obstacle {
    /// An operator suspended the exchanges of the module.
    Paused,
    /// The budget of a loop is used up.
    Budget { members: Vec<String> },
    /// The earliest time a token can be available for this loop.
    Pace { members: Vec<String>, retry_ms: u64 },
    /// A hub is full, because these inputs have not taken its oldest message.
    Hub { hub: String, inputs: Vec<String> },
}

impl Store {
    /// The outputs with messages that cannot be published at the moment.
    pub fn blocked(&self) -> BTreeMap<String, Vec<Obstacle>> {
        let mut blocked = BTreeMap::new();
        let now = self.pacing.now();
        for (port, output) in &self.mirror.outputs {
            let value = self.due_value(port).is_some();
            if !value && output.queue.is_empty() {
                continue;
            }
            let mut obstacles = Vec::new();
            if self.mirror.modules[dolly_graph::split_address(port).0].paused {
                obstacles.push(Obstacle::Paused);
            }
            if let Some(&index) = self.plan.loop_of_output.get(port) {
                let members = || self.plan.loops[index].members.clone();
                match self.mirror.balances[index] {
                    Balance::Budget(0) => obstacles.push(Obstacle::Budget { members: members() }),
                    Balance::Pace(_) => {
                        let retry_ms = milliseconds(self.pace_wait(index, now));
                        if retry_ms > 0 {
                            obstacles.push(Obstacle::Pace { members: members(), retry_ms });
                        }
                    }
                    _ => {}
                }
            }
            for hub in self.plan.routes.get(port).into_iter().flatten() {
                if value || self.has_room(hub, output.queue[0].1) {
                    continue;
                }
                let slowest = self.mirror.received_by_all(&self.graph, hub);
                let mut inputs = self.graph.hubs[hub].to.clone();
                inputs.retain(|p| self.mirror.subscriptions[p][hub].received == slowest);
                obstacles.push(Obstacle::Hub { hub: hub.clone(), inputs });
            }
            if !obstacles.is_empty() {
                blocked.insert(port.clone(), obstacles);
            }
        }
        blocked
    }
}
