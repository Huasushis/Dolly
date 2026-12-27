//! Durable state of one running instance.
//!
//! All data of an instance lives in one SQLite file with a single writer.
//! Exactly three operations move module data, each in one transaction:
//!
//! 1. [`Store::commit`] — a module replaces its private state and may, in the
//!    same step, remove one waiting message and queue one message.
//! 2. publish — a queued message gets the next position on every hub its
//!    output is connected to, on all of them or on none.
//! 3. receive — one published message enters the private queue of one input.
//!
//! An operator's requests to a module and attachments, contents too large for a
//! message, are moved by the same commits.
//!
//! [`Store::exchange`] performs one publish or receive for a module, whichever
//! is next in rotation and possible. None of the operations waits for anything.
//!
//! # Representation
//!
//! A published message is stored once, however many inputs it reaches. Per hub
//! a row in `delivery` gives it a sequence number. Each subscription, a pair of
//! hub and input port, holds two positions: everything up to `received` has
//! entered the private queue, everything up to `consumed` has been taken out
//! by the module. The private queue is the range between them.
//!
//! # Durability
//!
//! A module is told that a commit succeeded only after the data was flushed to
//! the storage device. The host also flushes exchanges before showing them.
//! A loss of power undoes unflushed transactions only
//! together with everything later, so the file is always one consistent
//! earlier moment and no confirmed commit is lost.

mod action;
mod attachment;
mod blocked;
mod control;
mod current;
mod exchange;
mod load;
mod pace;
mod private;

use dolly_graph::{Graph, GraphError, Plan};
use dolly_wire::{Message, Rejection};
use rusqlite::{Connection, Params, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

pub use action::{ActionRecord, PendingAction, Requested};
pub use attachment::{CHUNK, FORMAT as ATTACHMENT, MAX_ATTACHMENT};
pub use blocked::Obstacle;
pub use control::{Change, Operation, Outcome, Past};
pub use current::Current;
pub use exchange::Exchange;
pub use pace::PacedLoop;
pub use private::{Commit, Committed};

/// Version of the table layout.
const SCHEMA: u64 = 2;
/// Room beyond `store_bytes` for consuming, publishing and control changes.
const RESERVE_BYTES: u64 = 64 << 20;

#[derive(Debug)]
pub enum StoreError {
    /// The request is refused and nothing changed. The code tells a module why.
    Rejected(Rejection),
    /// SQLite reported an error and the transaction was undone.
    Database(rusqlite::Error),
    /// The file contradicts itself or belongs to another version.
    Corrupt(String),
    Graph(GraphError),
    /// The change is refused because of current contents or a stale base.
    Refused(String),
    /// A test asked for a failure here.
    Injected,
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Rejected(r) => r.fmt(f),
            StoreError::Database(e) => write!(f, "database: {e}"),
            StoreError::Corrupt(m) => write!(f, "stored data is inconsistent: {m}"),
            StoreError::Graph(e) => e.fmt(f),
            StoreError::Refused(m) => f.write_str(m),
            StoreError::Injected => write!(f, "injected failure"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Database(e)
    }
}

impl From<GraphError> for StoreError {
    fn from(e: GraphError) -> Self {
        StoreError::Graph(e)
    }
}

impl StoreError {
    /// Whether the same operation may succeed later without intervention:
    /// the disk is full, or the file is briefly unavailable.
    pub fn is_temporary(&self) -> bool {
        use rusqlite::ErrorCode::*;
        matches!(self, StoreError::Database(rusqlite::Error::SqliteFailure(e, _))
            if matches!(e.code, DiskFull | DatabaseBusy | DatabaseLocked | SystemIoFailure))
    }
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// Bounds of one instance. A queue that is empty accepts any single message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase", default)]
pub struct Limits {
    /// Messages in one private queue: per output, and per subscription of an input.
    pub queue_items: u64,
    /// Bytes in one private queue.
    pub queue_bytes: u64,
    /// Bytes on one hub that some subscription has not received yet.
    pub hub_bytes: u64,
    /// Bytes in occupied database pages. At the limit sending stops, while
    /// waiting messages can still be received and consumed.
    pub store_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { queue_items: 8, queue_bytes: 1 << 20, hub_bytes: 8 << 20, store_bytes: 1 << 30 }
    }
}

impl Limits {
    pub fn validate(&self) -> std::result::Result<(), String> {
        let ranges = [
            ("queueItems", self.queue_items, 1, 65_536),
            ("queueBytes", self.queue_bytes, 1, 1 << 30),
            ("hubBytes", self.hub_bytes, 1, 1 << 40),
            ("storeBytes", self.store_bytes, 1 << 20, 1 << 44),
        ];
        for (name, value, low, high) in ranges {
            if !(low..=high).contains(&value) {
                return Err(format!("limits.{name} must be in {low}..={high}"));
            }
        }
        Ok(())
    }
}

/// The first waiting message of a subscription.
#[derive(Debug, PartialEq)]
pub struct Arrival {
    /// Names this position in a commit that consumes it. Stays the same across
    /// restarts for as long as the message waits.
    pub token: String,
    /// Names the publication. Equal for every input that got the same one.
    pub reference: String,
    pub source: dolly_wire::protocol::Source,
    pub message: Message,
}

/// What a module may learn about its own data.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub generation: u64,
    pub version: u64,
    /// JSON text of the private state.
    pub state: Arc<str>,
    pub paused: bool,
    /// Inputs with a waiting message.
    pub ready: Vec<String>,
    /// Outputs that accept any message of permitted size right now.
    pub writable: Vec<String>,
    /// Physically writable outputs reserved for a step consuming a loop input.
    pub reply_outputs: Vec<String>,
}

pub use dolly_wire::protocol::MessageStatus;

/// Fill level of one queue, for operators.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Level {
    pub items: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Levels {
    /// Connected outputs with a change waiting to publish. These are not queued messages.
    #[serde(rename = "pendingValues", skip_serializing_if = "Vec::is_empty")]
    pub pending_values: Vec<String>,
    /// Queued, unpublished messages by output.
    pub outputs: BTreeMap<String, Level>,
    /// By hub: messages that some subscription has not received.
    pub hubs: BTreeMap<String, Level>,
    /// By hub: number of messages ever published there.
    pub positions: BTreeMap<String, u64>,
    /// By `hub/input`: received, unconsumed messages.
    pub inputs: BTreeMap<String, Level>,
    /// Remaining publications in loops with a finite budget.
    pub loops: Vec<(Vec<String>, u64)>,
    /// Current credit and rate in loops with automatic replenishment.
    pub paced: Vec<PacedLoop>,
    /// Stored attachments that somebody needs.
    pub attachments: Level,
    /// Requests of operators that a module has not carried out, by module.
    pub actions: BTreeMap<String, u64>,
    /// Occupied database pages in bytes, excluding free pages and the log.
    pub file_bytes: u64,
}

impl Levels {
    /// Whether no message or connected value change is waiting.
    pub fn is_drained(&self) -> bool {
        self.pending_values.is_empty()
            && [&self.outputs, &self.hubs, &self.inputs]
                .iter()
                .all(|levels| levels.values().all(|l| l.items == 0))
    }
}

// ---------------------------------------------------------------------------
// In-memory copy of everything except message bodies. It is changed only after
// the transaction that makes the same change has committed, so decisions do
// not need to query the file. `audit` compares it with the file.

#[derive(Debug, Clone, PartialEq)]
struct Module {
    identity: String,
    generation: u64,
    version: u64,
    state: Arc<str>,
    /// Digest of the last commit, to recognise a repetition.
    command: String,
    paused: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Output {
    /// Queued messages, oldest first: version of the commit and size.
    queue: VecDeque<(u64, u64)>,
    bytes: u64,
}

#[derive(Debug, Clone, PartialEq)]
struct Item {
    module: Arc<str>,
    version: u64,
    bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct HubState {
    head: u64,
    /// Unpublished messages in all output queues leading to this hub.
    staged: u64,
    /// Everything up to here was consumed by every subscription and is gone.
    base: u64,
    /// Items `base + 1 ..= head`.
    items: VecDeque<Item>,
}

impl HubState {
    fn item(&self, sequence: u64) -> &Item {
        &self.items[(sequence - self.base - 1) as usize]
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Subscription {
    received: u64,
    consumed: u64,
    /// Size of the private queue.
    bytes: u64,
}

impl Subscription {
    fn items(&self) -> u64 {
        self.received - self.consumed
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Mirror {
    /// The visible value and, at most, one unexchanged replacement per output.
    current: BTreeMap<String, current::Slot>,
    modules: BTreeMap<String, Module>,
    outputs: BTreeMap<String, Output>,
    hubs: BTreeMap<String, HubState>,
    /// By input port, then hub.
    subscriptions: BTreeMap<String, BTreeMap<String, Subscription>>,
    /// Last committed balances in the order of `Plan::loops`.
    balances: Vec<pace::Balance>,
    /// Hub that each input with several sources consumed from last.
    last_source: BTreeMap<String, String>,
    /// Source already shown to the module by peek, until consumption.
    peeked_source: BTreeMap<String, String>,
    /// Last successful exchange per module, including across restarts.
    last_move: BTreeMap<String, String>,
    /// Publication receipts up to this version expired on discard.
    expired_through: BTreeMap<String, u64>,
    /// Number of `delivery` rows that refer to a message.
    references: HashMap<(Arc<str>, u64), usize>,
    /// Waiting requests of operators, oldest first. Without empty queues.
    actions: BTreeMap<String, VecDeque<Requested>>,
    attachments: BTreeMap<u64, attachment::Attachment>,
    /// Attachments a message refers to. Only messages that do.
    mentioned: HashMap<(Arc<str>, u64), BTreeSet<u64>>,
    /// Attachments of which only chunks are left, to be deleted.
    garbage: BTreeSet<u64>,
}

impl Mirror {
    /// Lowest `received` among the subscriptions of a hub.
    fn received_by_all(&self, graph: &Graph, hub: &str) -> u64 {
        let position = |port: &String| self.subscriptions[port][hub].received;
        graph.hubs[hub].to.iter().map(position).min().expect("a hub has readers")
    }

    fn consumed_by_all(&self, graph: &Graph, hub: &str) -> u64 {
        let position = |port: &String| self.subscriptions[port][hub].consumed;
        graph.hubs[hub].to.iter().map(position).min().expect("a hub has readers")
    }

    /// Items and bytes that some subscription has not received.
    fn waiting(&self, graph: &Graph, hub: &str) -> Level {
        let state = &self.hubs[hub];
        let from = self.received_by_all(graph, hub);
        let bytes = state.items.iter().skip((from - state.base) as usize).map(|i| i.bytes).sum();
        Level { items: state.head - from, bytes }
    }
}

/// Stops a transaction at one step. A transaction has a step before and after
/// each write and one before the final commit; steps are counted from 0.
#[derive(Debug, Clone, Copy)]
pub struct Fault {
    pub step: u32,
    /// End the process instead of returning an error.
    pub abort: bool,
}

#[derive(Default)]
struct Steps {
    fault: Cell<Option<Fault>>,
    count: Cell<u32>,
}

impl Steps {
    fn pass(&self) -> Result<()> {
        let n = self.count.replace(self.count.get() + 1);
        match self.fault.get() {
            Some(f) if f.step == n && f.abort => std::process::abort(),
            Some(f) if f.step == n => Err(StoreError::Injected),
            _ => Ok(()),
        }
    }
}

struct Writer<'a> {
    transaction: Transaction<'a>,
    steps: &'a Steps,
}

impl<'a> Writer<'a> {
    fn begin(db: &'a mut Connection, steps: &'a Steps) -> Result<Self> {
        steps.count.set(0);
        let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Ok(Writer { transaction, steps })
    }

    fn run(&self, sql: &str, parameters: impl Params) -> Result<usize> {
        self.steps.pass()?;
        let changed = self.transaction.prepare_cached(sql)?.execute(parameters)?;
        self.steps.pass()?;
        Ok(changed)
    }

    /// Like [`run`](Self::run), but exactly one row must change.
    fn one(&self, sql: &str, parameters: impl Params) -> Result<()> {
        match self.run(sql, parameters)? {
            1 => Ok(()),
            n => Err(StoreError::Corrupt(format!("{n} rows changed by {sql:?}"))),
        }
    }

    fn commit(self) -> Result<()> {
        self.steps.pass()?;
        self.transaction.commit()?;
        Ok(())
    }
}

fn flush_failed(e: std::io::Error) -> StoreError {
    StoreError::Corrupt(format!("saved data could not be flushed to the device: {e}"))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Flush {
    /// Return only after the data reached the storage device.
    Now,
    /// Leave it to the next flushed transaction.
    Later,
}

pub struct Store {
    db: Connection,
    flush: Flush,
    /// Commits of modules are flushed by `flush` instead of one by one.
    deferred: bool,
    /// A commit or exchange may not have reached the storage device.
    unflushed: bool,
    /// The write-ahead log, for flushing it.
    log: Option<File>,
    /// Key for tokens and references, so that modules cannot make them up.
    secret: [u8; 32],
    graph: Graph,
    plan: Plan,
    limits: Limits,
    cfg: u64,
    configuration: Value,
    mirror: Mirror,
    pacing: pace::Pacing,
    /// Possible moves of each module as the names used for rotation.
    moves: BTreeMap<String, Vec<exchange::Move>>,
    arrivals: HashMap<(String, String), Arc<Arrival>>,
    /// Outputs that accept nothing, because their connections are about to
    /// change. Not stored: a restart ends the attempt.
    sealed: BTreeSet<String>,
    /// From the last successful check until commit or cancellation, queues
    /// must fit both limits and sealed outputs must not publish.
    pending_queue_limits: Option<Limits>,
    steps: Steps,
}

impl Store {
    fn queue_limits(&self) -> &Limits {
        self.pending_queue_limits.as_ref().unwrap_or(&self.limits)
    }

    pub fn graph(&self) -> &Graph {
        &self.graph
    }

    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Version of the instance configuration, starting at 1.
    pub fn cfg(&self) -> u64 {
        self.cfg
    }

    /// The instance configuration as its owner stored it. Opaque to this crate.
    pub fn configuration(&self) -> &Value {
        &self.configuration
    }

    pub fn modules(&self) -> impl Iterator<Item = &str> {
        self.mirror.modules.keys().map(String::as_str)
    }

    fn module(&self, name: &str) -> Result<&Module> {
        self.mirror
            .modules
            .get(name)
            .ok_or_else(|| StoreError::Refused(format!("there is no module {name:?}")))
    }

    pub fn snapshot(&self, module: &str) -> Result<Snapshot> {
        let m = self.module(module)?;
        let ports = &self.graph.ports[module];
        let mut ready: Vec<String> = ports.inputs.clone();
        ready.retain(|p| {
            let sources = self.mirror.subscriptions.get(&format!("{module}.{p}"));
            sources.is_some_and(|s| s.values().any(|x| x.items() > 0))
        });
        ready.sort();
        let full = self.is_full()?;
        let mut writable = Vec::new();
        let mut reply_outputs = Vec::new();
        if !full {
            for output in &ports.outputs {
                let port = format!("{module}.{output}");
                if self.accepts_any(&port) {
                    match self.admission(&port) {
                        private::Admission::Open => writable.push(output.clone()),
                        private::Admission::Reply => reply_outputs.push(output.clone()),
                        private::Admission::Wait => {}
                    }
                }
            }
        }
        writable.sort();
        reply_outputs.sort();
        Ok(Snapshot {
            generation: m.generation,
            version: m.version,
            state: m.state.clone(),
            paused: m.paused,
            ready,
            writable,
            reply_outputs,
        })
    }

    pub fn levels(&self) -> Result<Levels> {
        let m = &self.mirror;
        let mut inputs = BTreeMap::new();
        for (port, sources) in &m.subscriptions {
            for (hub, s) in sources {
                let level = Level { items: s.items(), bytes: s.bytes };
                inputs.insert(format!("{hub}/{port}"), level);
            }
        }
        let output = |o: &Output| Level { items: o.queue.len() as u64, bytes: o.bytes };
        let loops = self.plan.loops.iter().zip(&m.balances).filter_map(|(l, b)| match b {
            pace::Balance::Budget(n) => Some((l.members.clone(), *n)),
            pace::Balance::Pace(_) => None,
        });
        Ok(Levels {
            pending_values: m
                .current
                .iter()
                .filter(|(port, value)| m.outputs.contains_key(*port) && value.due(None).is_some())
                .map(|(port, _)| port.clone())
                .collect(),
            outputs: m.outputs.iter().map(|(p, o)| (p.clone(), output(o))).collect(),
            hubs: m.hubs.keys().map(|h| (h.clone(), m.waiting(&self.graph, h))).collect(),
            positions: m.hubs.iter().map(|(h, s)| (h.clone(), s.head)).collect(),
            inputs,
            loops: loops.collect(),
            paced: self.paced_levels(),
            attachments: Level {
                items: m.attachments.len() as u64,
                bytes: m.attachments.values().map(|a| a.stored).sum(),
            },
            actions: m.actions.iter().map(|(m, q)| (m.clone(), q.len() as u64)).collect(),
            file_bytes: self.used_bytes()?,
        })
    }

    fn used_bytes(&self) -> Result<u64> {
        let number = |sql: &str| -> Result<u64> {
            Ok(self.db.prepare_cached(sql)?.query_row([], |r| r.get::<_, i64>(0))? as u64)
        };
        let pages = number("PRAGMA page_count")? - number("PRAGMA freelist_count")?;
        Ok(pages * number("PRAGMA page_size")?)
    }

    /// Whether the instance has reached its storage limit for new messages.
    pub fn is_full(&self) -> Result<bool> {
        Ok(self.used_bytes()? >= self.limits.store_bytes)
    }

    fn set_flush(&mut self, flush: Flush) -> Result<()> {
        if self.flush != flush {
            let level = if flush == Flush::Now { "FULL" } else { "NORMAL" };
            self.db.pragma_update(None, "synchronous", level)?;
            self.flush = flush;
        }
        Ok(())
    }

    /// Runs `write` in one transaction. The mirror must be changed only after
    /// this returns `Ok`.
    fn transact<T>(
        &mut self,
        flush: Flush,
        write: impl FnOnce(&Writer, &Mirror) -> Result<T>,
    ) -> Result<T> {
        self.set_flush(flush)?;
        let writer = Writer::begin(&mut self.db, &self.steps)?;
        let value = write(&writer, &self.mirror)?;
        writer.commit()?;
        if flush == Flush::Now {
            // The log is written in order, so this flush covered all of it.
            self.unflushed = false;
        }
        Ok(value)
    }

    /// Lets commits of modules return before they are flushed. The caller must
    /// call [`flush`](Self::flush) before it tells anybody about the result of
    /// a commit or of anything that followed it. Several commits then share
    /// one flush, which takes far longer than the commits themselves.
    ///
    /// Every commit is still a transaction of its own. A power failure undoes
    /// the last ones that were not flushed, never one without all later ones.
    pub fn defer_flush(&mut self) {
        self.deferred = true;
    }

    /// Whether something is waiting for [`flush`](Self::flush).
    pub fn is_unflushed(&self) -> bool {
        self.unflushed
    }

    /// Returns when all commits have reached the storage device. After an
    /// error nobody knows which did: the store must not be used any more.
    pub fn flush(&mut self) -> Result<()> {
        if self.unflushed {
            if self.log.is_none() {
                // Opening the file a second time is harmless: SQLite holds its
                // locks on the two other files.
                let path = format!("{}-wal", self.db.path().unwrap_or_default());
                self.log = Some(File::open(&path).map_err(flush_failed)?);
            }
            let log = self.log.as_ref().expect("opened above");
            log.sync_data().map_err(flush_failed)?;
            self.unflushed = false;
        }
        Ok(())
    }

    fn keyed(&self, parts: &[&[u8]]) -> [u8; 16] {
        let mut hash = Sha256::new();
        hash.update(self.secret);
        for part in parts {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part);
        }
        hash.finalize()[..16].try_into().expect("a digest has 32 bytes")
    }

    fn token(&self, hub: &str, port: &str, sequence: u64) -> String {
        hex(&self.keyed(&[b"token", hub.as_bytes(), port.as_bytes(), &sequence.to_be_bytes()]))
    }

    /// Opaque name of the message queued by commit `version` of a module: a
    /// tag, and the version encrypted under it. Only this store can make one,
    /// so a valid reference proves that the module sent that message.
    fn reference(&self, module: &str, version: u64) -> String {
        let identity = &self.mirror.modules[module].identity;
        let tag = self.keyed(&[b"reference", identity.as_bytes(), &version.to_be_bytes()]);
        hex(&tag) + &hex(&(version ^ self.mask(&tag)).to_be_bytes())
    }

    fn mask(&self, tag: &[u8; 16]) -> u64 {
        u64::from_be_bytes(self.keyed(&[b"mask", tag])[..8].try_into().expect("8 bytes"))
    }

    pub fn status(&self, module: &str, reference: &str) -> Result<MessageStatus> {
        self.module(module)?;
        let version = unhex(reference).filter(|b| b.len() == 24).map(|bytes| {
            let (tag, masked) = bytes.split_at(16);
            let tag: [u8; 16] = tag.try_into().expect("16 bytes");
            u64::from_be_bytes(masked.try_into().expect("8 bytes")) ^ self.mask(&tag)
        });
        let Some(version) = version.filter(|v| self.reference(module, *v) == reference) else {
            return Ok(MessageStatus::Unknown);
        };
        let outputs = self.graph.ports[module].outputs.iter();
        let queued = outputs.filter_map(|p| self.mirror.outputs.get(&format!("{module}.{p}")));
        for output in queued {
            if output.queue.iter().any(|(v, _)| *v == version) {
                return Ok(MessageStatus::Queued);
            }
        }
        if self.mirror.expired_through.get(module).is_some_and(|v| version <= *v) {
            return Ok(MessageStatus::Expired);
        }
        Ok(MessageStatus::Published)
    }

    /// The message a module should look at next on one input, or `None`. With
    /// several sources, the one after the last consumed source comes first;
    /// the answer does not change until that message is consumed or an earlier
    /// source in this order receives one.
    pub fn head(&mut self, module: &str, input: &str) -> Result<Option<Arc<Arrival>>> {
        let port = format!("{module}.{input}");
        let Some(sources) = self.mirror.subscriptions.get(&port) else {
            return Ok(None);
        };
        let waiting = |hub: &String| sources[hub].items() > 0;
        let last = self.mirror.last_source.get(&port).map_or("", String::as_str);
        let after = sources.keys().filter(|h| h.as_str() > last && waiting(h));
        let before = sources.keys().filter(|h| h.as_str() <= last && waiting(h));
        let mut candidates = after.chain(before);
        let Some(mut hub) = candidates.next().cloned() else {
            return Ok(None);
        };
        // Before the first peek only, avoid selecting an outside source
        // that cannot release the reserved place. Keep the usual order
        // among eligible sources. An already shown head always wins.
        if sources.len() > 1
            && !self.plan.loop_of_hub.is_empty()
            && !self.mirror.peeked_source.contains_key(&port)
            && let Some(index) = self.graph.ports[module].outputs.iter().find_map(|o| {
                let out = format!("{module}.{o}");
                (self.accepts_any(&out) && self.admission(&out) == private::Admission::Reply)
                    .then(|| self.plan.loop_of_output[&out])
            })
            && self.plan.loop_of_hub.get(&hub) != Some(&index)
            && let Some(inner) = candidates.find(|h| self.plan.loop_of_hub.get(*h) == Some(&index))
        {
            hub = inner.clone();
        }
        self.arrival(&hub, &port).map(Some)
    }

    /// The choice already shown to a module. Reading a candidate with
    /// `head` alone does not make that choice final.
    pub fn peeked_head(&mut self, module: &str, input: &str) -> Result<Option<Arc<Arrival>>> {
        let port = format!("{module}.{input}");
        let Some(hub) = self.mirror.peeked_source.get(&port).cloned() else {
            return Ok(None);
        };
        self.arrival(&hub, &port).map(Some)
    }

    fn arrival(&mut self, hub: &str, port: &str) -> Result<Arc<Arrival>> {
        let key = (hub.to_string(), port.to_string());
        if let Some(known) = self.arrivals.get(&key) {
            return Ok(known.clone());
        }
        let sequence = self.mirror.subscriptions[port][hub].consumed + 1;
        let item = self.mirror.hubs[hub].item(sequence);
        let (sender, body): (String, String) = self
            .db
            .prepare_cached("SELECT port,body FROM message WHERE module = ?1 AND version = ?2")?
            .query_row((&*item.module, item.version as i64), |r| Ok((r.get(0)?, r.get(1)?)))?;
        if dolly_graph::split_address(&sender).0 != &*item.module {
            return Err(StoreError::Corrupt("message output belongs to another module".into()));
        }
        let message = dolly_json::parse(body.as_bytes())
            .map_err(|e| e.to_string())
            .and_then(|v| Message::from_value(v).map_err(|e| e.to_string()))
            .map_err(StoreError::Corrupt)?;
        let arrival = Arc::new(Arrival {
            token: self.token(hub, port, sequence),
            reference: self.reference(&item.module, item.version),
            source: self.source(dolly_graph::split_address(port).0, &sender),
            message,
        });
        self.arrivals.insert(key, arrival.clone());
        Ok(arrival)
    }

    /// Compares the in-memory copy with the file and checks every invariant.
    pub fn audit(&self) -> Result<()> {
        let bad = |m: String| Err(StoreError::Corrupt(m));
        let check: String = self.db.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        if check != "ok" {
            return bad(check);
        }
        let stored = load::mirror(&self.db, &self.graph, &self.plan)?;
        if stored != self.mirror {
            return bad("memory and file differ".into());
        }
        for (name, hub) in &self.graph.hubs {
            let waiting = self.mirror.waiting(&self.graph, name).items;
            if waiting > hub.capacity {
                return bad(format!("hub {name} holds {waiting} of {}", hub.capacity));
            }
        }
        if let Some(problem) = self.queue_obstacles(&self.plan, &self.limits).into_iter().next() {
            return bad(problem);
        }
        Ok(())
    }

    /// Path-independent creation of a new file. `identities` gives each module
    /// of the graph a globally unique identity.
    pub fn create(
        path: &Path,
        graph: &Graph,
        limits: &Limits,
        identities: &BTreeMap<String, String>,
        configuration: &Value,
    ) -> Result<Store> {
        load::create(path, graph, limits, identities, configuration)
    }

    /// Opens an existing file and checks its structure.
    pub fn open(path: &Path) -> Result<Store> {
        load::open(path)
    }

    #[cfg(feature = "fault-injection")]
    pub fn inject(&self, fault: Option<Fault>) {
        self.steps.fault.set(fault);
    }

    /// Steps of the last transaction, for choosing a [`Fault`].
    #[cfg(feature = "fault-injection")]
    pub fn last_steps(&self) -> u32 {
        self.steps.count.get()
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let digit = |b: u8| (b as char).to_digit(16);
    let canonical = text.len().is_multiple_of(2) && !text.bytes().any(|b| b.is_ascii_uppercase());
    canonical.then_some(())?;
    let (pairs, _) = text.as_bytes().as_chunks::<2>();
    pairs.iter().map(|[a, b]| Some((digit(*a)? * 16 + digit(*b)?) as u8)).collect()
}
