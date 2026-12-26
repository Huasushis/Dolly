//! Static description of which output port reaches which input port.
//!
//! A module instance has named input and output ports. A **hub** joins a set of
//! output ports to a set of input ports: everything published on any of its
//! outputs reaches all of its inputs, in one common order. A hub has no code
//! and does not wait for all writers. The term is specific to Dolly; it is a
//! hyperedge of a directed hypergraph, and unlike a "topic" or "channel" in
//! message brokers its members are fixed before anything runs.
//!
//! [`compile`] rejects a graph that is ambiguous or has unacknowledged loops
//! and returns lookup tables for the parts that move messages. Nothing here
//! performs input or output.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

mod compare;
mod cycles;

pub use compare::{Difference, compare};

/// `Instance.port`, for example `Clock.tick`.
pub type PortAddress = String;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Graph {
    /// Version of the connections, starting at 1.
    pub rev: u64,
    pub ports: BTreeMap<String, Ports>,
    pub hubs: BTreeMap<String, Hub>,
    pub feedback: Vec<Feedback>,
}

/// Local port names of one instance. The two directions are separate name spaces.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ports {
    #[serde(rename = "in")]
    pub inputs: Vec<String>,
    #[serde(rename = "out")]
    pub outputs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hub {
    pub from: Vec<PortAddress>,
    pub to: Vec<PortAddress>,
    /// How many publications may wait for the slowest reader.
    pub capacity: u64,
}

/// Acknowledges one loop. Every publication that stays inside the loop uses up
/// one unit of the budget; at zero the loop stops until an operator refills it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Feedback {
    pub members: Vec<String>,
    pub budget: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphError {
    Revision,
    InvalidName(String),
    DuplicatePort(String),
    Capacity(String),
    /// A hub has no member on one side.
    EmptySide(String),
    DuplicateMember {
        hub: String,
        port: String,
    },
    /// The address is not a port of that direction.
    UnknownPort {
        hub: String,
        port: String,
    },
    /// Two hubs carry the same output to the same input.
    DuplicatePath {
        from: String,
        to: String,
        hubs: [String; 2],
    },
    InvalidFeedback(Vec<String>),
    /// These instances form a loop that `feedback` does not list exactly.
    UnacknowledgedLoop(Vec<String>),
    /// `feedback` lists instances that do not form exactly one loop.
    NoSuchLoop(Vec<String>),
}

impl fmt::Display for GraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use GraphError::*;
        match self {
            Revision => write!(f, "rev must be at least 1"),
            InvalidName(n) => write!(f, "{n:?} is not a valid name"),
            DuplicatePort(p) => write!(f, "port {p} is declared twice"),
            Capacity(h) => write!(f, "hub {h}: capacity must be at least 1"),
            EmptySide(h) => write!(f, "hub {h}: needs at least one member on each side"),
            DuplicateMember { hub, port } => write!(f, "hub {hub}: {port} is listed twice"),
            UnknownPort { hub, port } => {
                write!(f, "hub {hub}: {port} is not a declared port of that direction")
            }
            DuplicatePath { from, to, hubs: [a, b] } => {
                write!(f, "{from} reaches {to} through both {a} and {b}")
            }
            InvalidFeedback(m) => {
                write!(
                    f,
                    "feedback for {m:?} needs distinct members, a positive budget and one entry per loop"
                )
            }
            UnacknowledgedLoop(m) => {
                write!(f, "{} form a loop: add them to feedback with a budget", m.join(", "))
            }
            NoSuchLoop(m) => {
                write!(f, "feedback lists {}, which is not exactly one loop", m.join(", "))
            }
        }
    }
}

impl std::error::Error for GraphError {}

/// Whether `s` matches `[A-Za-z][A-Za-z0-9_-]{0,62}`.
pub fn is_name(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=63).contains(&b.len())
        && b[0].is_ascii_alphabetic()
        && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

/// Splits `Instance.port`.
pub fn split_address(address: &str) -> (&str, &str) {
    address.split_once('.').unwrap_or((address, ""))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loop {
    /// Instances of the loop, sorted.
    pub members: Vec<String>,
    pub budget: u64,
}

/// A checked graph with lookup tables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// Hubs that each connected output publishes to, sorted.
    pub routes: BTreeMap<PortAddress, Vec<String>>,
    /// Hubs that each connected input reads from, sorted.
    pub sources: BTreeMap<PortAddress, Vec<String>>,
    pub loops: Vec<Loop>,
    /// Outputs whose publications are charged to a loop, as an index into `loops`.
    pub loop_of_output: BTreeMap<PortAddress, usize>,
}

/// Checks a graph. The first problem in a fixed order is reported.
pub fn compile(graph: &Graph) -> Result<Plan, GraphError> {
    if graph.rev == 0 {
        return Err(GraphError::Revision);
    }
    let mut inputs = BTreeSet::new();
    let mut outputs = BTreeSet::new();
    for (instance, ports) in &graph.ports {
        named(instance)?;
        for (names, side) in [(&ports.inputs, &mut inputs), (&ports.outputs, &mut outputs)] {
            for name in names {
                named(name)?;
                let address = format!("{instance}.{name}");
                if !side.insert(address.clone()) {
                    return Err(GraphError::DuplicatePort(address));
                }
            }
        }
    }

    let mut routes: BTreeMap<PortAddress, Vec<String>> = BTreeMap::new();
    let mut sources: BTreeMap<PortAddress, Vec<String>> = BTreeMap::new();
    for (name, hub) in &graph.hubs {
        named(name)?;
        if hub.capacity == 0 {
            return Err(GraphError::Capacity(name.clone()));
        }
        let sides = [(&hub.from, &outputs, &mut routes), (&hub.to, &inputs, &mut sources)];
        for (members, declared, index) in sides {
            if members.is_empty() {
                return Err(GraphError::EmptySide(name.clone()));
            }
            let mut seen = BTreeSet::new();
            for port in members {
                let member = || (name.clone(), port.clone());
                if !declared.contains(port) {
                    let (hub, port) = member();
                    return Err(GraphError::UnknownPort { hub, port });
                }
                if !seen.insert(port) {
                    let (hub, port) = member();
                    return Err(GraphError::DuplicateMember { hub, port });
                }
                index.entry(port.clone()).or_default().push(name.clone());
            }
        }
    }
    single_path(graph, &routes)?;

    let loops = acknowledged_loops(graph)?;
    let mut loop_of_output = BTreeMap::new();
    for (output, hubs) in &routes {
        let instance = split_address(output).0;
        let stays_inside = |l: &Loop| {
            let member = |i: &str| l.members.binary_search_by(|m| m.as_str().cmp(i)).is_ok();
            member(instance)
                && hubs.iter().flat_map(|h| &graph.hubs[h].to).any(|p| member(split_address(p).0))
        };
        if let Some(index) = loops.iter().position(stays_inside) {
            loop_of_output.insert(output.clone(), index);
        }
    }
    Ok(Plan { routes, sources, loops, loop_of_output })
}

/// Members of every loop, whether it is acknowledged or not. Ports that the
/// graph does not declare are ignored.
pub fn loops(graph: &Graph) -> Vec<Vec<String>> {
    let known = |ports: &[String]| {
        let mut ports = ports.to_vec();
        ports.retain(|p| graph.ports.contains_key(split_address(p).0));
        ports
    };
    let hubs = graph.hubs.iter().map(|(name, h)| {
        let hub = Hub { from: known(&h.from), to: known(&h.to), capacity: h.capacity };
        (name.clone(), hub)
    });
    cycles::loops(&Graph { hubs: hubs.collect(), ..graph.clone() })
}

fn named(name: &str) -> Result<(), GraphError> {
    if is_name(name) { Ok(()) } else { Err(GraphError::InvalidName(name.to_string())) }
}

/// Two hubs that share an output must not share an input. Only pairs of hubs
/// with a common output are compared, so complete relations are never expanded.
fn single_path(
    graph: &Graph,
    routes: &BTreeMap<PortAddress, Vec<String>>,
) -> Result<(), GraphError> {
    let readers: BTreeMap<&str, BTreeSet<&str>> = graph
        .hubs
        .iter()
        .map(|(name, hub)| (name.as_str(), hub.to.iter().map(String::as_str).collect()))
        .collect();
    let mut compared = BTreeSet::new();
    for (from, hubs) in routes {
        for (i, a) in hubs.iter().enumerate() {
            for b in &hubs[i + 1..] {
                if !compared.insert((a, b)) {
                    continue;
                }
                let (small, large) = match (&readers[a.as_str()], &readers[b.as_str()]) {
                    (x, y) if x.len() <= y.len() => (x, y),
                    (x, y) => (y, x),
                };
                if let Some(to) = small.iter().find(|p| large.contains(*p)) {
                    return Err(GraphError::DuplicatePath {
                        from: from.clone(),
                        to: to.to_string(),
                        hubs: [a.clone(), b.clone()],
                    });
                }
            }
        }
    }
    Ok(())
}

fn acknowledged_loops(graph: &Graph) -> Result<Vec<Loop>, GraphError> {
    let mut budgets = BTreeMap::new();
    for entry in &graph.feedback {
        let mut members = entry.members.clone();
        members.sort();
        members.dedup();
        let valid = !members.is_empty() && members.len() == entry.members.len() && entry.budget > 0;
        if !valid || budgets.insert(members, entry.budget).is_some() {
            return Err(GraphError::InvalidFeedback(entry.members.clone()));
        }
    }
    let mut loops = Vec::new();
    for members in cycles::loops(graph) {
        match budgets.remove(&members) {
            Some(budget) => loops.push(Loop { members, budget }),
            None => return Err(GraphError::UnacknowledgedLoop(members)),
        }
    }
    match budgets.into_keys().next() {
        Some(members) => Err(GraphError::NoSuchLoop(members)),
        None => Ok(loops),
    }
}

/// Every permitted (output, input, hub) relation. Its size is the product of
/// the hub sides, so call it for display and comparison only.
pub fn paths(graph: &Graph) -> BTreeMap<(PortAddress, PortAddress), String> {
    let mut all = BTreeMap::new();
    for (name, hub) in &graph.hubs {
        for from in &hub.from {
            for to in &hub.to {
                all.insert((from.clone(), to.clone()), name.clone());
            }
        }
    }
    all
}

/// Number of (output, input) relations, without expanding them.
pub fn path_count(graph: &Graph) -> u128 {
    graph.hubs.values().map(|h| h.from.len() as u128 * h.to.len() as u128).sum()
}
