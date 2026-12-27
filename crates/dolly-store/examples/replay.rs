//! Carries out operations read from standard input, one JSON object per line,
//! and prints the result together with the complete visible state.
//! `conformance/check_store.py` compares the output with the reference model.

use dolly_store::{Commit, Exchange, Limits, Store, StoreError};
use dolly_wire::Message;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufWriter, Write};
use std::path::Path;

fn main() {
    let dir = std::env::args().nth(1).expect("a scratch directory");
    let path = Path::new(&dir).join("replay.db");
    let mut out = BufWriter::new(std::io::stdout().lock());
    let mut store: Option<Store> = None;
    let mut spent = String::from("none yet");
    for line in std::io::stdin().lock().lines() {
        let q = dolly_json::parse(line.expect("readable").as_bytes()).expect("valid JSON");
        let text = |k: &str| q[k].as_str().expect("a string").to_string();
        let result = match q["do"].as_str().expect("an operation") {
            "new" => {
                drop(store.take());
                for suffix in ["", "-wal", "-shm"] {
                    let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
                }
                let graph = serde_json::from_value(q["graph"].clone()).expect("a graph");
                let limits = Limits {
                    queue_items: q["items"].as_u64().expect("a number"),
                    queue_bytes: 1 << 30,
                    hub_bytes: 1 << 40,
                    ..Limits::default()
                };
                let ids: BTreeMap<String, String> =
                    ports(&graph).keys().map(|m| (m.clone(), format!("m-{m}"))).collect();
                let s = Store::create(&path, &graph, &limits, &ids, &Value::Null).expect("created");
                store = Some(s);
                json!("ok")
            }
            "reopen" => {
                drop(store.take());
                store = Some(Store::open(&path).expect("opened"));
                json!("ok")
            }
            "start" => {
                json!(store.as_mut().expect("open").start_generation(&text("m")).expect("started"))
            }
            "pause" => {
                let change = dolly_store::Change::Pause {
                    modules: vec![text("m")],
                    paused: q["on"].as_bool().expect("a flag"),
                };
                store.as_mut().expect("open").control(None, &change, Value::Null).expect("paused");
                json!("ok")
            }
            "exchange" => {
                let g = q["gen"].as_u64().expect("a number");
                match store.as_mut().expect("open").exchange(&text("m"), g) {
                    Ok(Exchange::Paused) => json!("paused"),
                    Ok(Exchange::Idle) => json!("idle"),
                    Ok(Exchange::Published { port, .. }) => json!(format!("T/{port}")),
                    Ok(Exchange::Updated { port, .. }) => json!(format!("V/{port}")),
                    Ok(Exchange::Received { hub, port, .. }) => json!(format!("R/{hub}/{port}")),
                    Err(e) => rejection(e),
                }
            }
            "commit" => {
                let s = store.as_mut().expect("open");
                let m = text("m");
                let take = match q["take"].as_str() {
                    None => None,
                    Some("spent") => Some(spent.clone()),
                    Some(port) => {
                        let head = s.head(&m, port).expect("readable");
                        Some(head.map_or_else(|| "nothing".into(), |h| h.token.clone()))
                    }
                };
                let send = q["send"].as_array().map(|a| {
                    let port = a[0].as_str().expect("a port").to_string();
                    (port, Message::from_value(a[1].clone()).expect("a message"))
                });
                let commit = Commit {
                    generation: q["gen"].as_u64().expect("a number"),
                    version: q["n"].as_u64().expect("a number"),
                    state: q["state"].clone(),
                    take: take.clone(),
                    send,
                    ..Commit::default()
                };
                match s.commit(&m, &commit) {
                    Ok(c) => {
                        if let Some(t) = take {
                            spent = t;
                        }
                        json!(if c.repeated { "duplicate" } else { "ok" })
                    }
                    Err(e) => rejection(e),
                }
            }
            other => panic!("unknown operation {other}"),
        };
        let shown = show(store.as_mut().expect("open"));
        writeln!(out, "{}", json!([result, shown])).expect("writable output");
    }
    if let Some(s) = store {
        s.audit().expect("consistent");
    }
}

fn ports(g: &dolly_graph::Graph) -> &BTreeMap<String, dolly_graph::Ports> {
    &g.ports
}

fn rejection(e: StoreError) -> Value {
    match e {
        StoreError::Rejected(r) => json!(r.code.as_str()),
        other => panic!("{other}"),
    }
}

fn show(s: &mut Store) -> Value {
    let names: Vec<String> = s.modules().map(String::from).collect();
    let mut modules = serde_json::Map::new();
    for name in names {
        let m = s.snapshot(&name).expect("known");
        let inputs = s.graph().ports[&name].inputs.clone();
        let heads: Vec<Value> = inputs
            .iter()
            .map(|i| {
                s.head(&name, i).expect("readable").map_or(Value::Null, |h| h.message.to_value())
            })
            .collect();
        let row =
            json!([m.generation, m.version, &*m.state, m.paused, s.can_exchange(&name), heads]);
        modules.insert(name, row);
    }
    let levels = s.levels().expect("readable");
    let items = |l: &BTreeMap<String, dolly_store::Level>| -> Value {
        l.iter().map(|(k, v)| (k.clone(), json!(v.items))).collect::<serde_json::Map<_, _>>().into()
    };
    json!({
        "modules": modules, "outputs": items(&levels.outputs), "hubs": items(&levels.hubs),
        "inputs": items(&levels.inputs), "loops": levels.loops,
    })
}
