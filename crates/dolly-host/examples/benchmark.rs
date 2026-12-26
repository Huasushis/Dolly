//! Measures how long a message takes from one saved step to the next.
//!
//! ```text
//! cargo run --release -p dolly-host --example benchmark [-- --full|--sample] > result.jsonl
//! ```
//!
//! Each contender is a pair of modules with a hub of its own. All of them share
//! one writer thread and one database, as in an instance. The modules are tasks
//! in this process, so the numbers do not include pipes or module programs.
//!
//! First the capacity is measured by sending as fast as possible. Then messages
//! are sent evenly, in bursts and to slow receivers. The full run measures
//! each pattern at 30, 70 and 110 percent of capacity.
//! Results are printed as JSON lines, times in microseconds.

use dolly_graph::{Graph, Hub, Ports};
use dolly_host::engine::{self, Event, EventKind, Handle};
use dolly_store::{Commit, Exchange, Limits, Store};
use dolly_wire::{ErrorCode, Message};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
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

impl Pattern {
    fn rate(self) -> Option<f64> {
        match self {
            Self::Flood => None,
            Self::Steady(rate) | Self::Burst(rate) | Self::SlowReceiver(rate) => Some(rate),
        }
    }
}

fn patterns(full: bool, pairs: usize, capacity: f64) -> Vec<(String, Pattern)> {
    if !full {
        let slow = (pairs as f64 * 250.0).min(capacity * 0.7);
        return vec![
            ("steady 70%".into(), Pattern::Steady(capacity * 0.7)),
            ("burst 30%".into(), Pattern::Burst(capacity * 0.3)),
            ("slow receiver".into(), Pattern::SlowReceiver(slow)),
        ];
    }
    let mut rows = Vec::new();
    for percent in [30, 70, 110] {
        let rate = capacity * f64::from(percent) / 100.0;
        rows.push((format!("steady {percent}%"), Pattern::Steady(rate)));
        rows.push((format!("burst {percent}%"), Pattern::Burst(rate)));
        rows.push((format!("slow receiver {percent}%"), Pattern::SlowReceiver(rate)));
    }
    rows
}

// The trace keeps one record per message. Fail explicitly rather than changing
// an offered rate or emitting results for an incomplete run.
const MAX_MESSAGES: usize = 100_000;

#[derive(Clone, Copy)]
struct Schedule {
    start: Instant,
    window: Duration,
    pattern: Pattern,
    planned: Option<usize>,
}

impl Schedule {
    fn new(start: Instant, seconds: f64, pattern: Pattern) -> Self {
        let planned = pattern.rate().map(|rate| {
            assert!(rate.is_finite() && rate > 0.0, "invalid target rate");
            let count = (rate * seconds).round().max(1.0) as usize;
            assert!(count <= MAX_MESSAGES, "planned more than {MAX_MESSAGES} messages");
            count
        });
        Self { start, window: Duration::from_secs_f64(seconds), pattern, planned }
    }

    // The index is global across senders. Offer eight messages together in a
    // burst, even if there are many senders or the last burst is shorter.
    fn intended(self, index: usize) -> Option<Instant> {
        let Some(count) = self.planned else {
            let now = Instant::now();
            return (now < self.start + self.window).then_some(now);
        };
        if index >= count {
            return None;
        }
        let slot = if matches!(self.pattern, Pattern::Burst(_)) { index / 8 * 8 } else { index };
        Some(self.start + Duration::from_secs_f64(slot as f64 / self.pattern.rate().unwrap()))
    }
}

/// Times of one message in nanoseconds: intended, saved, published, received,
/// consumed.
#[derive(Default)]
struct Delivery {
    times: [u64; 5],
    published: u64,
    received: u64,
    consumed: u64,
}

#[derive(Default)]
struct Trace {
    messages: BTreeMap<(String, u64), Delivery>,
    sent: usize,
    staged: usize,
    would_block: u64,
    peak_waiting: i64,
    waiting: i64,
}

impl Trace {
    /// Each sender has exactly one hub and commits only messages. The nth
    /// successful send must therefore be publication n on its own hub.
    fn verify(&self) -> usize {
        assert!(self.sent > 0, "no messages sent");
        assert_eq!(self.messages.len(), self.sent, "unexpected message identifiers");
        for (id, message) in &self.messages {
            let counts = (message.published, message.received, message.consumed);
            assert_eq!(counts, (1, 1, 1), "{id:?}: published, received, consumed");
        }
        assert_eq!(self.waiting, 0, "messages still waiting");
        self.sent
    }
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
                assert_eq!(event.module.strip_prefix('R'), hub.strip_prefix('H'));
                let message = trace.messages.get_mut(&(hub, sequence)).expect("received before");
                message.consumed += 1;
                message.times[4] = event.released;
                trace.waiting -= 1;
            } else if done.staged.is_some() {
                trace.staged += 1;
                assert!(trace.staged <= MAX_MESSAGES, "trace exceeds {MAX_MESSAGES} messages");
                trace.waiting += 1;
                trace.peak_waiting = trace.peak_waiting.max(trace.waiting);
            }
        }
        EventKind::Rejected(ErrorCode::WouldBlock) => trace.would_block += 1,
        EventKind::Exchange(Exchange::Published { version, hubs, .. }) => {
            assert_eq!(hubs.len(), 1);
            let (hub, sequence) = hubs.into_iter().next().expect("connected");
            assert_eq!(event.module.strip_prefix('S'), hub.strip_prefix('H'));
            assert_eq!(version, sequence, "sender version and hub sequence differ");
            let message = trace.messages.entry((hub, sequence)).or_default();
            message.published += 1;
            message.times[2] = event.released;
        }
        EventKind::Exchange(Exchange::Received { hub, sequence, .. }) => {
            assert_eq!(event.module.strip_prefix('R'), hub.strip_prefix('H'));
            let message = trace.messages.get_mut(&(hub, sequence)).expect("published before");
            message.received += 1;
            message.times[3] = event.released;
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

async fn sender(
    mut module: Module,
    schedule: Schedule,
    pairs: usize,
    message: Message,
    mut index: usize,
) -> Vec<(u64, u64)> {
    let mut intended = Vec::new();
    while let Some(planned) = schedule.intended(index) {
        if planned > Instant::now() {
            tokio::time::sleep_until(planned.into()).await;
        }
        // Keep the original timestamp when the queue is full. A slow receiver
        // delays subsequent sends but cannot remove them from the sample.
        let at = planned.duration_since(module.engine.origin).as_nanos() as u64;
        let saved = module.commit(None, Some(("out".into(), message.clone()))).await;
        intended.push((at, saved));
        index += pairs;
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

/// Read configured thresholds once. They cannot show whether the processor
/// throttled during the run. Ignore disabled and implausible sentinel values.
fn temperature_limits(root: &Path) -> Option<BTreeMap<String, i32>> {
    let mut limits = BTreeMap::new();
    for (class, prefix, name) in [("hwmon", "hwmon", "name"), ("thermal", "thermal_zone", "type")] {
        let Ok(devices) = std::fs::read_dir(root.join(class)) else { continue };
        for device in devices.flatten() {
            let id = device.file_name().to_string_lossy().into_owned();
            if !id.starts_with(prefix) {
                continue;
            }
            let Ok(files) = std::fs::read_dir(device.path()) else { continue };
            let model = std::fs::read_to_string(device.path().join(name)).unwrap_or_default();
            for file in files.flatten() {
                let key = file.file_name().to_string_lossy().into_owned();
                let limit = match class {
                    "hwmon" => {
                        key.starts_with("temp") && (key.ends_with("_max") || key.ends_with("_crit"))
                    }
                    _ => key.starts_with("trip_point_") && key.ends_with("_temp"),
                };
                if !limit {
                    continue;
                }
                let Ok(value) = std::fs::read_to_string(file.path()) else { continue };
                let Ok(value) = value.trim().parse::<i32>() else { continue };
                if (1..=200_000).contains(&value) {
                    limits.insert(format!("{class}/{id} ({})/{key}", model.trim()), value);
                }
            }
        }
    }
    (!limits.is_empty()).then_some(limits)
}

fn machine(mode: &str) -> Value {
    let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default().trim().to_string();
    let cpu = read("/proc/cpuinfo");
    let model = cpu.lines().find_map(|l| l.strip_prefix("model name")).unwrap_or_default();
    json!({
        "mode": mode,
        "temperatureLimitsMilliCelsius": temperature_limits(Path::new("/sys/class")),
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
    measure(directory.path(), pairs, bytes, pattern, seconds, seed)
}

fn measure(
    directory: &Path,
    pairs: usize,
    bytes: usize,
    pattern: Pattern,
    seconds: f64,
    seed: u64,
) -> Measured {
    let graph = graph(pairs);
    let identities = graph.ports.keys().map(|n| (n.clone(), format!("m{n}"))).collect();
    let limits = Limits {
        queue_bytes: 4 << 20,
        hub_bytes: 8 << 20,
        store_bytes: 4 << 30,
        ..Limits::default()
    };
    let database = directory.join("local.db");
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
    let (counters, drained, before, schedule, by_hub) = runtime.block_on(async {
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
        let schedule = Schedule::new(started, seconds, pattern);
        let until = started + schedule.window;
        let deadline = until + Duration::from_secs(60);
        let mut by_hub = BTreeMap::new();
        let mut senders = JoinSet::new();
        for (i, (module, other)) in modules.into_iter().enumerate() {
            receivers.spawn(receiver(other, pause));
            let message = message.clone();
            // Rotate which sender takes the first slot between rounds.
            let first = (i + seed as usize - 1) % pairs;
            senders
                .spawn(async move { (i, sender(module, schedule, pairs, message, first).await) });
        }
        while let Some(done) = tokio::time::timeout_at(deadline.into(), senders.join_next())
            .await
            .expect("senders did not finish within the time limit")
        {
            let (i, intended) = done.unwrap();
            let mut trace = trace.lock().unwrap();
            trace.sent += intended.len();
            by_hub.insert(format!("H{i}"), intended.len());
            for (k, (planned, saved)) in intended.into_iter().enumerate() {
                let sent = trace.messages.entry((format!("H{i}"), k as u64 + 1)).or_default();
                (sent.times[0], sent.times[1]) = (planned, saved);
            }
        }
        // A short final burst may finish early. Include the whole offered
        // window in throughput and measure drain after the last sender.
        if Instant::now() < until {
            tokio::time::sleep_until(until.into()).await;
        }
        let sending = started.elapsed();
        loop {
            let left = trace.lock().unwrap().messages.values().filter(|m| m.consumed == 0).count();
            if left == 0 {
                break;
            }
            assert!(Instant::now() < deadline, "{left} messages never consumed");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let drained = started.elapsed().saturating_sub(sending);
        let mut counters = engine.call(|e| e.counters().clone()).await.unwrap();
        counters.flushes -= earlier.flushes;
        counters.flushing_micros -= earlier.flushing_micros;
        (counters, drained, before, schedule, by_hub)
    });
    let elapsed = schedule.start.elapsed().as_secs_f64();
    let after = usage();
    engine.stop();
    runtime.block_on(finished).unwrap().unwrap().audit().unwrap();

    let trace = trace.lock().unwrap();
    let verified = trace.verify();
    if let Some(planned) = schedule.planned {
        assert_eq!(verified, planned, "did not finish the offered load");
    }
    let stage = |from: usize, to: usize| {
        let mut all: Vec<u64> = trace
            .messages
            .values()
            .map(|m| m.times[to].saturating_sub(m.times[from]) / 1000)
            .collect();
        all.sort_unstable();
        let at = |p: f64| all.get(((all.len() as f64 * p) as usize).min(all.len() - 1)).copied();
        json!({"p50": at(0.50), "p95": at(0.95), "p99": at(0.99), "max": all.last()})
    };
    let messages = trace.messages.len();
    let per_second = messages as f64 / elapsed;
    let line = json!({
        "targetPerSecond": pattern.rate(), "plannedMessages": schedule.planned,
        "wouldBlock": trace.would_block, "verifiedDeliveriesByHub": by_hub,
        "messages": messages, "verifiedDeliveries": verified, "perSecond": per_second.round(), "seconds": (elapsed * 100.0).round() / 100.0,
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

fn rounds(mode: &str) -> Vec<(usize, usize, u64)> {
    if mode == "sample" {
        return vec![(1, 64, 1)];
    }
    let mut rounds = Vec::new();
    for pairs in [1, 8, 64] {
        for bytes in [64, 4096, 131_072] {
            for seed in 1..=if mode == "full" { 5 } else { 1 } {
                rounds.push((pairs, bytes, seed));
            }
        }
    }
    rounds
}

fn main() {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let mode = match args.as_slice() {
        [] => "short",
        [arg] if arg == "--full" => "full",
        [arg] if arg == "--sample" => "sample",
        _ => panic!("expected --full, --sample or no arguments"),
    };
    let seconds = if mode == "short" { 0.8 } else { 1.0 };
    println!("{}", machine(mode));
    for (pairs, bytes, seed) in rounds(mode) {
        let print = |pattern: &str, measured: &Measured| {
            let mut line =
                json!({"pairs": pairs, "bytes": bytes, "pattern": pattern, "seed": seed});
            let more = measured.line.as_object().unwrap().clone();
            line.as_object_mut().unwrap().extend(more);
            println!("{line}");
        };
        // The speed of storage changes over time, so the capacity is
        // measured again in every round, and the rates follow it.
        let flood = run(pairs, bytes, Pattern::Flood, seconds, seed);
        print("flood", &flood);
        for (name, pattern) in patterns(mode != "short", pairs, flood.per_second) {
            print(&name, &run(pairs, bytes, pattern, seconds, seed));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_matrix_uses_every_rate_for_each_workload_and_seed() {
        let mut cases = std::collections::BTreeSet::new();
        for (pairs, bytes, seed) in rounds("full") {
            assert!(cases.insert((pairs, bytes, seed, "flood".to_string())));
            for (name, pattern) in patterns(true, pairs, 1000.0) {
                let label = match pattern {
                    Pattern::Flood => panic!("calibration repeated"),
                    Pattern::Steady(_) => "steady",
                    Pattern::Burst(_) => "burst",
                    Pattern::SlowReceiver(_) => "slow receiver",
                };
                let rate = pattern.rate().unwrap();
                assert!([300.0, 700.0, 1100.0].contains(&rate));
                assert_eq!(name, format!("{label} {}%", rate / 10.0));
                assert!(cases.insert((pairs, bytes, seed, name)));
            }
        }
        assert_eq!(cases.len(), 450);
        for pairs in [1, 8, 64] {
            for bytes in [64, 4096, 131_072] {
                for seed in 1..=5 {
                    for pattern in ["steady", "burst", "slow receiver"] {
                        for percent in [30, 70, 110] {
                            assert!(cases.contains(&(
                                pairs,
                                bytes,
                                seed,
                                format!("{pattern} {percent}%")
                            )));
                        }
                    }
                }
            }
        }
        assert_eq!(rounds("sample"), [(1, 64, 1)]);
        assert_eq!(rounds("short").len(), 9);
        let short = patterns(false, 1, 1000.0);
        assert_eq!(short.len(), 3);
        assert!(matches!(short[2].1, Pattern::SlowReceiver(250.0)));
    }

    #[test]
    fn burst_changes_timing_without_adding_or_losing_messages() {
        let start = Instant::now();
        let burst = Schedule::new(start, 1.0, Pattern::Burst(10.0));
        let steady = Schedule::new(start, 1.0, Pattern::Steady(10.0));
        for index in 0..10 {
            let slot = if index < 8 { 0 } else { 8 };
            assert_eq!(burst.intended(index), steady.intended(slot));
        }
        assert_eq!(burst.intended(9), Some(start + Duration::from_millis(800)));
        assert_eq!(burst.intended(10), None);
        assert_eq!(steady.intended(10), None);
    }

    #[test]
    #[should_panic(expected = "planned more than")]
    fn excessive_load_fails_instead_of_changing_the_rate() {
        Schedule::new(Instant::now(), 1.0, Pattern::Steady((MAX_MESSAGES + 1) as f64));
    }

    #[test]
    fn a_partial_burst_rotates_between_two_hubs() {
        let directory = tempfile::tempdir().unwrap();
        let result = measure(directory.path(), 2, 64, Pattern::Burst(90.0), 0.1, 2);
        assert_eq!(result.line["targetPerSecond"], 90.0);
        assert_eq!(result.line["plannedMessages"], 9);
        assert_eq!(result.line["verifiedDeliveries"], 9);
        assert_eq!(result.line["verifiedDeliveriesByHub"], json!({"H0": 4, "H1": 5}));
    }

    #[test]
    fn temperature_limits_exclude_readings_and_disabled_thresholds() {
        let root = tempfile::tempdir().unwrap();
        let device = root.path().join("hwmon/hwmon0");
        let zone = root.path().join("thermal/thermal_zone4");
        assert_eq!(temperature_limits(root.path()), None);
        std::fs::create_dir_all(&device).unwrap();
        std::fs::create_dir_all(&zone).unwrap();
        std::fs::write(device.join("name"), "sensor").unwrap();
        std::fs::write(device.join("temp1_input"), "36000").unwrap();
        std::fs::write(device.join("temp2_max"), "0").unwrap();
        std::fs::write(device.join("temp2_crit"), "65261850").unwrap();
        std::fs::write(zone.join("type"), "package").unwrap();
        std::fs::write(zone.join("trip_point_0_temp"), "-274000").unwrap();
        std::fs::write(zone.join("trip_point_1_temp"), "unknown").unwrap();
        assert_eq!(temperature_limits(root.path()), None);
        std::fs::write(device.join("temp1_crit"), "105000\n").unwrap();
        std::fs::write(zone.join("trip_point_2_temp"), "85000").unwrap();
        let limits = temperature_limits(root.path()).unwrap();
        assert_eq!(limits.len(), 2);
        assert_eq!(limits["hwmon/hwmon0 (sensor)/temp1_crit"], 105000);
        assert_eq!(limits["thermal/thermal_zone4 (package)/trip_point_2_temp"], 85000);
    }

    #[test]
    fn one_pair_reports_verified_messages() {
        let directory = tempfile::tempdir().unwrap();
        let result = measure(directory.path(), 1, 64, Pattern::Flood, 0.2, 1);
        let messages = result.line["messages"].as_u64().unwrap();
        assert!(messages > 0);
        assert_eq!(result.line["verifiedDeliveries"], messages);
    }

    fn example() -> Trace {
        let mut trace = Trace { sent: 2, ..Trace::default() };
        for sequence in 1..=2 {
            trace.messages.insert(
                ("H0".into(), sequence),
                Delivery { published: 1, received: 1, consumed: 1, ..Delivery::default() },
            );
        }
        trace
    }

    #[test]
    fn checks_each_sequence_even_if_the_total_is_correct() {
        let mut trace = example();
        assert_eq!(trace.verify(), 2);
        for (message, count) in trace.messages.values_mut().zip([2, 0]) {
            message.consumed = count;
        }
        assert!(std::panic::catch_unwind(|| trace.verify()).is_err());
    }

    #[test]
    #[should_panic(expected = "unexpected message identifiers")]
    fn a_missing_message_prevents_a_result() {
        let mut trace = example();
        trace.messages.pop_last();
        trace.verify();
    }
}
