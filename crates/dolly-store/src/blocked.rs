//! Why messages do not move. For people who look for the cause.

use crate::Store;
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
    /// A hub is full, because these inputs have not taken its oldest message.
    Hub { hub: String, inputs: Vec<String> },
}

impl Store {
    /// The outputs with messages that cannot be published at the moment.
    pub fn blocked(&self) -> BTreeMap<String, Vec<Obstacle>> {
        let mut blocked = BTreeMap::new();
        for (port, output) in &self.mirror.outputs {
            let Some((_, bytes)) = output.queue.front() else { continue };
            let mut obstacles = Vec::new();
            if self.mirror.modules[dolly_graph::split_address(port).0].paused {
                obstacles.push(Obstacle::Paused);
            }
            if let Some(l) = self.plan.loop_of_output.get(port)
                && self.mirror.budgets[*l] == 0
            {
                obstacles.push(Obstacle::Budget { members: self.plan.loops[*l].members.clone() });
            }
            for hub in self.plan.routes.get(port).into_iter().flatten() {
                if self.has_room(hub, *bytes) {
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
