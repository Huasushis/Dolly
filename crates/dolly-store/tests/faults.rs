//! Failure at every single step of every kind of transaction, once as an
//! error and once as the sudden end of the process.

mod common;
use common::*;
use dolly_store::{Change, Commit, Fault, Limits, Operation, Store, StoreError};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

/// One transaction of each kind. Returns the module data that must be equal
/// before and after a failure.
const ACTIONS: [&str; 23] = [
    "set current",
    "publish current",
    "commit",
    "publish",
    "paced publish",
    "settle pacing",
    "receive",
    "peek",
    "consume",
    "pause",
    "confirm restart",
    "reconnect",
    "request",
    "acknowledge",
    "carry out",
    "expire",
    "begin attachment",
    "chunk",
    "release uploads",
    "send attachment",
    "last reader of attachment",
    "delete chunks",
    "generation",
];

/// Brings a new store to the moment before `action`.
fn prepare(dir: &Scratch, action: &str) -> Store {
    if matches!(action, "paced publish" | "settle pacing") {
        let mut g = serde_json::to_value(branching()).unwrap();
        g["ports"]["A"]["in"] = json!(["i"]);
        g["ports"]["C"]["out"] = json!(["o"]);
        g["hubs"]["R"] = json!({"from":["C.o"], "to":["A.i"], "capacity": 2});
        g["feedback"] = json!([{"members":["A","C"],"pace":{"burst":1,"period_ms":10}}]);
        let mut s = create(dir, &graph(g), &small());
        s.set_pacing_time(std::time::Duration::ZERO);
        offer(&mut s, "A", "x", 1).unwrap();
        if action == "settle pacing" {
            assert_eq!(step(&mut s, "A"), "T/A.x");
        }
        return s;
    }
    let mut s = create(dir, &branching(), &small());
    match action {
        "set current" => return s,
        "publish current" => {
            perform(&mut s, "set current").unwrap();
            return s;
        }
        "confirm restart" => {
            let (op, pending) = restart();
            s.control(Some(&op), &Change::Note, pending).unwrap();
            assert_eq!(s.start_generation("A").unwrap(), 2);
            return s;
        }
        "carry out" | "expire" | "acknowledge" => {
            let within = (action != "carry out").then_some(0);
            request(&mut s, within).unwrap();
            return s;
        }
        "chunk" => {
            s.begin_attachment("A", 1, 10).unwrap();
            return s;
        }
        "release uploads" => {
            attach(&mut s, "A", b"unused");
            s.begin_attachment("A", 1, 10).unwrap();
            return s;
        }
        "send attachment" | "generation" => {
            attach(&mut s, "A", b"contents");
            return s;
        }
        "last reader of attachment" | "delete chunks" => {
            attach(&mut s, "B", b"contents");
            send_attachment(&mut s).unwrap();
            settle(&mut s);
            consume(&mut s, "C", "p");
            if action == "delete chunks" {
                consume(&mut s, "D", "p");
            }
            return s;
        }
        _ => {}
    }
    offer(&mut s, "A", "x", 1).unwrap();
    if action != "publish" {
        assert_eq!(step(&mut s, "A"), "T/A.x");
    }
    if action == "peek" {
        settle(&mut s);
    }
    if action == "consume" || action == "reconnect" {
        settle(&mut s);
        consume(&mut s, "D", "p");
        consume(&mut s, "C", "q");
    }
    if action == "reconnect" {
        consume(&mut s, "C", "p");
    }
    s
}

fn restart() -> (Operation, serde_json::Value) {
    let op = Operation { id: "op".into(), request: json!({"module": "A", "gen": 1}) };
    (op, json!({"module": "A", "pending": true, "previousGen": 1}))
}

fn request(s: &mut Store, within: Option<u64>) -> Result<(), StoreError> {
    let (module, action) = ("C".into(), "tidy".into());
    let op = Operation { id: "op".into(), request: json!(1) };
    let change = Change::Request { module, action, values: json!({}), within };
    s.control(Some(&op), &change, json!({})).map(drop)
}

/// A or B sends the attachment that it has stored.
fn send_attachment(s: &mut Store) -> Result<(), StoreError> {
    let module = if s.held_now("A").is_empty() { "B" } else { "A" };
    let handle = s.held_now(module).remove(0);
    let send = Some(("x".into(), with_attachment(&handle)));
    let c = Commit { send, ..next(s, module) };
    s.commit(module, &c).map(drop)
}

fn perform(s: &mut Store, action: &str) -> Result<(), StoreError> {
    match action {
        "set current" => {
            let c = Commit {
                current: [("x".into(), json!(21))].into(),
                send: Some(("x".into(), message(3))),
                ..next(s, "A")
            };
            s.commit("A", &c).map(drop)
        }
        "publish current" => s.exchange("A", 1).map(drop),
        "commit" => offer(s, "A", "x", 2).map(drop),
        "confirm restart" => {
            let (op, pending) = restart();
            let observed = json!({"module": "A", "previousGen": 1, "gen": 2, "phase": "ready"});
            s.finish_operation(&op, &pending, &observed)
        }
        "request" => request(s, None),
        "acknowledge" => {
            let token = s.action("C").unwrap().token.clone();
            s.acknowledge_action("C", &token).map(drop)
        }
        "carry out" => {
            let token = s.action("C").unwrap().token.clone();
            let c = Commit { take: Some(token), ..next(s, "C") };
            s.commit("C", &c).map(drop)
        }
        "expire" => s.expire_actions(&BTreeSet::new()).map(drop),
        "begin attachment" => s.begin_attachment("A", 1, 10).map(drop),
        "chunk" => {
            let handle = s.held_now("A").remove(0);
            s.put_chunk("A", 1, &handle, 0, b"0123456789")
        }
        "release uploads" => s.release_uploads("A", 1),
        "send attachment" => send_attachment(s),
        "last reader of attachment" => {
            let token = s.head("D", "p")?.unwrap().token.clone();
            let c = Commit { take: Some(token), ..next(s, "D") };
            s.commit("D", &c).map(drop)
        }
        "delete chunks" => s.collect_garbage().map(drop),
        "generation" => s.start_generation("A").map(drop),
        "publish" | "paced publish" => s.exchange("A", 1).map(drop),
        "settle pacing" => {
            s.set_pacing_time(std::time::Duration::from_millis(9));
            s.settle_pacing()
        }
        "receive" => s.exchange("C", 1).map(drop),
        "peek" => {
            let head = s.head("C", "q")?.unwrap();
            s.remember_head("C", "q", &head.token)
        }
        // The last reader: removes the delivery and the message, and answers.
        "consume" => {
            let token = s.head("C", "p")?.unwrap().token.clone();
            let send = None;
            let c = Commit { take: Some(token), send, ..next(s, "C") };
            s.commit("C", &c).map(drop)
        }
        "pause" => {
            let op = Operation { id: "op".into(), request: json!({"pause": "all"}) };
            let modules = vec!["A".into(), "B".into()];
            s.control(Some(&op), &Change::Pause { modules, paused: true }, json!({})).map(drop)
        }
        "reconnect" => {
            let mut g = serde_json::to_value(s.graph()).unwrap();
            g["rev"] = json!(2);
            g["ports"].as_object_mut().unwrap().remove("D");
            g["ports"]["E"] = json!({"in": ["p"], "out": []});
            g["hubs"]["H"]["to"] = json!(["C.p", "E.p"]);
            g["hubs"].as_object_mut().unwrap().remove("K");
            let g = graph(g);
            let change = Change::Reconnect {
                base: 1,
                configuration: json!(2),
                limits: Limits::default(),
                identities: identities(&g),
                graph: Box::new(g),
                discard: false,
            };
            s.control(None, &change, json!({})).map(drop)
        }
        _ => unreachable!(),
    }
}

/// Everything observable, read from the file.
fn contents(path: &Path) -> String {
    let db = rusqlite::Connection::open(path).unwrap();
    let mut all = String::new();
    for table in [
        "meta",
        "module",
        "message",
        "outbox",
        "hub",
        "delivery",
        "subscription",
        "last_source",
        "loop",
        "operation",
        "history",
        "action",
        "attachment",
        "chunk",
        "mention",
        "holder",
    ] {
        let mut statement = db.prepare(&format!("SELECT * FROM {table} ORDER BY 1, 2")).unwrap();
        let columns = statement.column_count();
        let mut rows = statement.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            for c in 0..columns {
                all += &format!("{table}|{:?};", row.get::<_, rusqlite::types::Value>(c).unwrap());
            }
        }
    }
    all
}

#[test]
fn the_saved_source_changes_only_when_consumption_commits() {
    let dir = Scratch::new();
    let mut s = prepare(&dir, "peek");
    perform(&mut s, "peek").unwrap();
    let first = s.peeked_head("C", "q").unwrap().unwrap();
    // A repeated peek needs no transaction.
    s.inject(Some(Fault { step: 0, abort: false }));
    s.remember_head("C", "q", &first.token).unwrap();
    let take = Commit { take: Some(first.token.clone()), ..next(&s, "C") };
    for step in 0.. {
        s.inject(Some(Fault { step, abort: false }));
        match s.commit("C", &take) {
            Err(StoreError::Injected) => {
                s.audit().unwrap();
                assert_eq!(s.peeked_head("C", "q").unwrap().as_ref(), Some(&first));
            }
            Ok(_) => break,
            Err(e) => panic!("{e}"),
        }
    }
    s.audit().unwrap();
    assert!(s.peeked_head("C", "q").unwrap().is_none());
}

#[test]
fn a_failed_exchange_does_not_advance_the_stored_turn() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    for port in ["x", "y"] {
        for value in [1, 2] {
            offer(&mut s, "A", port, value).unwrap();
        }
    }
    assert_eq!(step(&mut s, "A"), "T/A.x");
    // Both outputs lead to one hub. Fail just before committing the next turn.
    s.inject(Some(Fault { step: s.last_steps() - 1, abort: false }));
    assert!(matches!(s.exchange("A", 1), Err(StoreError::Injected)));
    s.audit().unwrap();
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    assert_eq!(step(&mut s, "A"), "T/A.y");
    s.audit().unwrap();
}

#[test]
fn abandoned_uploads_can_be_released_again_after_an_interruption() {
    let dir = Scratch::new();
    let mut s = prepare(&dir, "release uploads");
    s.release_uploads("A", 1).unwrap();
    let release_steps = s.last_steps();
    attach(&mut s, "A", b"discard");
    attach(&mut s, "B", b"first");
    attach(&mut s, "B", b"second");
    // A can finish. Fail just before committing both releases for B.
    s.inject(Some(Fault { step: release_steps - 1, abort: false }));
    assert!(matches!(s.release_abandoned_uploads(), Err(StoreError::Injected)));
    s.audit().unwrap();
    assert!(s.held_now("A").is_empty());
    assert_eq!(s.held_now("B").len(), 2);
    drop(s);

    let mut s = Store::open(&dir.file()).unwrap();
    s.release_abandoned_uploads().unwrap();
    assert_eq!(s.levels().unwrap().attachments.items, 0);
    s.inject(Some(Fault { step: 0, abort: false }));
    s.release_abandoned_uploads().unwrap();
    s.release_uploads("B", 1).unwrap();
    s.audit().unwrap();
}

#[test]
fn an_error_at_any_step_changes_nothing() {
    for action in ACTIONS {
        let dir = Scratch::new();
        let mut s = prepare(&dir, action);
        let before = contents(&dir.file());
        let mut step = 0;
        loop {
            s.inject(Some(Fault { step, abort: false }));
            match perform(&mut s, action) {
                Err(StoreError::Injected) => {
                    assert_eq!(contents(&dir.file()), before, "{action} step {step}");
                    s.audit().unwrap_or_else(|e| panic!("{action} step {step}: {e}"));
                }
                Ok(()) => break,
                Err(e) => panic!("{action} step {step}: {e}"),
            }
            step += 1;
        }
        // Every write was interrupted before and after, and so was the commit.
        assert_eq!(step, s.last_steps(), "{action}");
        assert!(step >= 3, "{action}");
        s.inject(None);
        assert_ne!(contents(&dir.file()), before, "{action}");
        s.audit().unwrap();
    }
}

#[test]
fn a_process_that_dies_at_any_step_leaves_one_of_two_states() {
    let exe = std::env::current_exe().unwrap();
    for action in ACTIONS {
        // Reference outcomes without a failure.
        let dir = Scratch::new();
        let mut s = prepare(&dir, action);
        perform(&mut s, action).unwrap();
        let steps = s.last_steps();
        drop(s);

        // Children run side by side, one per step.
        let children: Vec<_> = (0..steps)
            .map(|step| {
                let dir = Scratch::new();
                drop(prepare(&dir, action));
                let before = contents(&dir.file());
                let child = Command::new(&exe)
                    .args(["--exact", "child_process", "--nocapture"])
                    .env("DOLLY_FAULT", format!("{action} {step}"))
                    .env("DOLLY_FAULT_FILE", dir.file())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap();
                (step, dir, before, child)
            })
            .collect();
        for (step, dir, before, mut child) in children {
            use std::os::unix::process::ExitStatusExt;
            let status = child.wait().unwrap();
            assert_eq!(status.signal(), Some(6), "{action} step {step}: {status}");
            let mut s = Store::open(&dir.file()).unwrap();
            s.audit().unwrap();
            assert_eq!(contents(&dir.file()), before, "{action} step {step}");
            perform(&mut s, action).unwrap_or_else(|e| panic!("{action} step {step}: {e}"));
            s.audit().unwrap();
        }
    }
}

/// Body of the child processes above. Does nothing in a normal test run.
#[test]
fn child_process() {
    let Ok(fault) = std::env::var("DOLLY_FAULT") else { return };
    let (action, step) = fault.rsplit_once(' ').unwrap();
    let file = std::env::var("DOLLY_FAULT_FILE").unwrap();
    let mut s = Store::open(Path::new(&file)).unwrap();
    s.inject(Some(Fault { step: step.parse().unwrap(), abort: true }));
    perform(&mut s, action).unwrap();
}

/// A power failure can leave any part of the log after the last flush. Every
/// answered commit survives, and what is left is a state that existed.
#[test]
fn power_loss_undoes_only_the_last_unflushed_steps() {
    let dir = Scratch::new();
    let mut s = create(&dir, &branching(), &small());
    s.defer_flush();
    let wal = |d: &Scratch| PathBuf::from(format!("{}-wal", d.file().display()));
    let log = |d: &Scratch| std::fs::metadata(wal(d)).unwrap().len();
    let mut flushed = (0, log(&dir));
    let mut history = vec![contents(&dir.file())];
    let mut tried = 0;
    for n in 1..=12 {
        offer(&mut s, "A", "x", n).unwrap();
        history.push(contents(&dir.file()));
        // Exchange and consume until nothing is left to do.
        loop {
            let modules: Vec<String> = s.modules().map(String::from).collect();
            if let Some(m) = modules.iter().find(|m| s.can_exchange(m)) {
                step(&mut s, m);
            } else {
                let mut ready = modules.iter().flat_map(|m| {
                    let ports = s.snapshot(m).unwrap().ready;
                    ports.into_iter().map(move |p| (m.clone(), p))
                });
                let Some((module, port)) = ready.next() else { break };
                drop(ready);
                consume(&mut s, &module, &port);
            }
            history.push(contents(&dir.file()));
        }
        if n % 3 == 0 {
            s.flush().unwrap();
            assert!(!s.is_unflushed());
            flushed = (history.len() - 1, log(&dir));
        } else {
            assert!(s.is_unflushed());
        }
        let end = log(&dir);
        for part in 0..=4 {
            let left = flushed.1 + (end - flushed.1) * part / 4;
            let copy = Scratch::new();
            std::fs::copy(dir.file(), copy.file()).unwrap();
            let cut = wal(&copy);
            std::fs::copy(wal(&dir), &cut).unwrap();
            std::fs::File::options().write(true).open(&cut).unwrap().set_len(left).unwrap();
            let recovered = Store::open(&copy.file()).unwrap();
            recovered.audit().unwrap();
            let found = contents(&copy.file());
            let at = history.iter().rposition(|h| *h == found);
            assert!(at.is_some_and(|i| i >= flushed.0), "after commit {n}, {left} of {end} bytes");
            tried += 1;
        }
    }
    assert_eq!(tried, 60);
}
