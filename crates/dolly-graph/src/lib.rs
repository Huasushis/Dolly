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

use serde::de::{Error, MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer, Serialize};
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

/// All outputs that send back into this loop share one publication limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Feedback {
    pub members: Vec<String>,
    #[serde(flatten)]
    pub policy: LoopPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LoopPolicy {
    /// The operator must explicitly replenish the remaining publications.
    Budget(u64),
    /// The running instance earns one publication each period.
    Pace(Pace),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Pace {
    /// Maximum number of publications saved up during idle time.
    pub burst: u64,
    /// Milliseconds per publication across the whole loop.
    pub period_ms: u64,
}

impl LoopPolicy {
    /// Publications available when a new loop starts.
    pub fn capacity(self) -> u64 {
        match self {
            Self::Budget(n) => n,
            Self::Pace(p) => p.burst,
        }
    }
}

// Serde also accepts a positional array for a struct. A loop policy must
// name its fields, including the units of the period.
fn object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<T, D::Error> {
    struct Fields<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for Fields<T> {
        type Value = T;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object with named fields")
        }

        fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }

    d.deserialize_map(Fields(std::marker::PhantomData))
}

impl<'de> Deserialize<'de> for Pace {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            burst: u64,
            period_ms: u64,
        }

        let Fields { burst, period_ms } = object(d)?;
        Ok(Self { burst, period_ms })
    }
}

impl<'de> Deserialize<'de> for Feedback {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // Missing fields default to None. An explicit null must fail.
        fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
            d: D,
        ) -> Result<Option<T>, D::Error> {
            T::deserialize(d).map(Some)
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            members: Vec<String>,
            #[serde(default, deserialize_with = "present")]
            budget: Option<u64>,
            #[serde(default, deserialize_with = "present")]
            pace: Option<Pace>,
        }

        let Fields { members, budget, pace } = object(d)?;
        let policy = match (budget, pace) {
            (Some(n), None) => LoopPolicy::Budget(n),
            (None, Some(p)) => LoopPolicy::Pace(p),
            _ => {
                return Err(D::Error::custom(
                    "each feedback entry needs exactly one of budget and pace",
                ));
            }
        };
        Ok(Self { members, policy })
    }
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
    InvalidLimit {
        members: Vec<String>,
        field: &'static str,
        maximum: u64,
    },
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
                write!(f, "feedback for {m:?} needs distinct members and one entry per loop")
            }
            InvalidLimit { members, field, maximum } => {
                write!(f, "{field} for the loop {} must be in 1..={maximum}", members.join(", "))
            }
            UnacknowledgedLoop(m) => {
                write!(f, "{} form a loop and need a budget or pace in feedback", m.join(", "))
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
    pub policy: LoopPolicy,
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
    /// Hubs with both a sender and a receiver in the same loop. A sender
    /// outside that loop can share its queue without spending its budget.
    pub loop_of_hub: BTreeMap<String, usize>,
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
    // Index membership once. Scanning all loops per output or all readers
    // per writer would make even a sparse collection of loops expensive.
    let mut loop_of = BTreeMap::new();
    for (index, group) in loops.iter().enumerate() {
        for name in &group.members {
            loop_of.insert(name.as_str(), index);
        }
    }
    let mut loop_of_output = BTreeMap::new();
    let mut loop_of_hub = BTreeMap::new();
    for (name, hub) in &graph.hubs {
        let group = |p: &PortAddress| loop_of.get(split_address(p).0).copied();
        let readers: BTreeSet<usize> = hub.to.iter().filter_map(group).collect();
        let mut inside = None;
        for port in &hub.from {
            if let Some(index) = group(port).filter(|i| readers.contains(i)) {
                loop_of_output.insert(port.clone(), index);
                // Two such loops would reach each other through this hub,
                // so the graph compiler would already have joined them.
                inside = Some(index);
            }
        }
        if let Some(index) = inside {
            loop_of_hub.insert(name.clone(), index);
        }
    }
    Ok(Plan { routes, sources, loops, loop_of_output, loop_of_hub })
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
    let mut policies = BTreeMap::new();
    for entry in &graph.feedback {
        let mut members = entry.members.clone();
        members.sort();
        members.dedup();
        let check = |field, value, maximum| {
            if (1..=maximum).contains(&value) {
                Ok(())
            } else {
                Err(GraphError::InvalidLimit { members: members.clone(), field, maximum })
            }
        };
        match entry.policy {
            LoopPolicy::Budget(n) => check("budget", n, 1_000_000)?,
            LoopPolicy::Pace(p) => {
                check("burst", p.burst, 1_000_000)?;
                check("period_ms", p.period_ms, 86_400_000)?;
            }
        }
        let valid = !members.is_empty() && members.len() == entry.members.len();
        if !valid || policies.insert(members, entry.policy).is_some() {
            return Err(GraphError::InvalidFeedback(entry.members.clone()));
        }
    }
    let mut loops = Vec::new();
    for members in cycles::loops(graph) {
        match policies.remove(&members) {
            Some(policy) => loops.push(Loop { members, policy }),
            None => return Err(GraphError::UnacknowledgedLoop(members)),
        }
    }
    match policies.into_keys().next() {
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
