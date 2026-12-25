//! Difference between two versions of a graph. Computing it changes nothing.

use crate::{Feedback, Graph, GraphError, compile, paths, split_address};
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Difference {
    pub base: u64,
    pub target: u64,
    /// Newly permitted (output, input) relations. These widen who sees what.
    pub added: Vec<[String; 2]>,
    pub removed: Vec<[String; 2]>,
    /// Relations that exist in both versions but use another hub.
    pub rerouted: Vec<[String; 2]>,
    pub changed_hubs: Vec<String>,
    /// Instances whose ports, hubs or loop changed. Does not follow
    /// consequences further downstream.
    pub affected: Vec<String>,
    pub old_feedback: Vec<Feedback>,
    pub new_feedback: Vec<Feedback>,
    /// Someone should look at this change: it adds relations or alters a loop.
    pub needs_review: bool,
}

impl Difference {
    pub fn is_empty(&self) -> bool {
        self.changed_hubs.is_empty() && self.affected.is_empty()
    }
}

/// Compares two valid graphs. Member order inside a hub is not a difference.
pub fn compare(old: &Graph, new: &Graph) -> Result<Difference, GraphError> {
    let (old_plan, new_plan) = (compile(old)?, compile(new)?);
    let (before, after) = (paths(old), paths(new));
    let pair = |(a, b): &(String, String)| [a.clone(), b.clone()];

    let hub_names: BTreeSet<&String> = old.hubs.keys().chain(new.hubs.keys()).collect();
    let normal = |g: &Graph, name: &String| {
        g.hubs.get(name).map(|h| {
            let sorted = |v: &[String]| v.iter().cloned().collect::<BTreeSet<_>>();
            (sorted(&h.from), sorted(&h.to), h.capacity)
        })
    };
    let changed_hubs: Vec<String> =
        hub_names.into_iter().filter(|n| normal(old, n) != normal(new, n)).cloned().collect();

    let mut affected = BTreeSet::new();
    for name in old.ports.keys().chain(new.ports.keys()) {
        let ports = |g: &Graph| {
            g.ports.get(name).map(|p| {
                let sorted = |v: &[String]| v.iter().cloned().collect::<BTreeSet<_>>();
                (sorted(&p.inputs), sorted(&p.outputs))
            })
        };
        if ports(old) != ports(new) {
            affected.insert(name.clone());
        }
    }
    for hub in changed_hubs.iter().flat_map(|n| [old.hubs.get(n), new.hubs.get(n)]).flatten() {
        affected.extend(hub.from.iter().chain(&hub.to).map(|p| split_address(p).0.to_string()));
    }
    let as_feedback = |loops: &[crate::Loop]| -> Vec<Feedback> {
        loops.iter().map(|l| Feedback { members: l.members.clone(), budget: l.budget }).collect()
    };
    let (old_feedback, new_feedback) = (as_feedback(&old_plan.loops), as_feedback(&new_plan.loops));
    for entry in old_feedback.iter().filter(|f| !new_feedback.contains(f)) {
        affected.extend(entry.members.iter().cloned());
    }
    for entry in new_feedback.iter().filter(|f| !old_feedback.contains(f)) {
        affected.extend(entry.members.iter().cloned());
    }

    let added: Vec<_> = after.keys().filter(|k| !before.contains_key(k)).map(pair).collect();
    Ok(Difference {
        base: old.rev,
        target: new.rev,
        needs_review: !added.is_empty() || old_feedback != new_feedback,
        removed: before.keys().filter(|k| !after.contains_key(k)).map(pair).collect(),
        rerouted: before
            .iter()
            .filter(|(k, hub)| after.get(k).is_some_and(|h| h != *hub))
            .map(|(k, _)| pair(k))
            .collect(),
        added,
        changed_hubs,
        affected: affected.into_iter().collect(),
        old_feedback,
        new_feedback,
    })
}
