//! What every module is doing, and who waits for whom.
//!
//! Dolly sees requests and queues, not the inside of a program. So this says
//! what is certain, and names what is not: a module that does not ask for
//! anything may be working, or waiting for something outside.

use crate::engine::Seat;
use crate::supervisor::Phase;
use dolly_graph::{Graph, split_address};
use dolly_store::Obstacle;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// More requests in a row than this, without a step and without waiting, are
/// a loop that does nothing.
const FRUITLESS: u32 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Doing {
    /// There is no process that could do something, see its phase.
    Nothing,
    /// It waits for messages, and there are none.
    Idle,
    /// It waits for messages, although there are some: it keeps them for later.
    Keeping,
    /// It waits until a certain time, or for something it has begun itself.
    Timer,
    /// It works, or waits for something outside Dolly.
    Busy,
    /// One of its outputs is full.
    Blocked,
    /// Like `Blocked`, and the module it waits for waits for it in turn.
    Interlocked,
    /// It asks again and again without doing anything.
    Spinning,
}

/// A module cannot send before others have received something.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Waiting {
    pub module: String,
    /// The full output.
    pub output: String,
    pub obstacles: Vec<Obstacle>,
    /// The modules that have to receive first.
    #[serde(rename = "for")]
    pub others: BTreeSet<String>,
}

/// Which formats of an output an input can read, by what the programs said.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Readable {
    All,
    Some,
    None,
}

/// The formats a program announced for its ports.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Formats {
    #[serde(rename = "in")]
    pub inputs: BTreeMap<String, BTreeSet<String>>,
    #[serde(rename = "out")]
    pub outputs: BTreeMap<String, BTreeSet<String>>,
}

pub fn waiting(
    blocked: BTreeMap<String, Vec<Obstacle>>,
    is_writable: impl Fn(&str) -> bool,
) -> Vec<Waiting> {
    let full = blocked.into_iter().filter(|(output, _)| !is_writable(output));
    full.map(|(output, obstacles)| {
        let inputs = obstacles.iter().flat_map(|o| match o {
            Obstacle::Hub { inputs, .. } => inputs.as_slice(),
            _ => &[],
        });
        Waiting {
            module: split_address(&output).0.to_string(),
            others: inputs.map(|p| split_address(p).0.to_string()).collect(),
            output,
            obstacles,
        }
    })
    .collect()
}

/// Groups of modules in which everybody waits for another one of the group,
/// directly or through others.
pub fn interlocked(waiting: &[Waiting]) -> Vec<Vec<String>> {
    let mut next: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for w in waiting {
        next.entry(&w.module).or_default().extend(w.others.iter().map(String::as_str));
    }
    let reaches = |from: &str| -> BTreeSet<&str> {
        let mut seen = BTreeSet::new();
        let mut open: Vec<&str> = next.get(from).into_iter().flatten().copied().collect();
        while let Some(module) = open.pop() {
            if seen.insert(module) {
                open.extend(next.get(module).into_iter().flatten());
            }
        }
        seen
    };
    let all: BTreeMap<&str, BTreeSet<&str>> = next.keys().map(|m| (*m, reaches(m))).collect();
    let mut groups = BTreeSet::new();
    for (module, reached) in all.iter().filter(|(m, reached)| reached.contains(*m)) {
        let mutual = reached.iter().filter(|o| all.get(*o).is_some_and(|r| r.contains(module)));
        groups.insert(mutual.map(ToString::to_string).collect::<Vec<_>>());
    }
    groups.into_iter().collect()
}

pub fn doing(phase: Phase, seat: &Seat, waiting: &[Waiting], interlocked: &[Vec<String>]) -> Doing {
    if phase != Phase::Ready {
        return Doing::Nothing;
    }
    let activity = *seat.activity.lock().expect("no panic while held");
    let view = seat.view.borrow();
    if interlocked.iter().flatten().any(|m| *m == seat.name) {
        Doing::Interlocked
    } else if waiting.iter().any(|w| w.module == seat.name) {
        Doing::Blocked
    } else if activity.fruitless > FRUITLESS {
        Doing::Spinning
    } else if view.due.is_some() {
        Doing::Timer
    } else if activity.waiting_since != Some(view.clock) {
        Doing::Busy
    } else if view.ready.is_empty() && view.action.is_none() {
        Doing::Idle
    } else {
        Doing::Keeping
    }
}

/// How well the receivers of every hub understand its senders. Pairs with a
/// module that has never introduced itself are left out.
pub fn readable(
    graph: &Graph,
    formats: &BTreeMap<String, Formats>,
) -> Vec<(String, String, String, Readable)> {
    let find = |port: &str, side: fn(&Formats) -> &BTreeMap<String, BTreeSet<String>>| {
        let (module, name) = split_address(port);
        formats.get(module).and_then(|f| side(f).get(name))
    };
    let mut found = Vec::new();
    for (hub, h) in &graph.hubs {
        for from in &h.from {
            let Some(sent) = find(from, |f| &f.outputs) else { continue };
            for to in &h.to {
                let Some(read) = find(to, |f| &f.inputs) else { continue };
                let readable = match sent.intersection(read).count() {
                    0 => Readable::None,
                    n if n == sent.len() => Readable::All,
                    _ => Readable::Some,
                };
                found.push((from.clone(), hub.clone(), to.clone(), readable));
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(module: &str, others: &[&str]) -> Waiting {
        let others: Vec<String> = others.iter().map(|o| format!("{o}.in")).collect();
        let blocked = Obstacle::Hub { hub: "H".into(), inputs: others };
        waiting([(format!("{module}.out"), vec![blocked])].into(), |_| false).remove(0)
    }

    #[test]
    fn only_mutual_waiting_is_an_interlock() {
        // C waits for the pair, but nobody of the pair waits for C.
        let chain = [wait("A", &["B"]), wait("B", &["A", "D"]), wait("C", &["A"])];
        assert_eq!(interlocked(&chain), [["A", "B"]]);
        let long = [wait("A", &["B"]), wait("B", &["C"]), wait("C", &["A"]), wait("S", &["S"])];
        assert_eq!(interlocked(&long), [vec!["A", "B", "C"], vec!["S"]]);
        assert!(interlocked(&chain[..1]).is_empty());
    }

    #[test]
    fn an_output_with_room_does_not_hold_anybody_up() {
        let blocked = BTreeMap::from([
            ("A.x".to_string(), vec![Obstacle::Paused]),
            ("A.y".to_string(), vec![Obstacle::Budget { members: vec!["A".into()] }]),
        ]);
        let found = waiting(blocked, |output| output == "A.x");
        assert_eq!(found.len(), 1);
        assert!(found[0].output == "A.y" && found[0].others.is_empty());
    }
}
