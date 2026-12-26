//! Measures how long a message takes from one saved step to the next.
//!
//! ```text
//! cargo run --release -p dolly-host --example benchmark [-- --full] > result.jsonl
//! ```
//!
//! Each contender is a pair of modules with a hub of its own. All of them share
//! one writer thread and one database, as in an instance. The modules are tasks
//! in this process, so the numbers do not include pipes or module programs.
//!
//! First the capacity is measured by sending as fast as possible. Then messages
//! are sent at 30, 70 and 110 percent of it, in bursts, and to a slow receiver.
//! Results are printed as JSON lines, times in microseconds.

use dolly_graph::{Graph, Hub, Ports};
use dolly_host::engine::{self, Event, EventKind, Handle};
use dolly_store::{Commit, Exchange, Limits, Store};
use dolly_wire::{ErrorCode, Message};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

#[derive(Clone, Copy)]
enum Pattern {
    /// As fast as the queues allow.
    Flood,
    /// Evenly spread, this many messages per second in total.
    Steady(f64),
    /// The same average, but 8 messages at once.
    Burst(f64),
    /// Evenly spread; the receivers pause for 5 ms after each message.
    SlowReceiver(f64),
}

/// Times of one message in nanoseconds: intended, saved, published, received,
/// consumed.
type Times = [u64; 5];

#[derive(Default)]
struct Trace {
    messages: BTreeMap<(String, u64), Times>,
    /// Queued messages of a sender that are not published yet, by version.
    published: BTreeMap<(String, u64), (String, u64)>,
    peak_waiting: i64,
    waiting: i64,
}

fn ports(inputs: &[&str], outputs: &[&str]) -> Ports {
    let list = |p: &[&str]| p.iter().map(|s| s.to_string()).collect();
    Ports { inputs: list(inputs), outputs: list(outputs) }
}

fn graph(pairs: usize) -> Graph {
    let mut graph =
        Graph { rev: 1, ports: BTreeMap::new(), hubs: BTreeMap::new(), feedback: Vec::new() };
    for i in 0..pairs {
        graph.ports.insert(format!("S{i}"), ports(&[], &["out"]));
        graph.ports.insert(format!("R{i}"), ports(&["in"], &[]));
        let hub =
            Hub { from: vec![format!("S{i}.out")], to: vec![format!("R{i}.in")], capacity: 8 };
        graph.hubs.insert(format!("H{i}"), hub);
    }
    graph
}

fn record(trace: &mut Trace, event: Event) {
    match event.kind {
        EventKind::Commit(done) => {
            if let Some((hub, _, sequence)) = done.consumed {
                trace.messages.get_mut(&(hub, sequence)).expect("received before")[4] =
                    event.released;
                trace.waiting -= 1;
            } else if done.staged.is_some() {
                trace.waiting += 1;
                trace.peak_waiting = trace.peak_waiting.max(trace.waiting);
            }
        }
        EventKind::Exchange(Exchange::Published { version, hubs, .. }) => {
            let (hub, sequence) = hubs.into_iter().next().expect("connected");
            trace.messages.entry((hub.clone(), sequence)).or_default()[2] = event.released;
            trace.published.insert((event.module, version), (hub, sequence));
        }
        EventKind::Exchange(Exchange::Received { hub, sequence, .. }) => {
            trace.messages.get_mut(&(hub, sequence)).expect("published before")[3] = event.released;
        }
        _ => {}
    }
}

struct Module {
    engine: Handle,
    name: String,
    generation: u64,
    version: u64,
}

impl Module {
    async fn new(engine: &Handle, name: String) -> Module {
        let n = name.clone();
        let generation = engine.call(move |e| e.start_generation(&n)).await.unwrap().unwrap();
        Module { engine: engine.clone(), name, generation, version: 0 }
    }

    /// Commits, waiting for room if necessary. Returns the time of the answer.
    async fn commit(&mut self, take: Option<String>, send: Option<(String, Message)>) -> u64 {
        let seat = self.engine.seat(&self.name).clone();
        loop {
            let commit = Commit {
                generation: self.generation,
                version: self.version + 1,
                state: json!(self.version),
                take: take.clone(),
                send: send.clone(),
                ..Commit::default()
            };
            match self.engine.commit(&self.name, commit).await {
                Ok(_) => {
                    self.version += 1;
                    return self.engine.origin.elapsed().as_nanos() as u64;
                }
                Err(r) if r.code == ErrorCode::WouldBlock => {
                    let mut view = seat.view.subscribe();
                    let room = view.wait_for(|v| !v.writable.is_empty());
                    room.await.expect("the engine runs");
                }
                Err(r) => panic!("{r}"),
            }
        }
    }
}

/// Pseudo-random numbers in 0..1 for a given seed.
struct Random(u64);

impl Random {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

async fn sender(
    mut module: Module,
    pattern: Pattern,
    pairs: usize,
    message: Message,
    until: Instant,
    seed: u64,
) -> Vec<(u64, u64)> {
    let mut random = Random(seed | 1);
    let mut intended = Vec::new();
    let (rate, at_once) = match pattern {
        Pattern::Flood => (f64::INFINITY, 1),
        Pattern::Steady(r) | Pattern::SlowReceiver(r) => (r, 1),
        Pattern::Burst(r) => (r, 8),
    };
    let gap = pairs as f64 * f64::from(at_once) / rate;
    // Senders start at different moments of the first interval.
    let mut next = Instant::now() + Duration::from_secs_f64(gap * random.next());
    while next.max(Instant::now()) < until {
        tokio::time::sleep_until(next.into()).await;
        for _ in 0..at_once {
            if Instant::now() >= until {
                break;
            }
            // Measured from the moment the message should have been sent, so
            // that time spent waiting for room counts.
            let planned = if rate.is_finite() { next } else { Instant::now() };
            let at = planned.duration_since(module.engine.origin).as_nanos() as u64;
            let saved = module.commit(None, Some(("out".into(), message.clone()))).await;
            intended.push((at, saved));
        }
        next += Duration::from_secs_f64(gap * (0.9 + 0.2 * random.next()));
    }
    intended
}

async fn receiver(mut module: Module, pause: Duration) {
    let seat = module.engine.seat(&module.name).clone();
    let mut view = seat.view.subscribe();
    loop {
        let head = match view.wait_for(|v| !v.heads.is_empty()).await {
            Ok(v) => v.heads["in"].token.clone(),
            Err(_) => return,
        };
        if !pause.is_zero() {
            tokio::time::sleep(pause).await;
        }
        module.commit(Some(head), None).await;
    }
}

struct Measured {
    line: Value,
    per_second: f64,
}

/// Forgets the peak memory of earlier runs.
fn reset_peak_memory() {
    let _ = std::fs::write("/proc/self/clear_refs", "5");
}

/// Peak memory in MiB since the last reset.
fn peak_memory() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find_map(|l| l.strip_prefix("VmHWM:"))?;
    line.trim().trim_end_matches(" kB").parse::<u64>().ok().map(|kb| kb / 1024)
}

fn machine() -> Value {
    let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default().trim().to_string();
    let cpu = read("/proc/cpuinfo");
    let model = cpu.lines().find_map(|l| l.strip_prefix("model name")).unwrap_or_default();
    json!({
        "version": env!("CARGO_PKG_VERSION"), "kernel": read("/proc/sys/kernel/osrelease"),
        "processor": model.trim_start_matches([' ', '\t', ':']),
        "processors": std::thread::available_parallelism().map_or(0, usize::from),
    })
}

/// Processor time of this process in seconds, and bytes it wrote.
fn usage() -> (f64, u64) {
    let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
    let stat = read("/proc/self/stat");
    let fields: Vec<&str> = stat.rsplit_once(')').map_or("", |s| s.1).split_whitespace().collect();
    let ticks = |i: usize| fields.get(i).and_then(|f| f.parse::<f64>().ok()).unwrap_or(0.0);
    let io = read("/proc/self/io");
    let written = io.lines().find_map(|l| l.strip_prefix("write_bytes: "));
    ((ticks(11) + ticks(12)) / 100.0, written.and_then(|w| w.parse().ok()).unwrap_or(0))
}

fn run(pairs: usize, bytes: usize, pattern: Pattern, seconds: f64, seed: u64) -> Measured {
    let directory = tempfile::Builder::new().tempdir_in("target").unwrap();
    let graph = graph(pairs);
    let identities = graph.ports.keys().map(|n| (n.clone(), format!("m{n}"))).collect();
    let limits = Limits {
        queue_bytes: 4 << 20,
        hub_bytes: 8 << 20,
        store_bytes: 4 << 30,
        ..Limits::default()
    };
    let database = directory.path().join("local.db");
    let store = Store::create(&database, &graph, &limits, &identities, &Value::Null).unwrap();
    let trace = Arc::new(Mutex::new(Trace::default()));
    let observer = trace.clone();
    let (engine, finished) =
        engine::start(store, Some(Box::new(move |e| record(&mut observer.lock().unwrap(), e))))
            .unwrap();
    let text = "x".repeat(bytes.saturating_sub(r#"{"data":{"k":""}}"#.len()));
    let message = Message::from_value(json!({"data": {"k": text}})).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    reset_peak_memory();
    let (counters, drained, before, started) = runtime.block_on(async {
        // Starting a module is flushed by itself. Do not measure that.
        let mut modules = Vec::new();
        for i in 0..pairs {
            let receiver = Module::new(&engine, format!("R{i}")).await;
            modules.push((Module::new(&engine, format!("S{i}")).await, receiver));
        }
        let earlier = engine.call(|e| e.counters().clone()).await.unwrap();
        let before = usage();
        let started = Instant::now();
        let mut receivers = JoinSet::new();
        let pause = match pattern {
            Pattern::SlowReceiver(_) => Duration::from_millis(5),
            _ => Duration::ZERO,
        };
        let until = Instant::now() + Duration::from_secs_f64(seconds);
        let mut senders = JoinSet::new();
        for (i, (module, other)) in modules.into_iter().enumerate() {
            receivers.spawn(receiver(other, pause));
            let message = message.clone();
            senders.spawn(async move {
                (i, sender(module, pattern, pairs, message, until, seed * 1000 + i as u64).await)
            });
        }
        while let Some(done) = senders.join_next().await {
            let (i, intended) = done.unwrap();
            let mut trace = trace.lock().unwrap();
            for (k, (planned, saved)) in intended.into_iter().enumerate() {
                let times = trace.messages.entry((format!("H{i}"), k as u64 + 1)).or_default();
                (times[0], times[1]) = (planned, saved);
            }
        }
        let sending = started.elapsed();
        loop {
            let left = trace.lock().unwrap().messages.values().filter(|t| t[4] == 0).count();
            if left == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let drained = started.elapsed().saturating_sub(sending);
        let mut counters = engine.call(|e| e.counters().clone()).await.unwrap();
        counters.flushes -= earlier.flushes;
        counters.flushing_micros -= earlier.flushing_micros;
        (counters, drained, before, started)
    });
    let elapsed = started.elapsed().as_secs_f64();
    let after = usage();
    engine.stop();
    runtime.block_on(finished).unwrap().unwrap().audit().unwrap();

    let trace = trace.lock().unwrap();
    let stage = |from: usize, to: usize| {
        let mut all: Vec<u64> =
            trace.messages.values().map(|t| t[to].saturating_sub(t[from]) / 1000).collect();
        all.sort_unstable();
        let at = |p: f64| all.get(((all.len() as f64 * p) as usize).min(all.len() - 1)).copied();
        json!({"p50": at(0.50), "p95": at(0.95), "p99": at(0.99), "max": all.last()})
    };
    let messages = trace.messages.len();
    let per_second = messages as f64 / elapsed;
    let line = json!({
        "messages": messages, "perSecond": per_second.round(), "seconds": (elapsed * 100.0).round() / 100.0,
        "queueToSave": stage(0, 1), "saveToPublish": stage(1, 2), "publishToReceive": stage(2, 3),
        "receiveToConsume": stage(3, 4), "total": stage(0, 4),
        "peakWaiting": trace.peak_waiting, "drainMs": drained.as_millis() as u64,
        "cpuPercent": ((after.0 - before.0) / elapsed * 100.0).round(),
        "writtenPerMessage": (after.1 - before.1) / messages.max(1) as u64,
        "peakMemoryMiB": peak_memory(), "idleGrants": counters.idle, "missed": counters.missed, "failed": counters.failed,
        "longestStepMs": counters.longest_step_ms, "longestFlushMs": counters.longest_flush_ms,
        "longestWaitMs": counters.longest_wait_ms,
        "meanFlushMs": (counters.flushing_micros as f64 / counters.flushes.max(1) as f64 / 10.0).round() / 100.0,
        "commitsPerFlush": (counters.commits as f64 / counters.flushes.max(1) as f64 * 10.0).round() / 10.0,
    });
    Measured { line, per_second }
}

fn main() {
    let full = std::env::args().any(|a| a == "--full");
    let (seconds, seeds) = if full { (1.0, 5) } else { (0.8, 1) };
    println!("{}", machine());
    for pairs in [1, 8, 64] {
        for bytes in [64, 4096, 131_072] {
            let print = |pattern: &str, seed: u64, measured: &Measured| {
                let mut line =
                    json!({"pairs": pairs, "bytes": bytes, "pattern": pattern, "seed": seed});
                let more = measured.line.as_object().unwrap().clone();
                line.as_object_mut().unwrap().extend(more);
                println!("{line}");
            };
            // The speed of storage changes over time, so the capacity is
            // measured again in every round, and the rates follow it.
            for seed in 1..=seeds {
                let flood = run(pairs, bytes, Pattern::Flood, seconds, seed);
                print("flood", seed, &flood);
                let capacity = flood.per_second;
                let slow = (pairs as f64 * 250.0).min(capacity * 0.7);
                let mut patterns = vec![
                    ("steady 70%", Pattern::Steady(capacity * 0.7)),
                    ("burst 30%", Pattern::Burst(capacity * 0.3)),
                    ("slow receiver", Pattern::SlowReceiver(slow)),
                ];
                if full {
                    patterns.insert(0, ("steady 30%", Pattern::Steady(capacity * 0.3)));
                    patterns.push(("steady 110%", Pattern::Steady(capacity * 1.1)));
                }
                for (name, pattern) in patterns {
                    print(name, seed, &run(pairs, bytes, pattern, seconds, seed));
                }
            }
        }
    }
}
