#![allow(dead_code)]
use dolly_graph::Graph;
use dolly_store::{Arrival, CHUNK, Commit, Committed, Exchange, Limits, Store, StoreError};
use dolly_wire::{ErrorCode, Message};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// A directory that is removed at the end of the test.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new() -> Scratch {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("dolly-store-{}-{n}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Scratch(dir)
    }
    pub fn file(&self) -> PathBuf {
        self.0.join("store.db")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn graph(v: Value) -> Graph {
    serde_json::from_value(v).unwrap()
}

/// A and B write to hub H, read by C and D. A also writes to J, read by C.
pub fn fixture() -> Graph {
    let text = include_bytes!("../../../../conformance/fixtures/net.json");
    graph(dolly_json::parse(text).unwrap())
}

/// The fixture with a second hub on A.x, so that publishing touches two hubs.
pub fn branching() -> Graph {
    let mut g = serde_json::to_value(fixture()).unwrap();
    g["hubs"]["K"] = json!({"from": ["A.x"], "to": ["C.q"], "capacity": 1});
    graph(g)
}

pub fn identities(g: &Graph) -> BTreeMap<String, String> {
    g.ports.keys().map(|m| (m.clone(), format!("id-of-{m}"))).collect()
}

pub fn small() -> Limits {
    Limits { queue_items: 2, ..Limits::default() }
}

/// A new store in which every module has started once.
pub fn create(dir: &Scratch, g: &Graph, limits: &Limits) -> Store {
    let mut s =
        Store::create(&dir.file(), g, limits, &identities(g), &json!({"made": "here"})).unwrap();
    for m in g.ports.keys() {
        assert_eq!(s.start_generation(m).unwrap(), 1);
    }
    s
}

pub fn message(n: impl Into<Value>) -> Message {
    Message::from_value(json!({"data": {"k": n.into()}})).unwrap()
}

/// The next commit of a module, with its version as the new state.
pub fn next(s: &Store, module: &str) -> Commit {
    let now = s.snapshot(module).unwrap();
    let version = now.version + 1;
    Commit { generation: now.generation, version, state: json!(version), ..Commit::default() }
}

pub fn offer(s: &mut Store, module: &str, port: &str, n: i64) -> Result<Committed, StoreError> {
    let c = Commit { send: Some((port.into(), message(n))), ..next(s, module) };
    s.commit(module, &c)
}

pub fn consume(s: &mut Store, module: &str, port: &str) -> Arc<Arrival> {
    let head = s.head(module, port).unwrap().expect("a waiting message");
    let c = Commit { take: Some(head.token.clone()), ..next(s, module) };
    s.commit(module, &c).unwrap();
    head
}

pub fn step(s: &mut Store, module: &str) -> String {
    let generation = s.snapshot(module).unwrap().generation;
    match s.exchange(module, generation).unwrap() {
        Exchange::Paused => "paused".into(),
        Exchange::Idle => "idle".into(),
        Exchange::Published { port, .. } => format!("T/{port}"),
        Exchange::Updated { port, .. } => format!("V/{port}"),
        Exchange::Received { hub, port, .. } => format!("R/{hub}/{port}"),
    }
}

/// Stores an attachment for a module and returns its handle.
pub fn attach(s: &mut Store, module: &str, contents: &[u8]) -> String {
    let generation = s.snapshot(module).unwrap().generation;
    let handle = s.begin_attachment(module, generation, contents.len() as u64).unwrap();
    for (i, chunk) in contents.chunks(CHUNK as usize).enumerate() {
        s.put_chunk(module, generation, &handle, i as u64 * CHUNK, chunk).unwrap();
    }
    handle
}

/// A message with one attachment.
pub fn with_attachment(handle: &str) -> Message {
    let value = json!({"data": {"k": handle}, "type": {"k": "bytes/1"}});
    Message::from_value(value).unwrap()
}

pub fn read(s: &Store, module: &str, inputs: &[&str], handle: &str) -> Result<Vec<u8>, StoreError> {
    let generation = s.snapshot(module).unwrap().generation;
    let inputs: Vec<String> = inputs.iter().map(|i| i.to_string()).collect();
    let mut all = Vec::new();
    loop {
        let at = all.len() as u64;
        let (part, size) = s.read_attachment(module, generation, &inputs, handle, at, u64::MAX)?;
        all.extend(part);
        if all.len() as u64 >= size {
            return Ok(all);
        }
    }
}

/// Lets every module exchange until nothing moves.
pub fn settle(s: &mut Store) {
    let modules: Vec<String> = s.modules().map(String::from).collect();
    while let Some(m) = modules.iter().find(|m| s.can_exchange(m)) {
        step(s, m);
    }
}

pub fn code<T: std::fmt::Debug>(r: Result<T, StoreError>) -> ErrorCode {
    match r {
        Err(StoreError::Rejected(r)) => r.code,
        other => panic!("expected a rejection, got {other:?}"),
    }
}
