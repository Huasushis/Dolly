//! The writer must wake itself, even when nobody asks for status or polls.
use dolly_graph::Graph;
use dolly_host::engine::{self, Event, EventKind};
use dolly_store::{Change, Commit, Exchange, Limits, Store};
use dolly_wire::Message;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::sync::mpsc;

fn pair(dir: &tempfile::TempDir, period: u64, depth: u64) -> Store {
    let g: Graph = serde_json::from_value(json!({
        "rev":1,"ports":{"A":{"in":["i"],"out":["o"]},"B":{"in":["i"],"out":["o"]}},
        "hubs":{"H":{"from":["A.o"],"to":["B.i"],"capacity":depth},
                "G":{"from":["B.o"],"to":["A.i"],"capacity":depth}},
        "feedback":[{"members":["B","A"],"pace":{"burst":1,"period_ms":period}}]
    }))
    .unwrap();
    let ids = BTreeMap::from([("A".into(), "a".into()), ("B".into(), "b".into())]);
    let limits = Limits { queue_items: depth, ..Default::default() };
    let mut store =
        Store::create(&dir.path().join("queue.db"), &g, &limits, &ids, &Value::Null).unwrap();
    for module in ["A", "B"] {
        store.start_generation(module).unwrap();
    }
    store
}

fn send(version: u64) -> Commit {
    let body = Message::from_value(json!({"data":{"n":version}})).unwrap();
    Commit { generation: 1, version, send: Some(("o".into(), body)), ..Default::default() }
}

async fn publication(rx: &mut mpsc::UnboundedReceiver<Event>) -> Event {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = rx.recv().await.expect("writer exited");
            if matches!(event.kind, EventKind::Exchange(Exchange::Published { .. })) {
                return event;
            }
        }
    })
    .await
    .expect("no timer woke the writer")
}

#[tokio::test]
async fn both_senders_get_a_turn_on_a_silent_host() {
    let dir = tempfile::tempdir().unwrap();
    let period = Duration::from_millis(35);
    let mut store = pair(&dir, 35, 4);
    for n in 1..=4 {
        for module in ["A", "B"] {
            store.commit(module, &send(n)).unwrap();
        }
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (host, done) =
        engine::start(store, Some(Box::new(move |event| tx.send(event).unwrap()))).unwrap();
    let first = publication(&mut rx).await;
    assert_eq!(first.module, "A");
    for index in 1..8 {
        let event = publication(&mut rx).await;
        assert_eq!(event.module, if index % 2 == 1 { "B" } else { "A" });
        assert!(Duration::from_nanos(event.end - first.start) >= period * index);
    }
    let counters = host.call(|e| e.counters().clone()).await.unwrap();
    assert_eq!((counters.published, counters.missed), (8, 0));
    host.stop();
    let s = done.await.unwrap().unwrap();
    s.audit().unwrap();
    assert_eq!(s.levels().unwrap().paced[0].published, 8);
}

#[tokio::test]
async fn pausing_cancels_a_deadline_and_editing_the_period_replaces_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = pair(&dir, 86_400_000, 2);
    for n in 1..=2 {
        store.commit("A", &send(n)).unwrap();
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (host, done) =
        engine::start(store, Some(Box::new(move |event| tx.send(event).unwrap()))).unwrap();
    publication(&mut rx).await;
    host.call(|e| {
        assert!(!e.is_quiet());
        let pause = Change::Pause { modules: vec!["A".into(), "B".into()], paused: true };
        e.control(None, &pause, Value::Null).unwrap();
        assert!(e.store().next_paced_exchange().is_none());
        assert!(e.is_quiet());
        let mut graph = serde_json::to_value(e.store().graph()).unwrap();
        graph["rev"] = json!(2);
        graph["feedback"][0]["pace"]["period_ms"] = json!(20);
        let edit = Change::Reconnect {
            base: 1,
            configuration: Value::Null,
            limits: e.store().limits().clone(),
            identities: BTreeMap::from([("A".into(), "a".into()), ("B".into(), "b".into())]),
            graph: Box::new(serde_json::from_value(graph).unwrap()),
            discard: false,
        };
        e.control(None, &edit, json!({})).unwrap();
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    host.call(|e| {
        assert_eq!(e.counters().published, 1);
        let resume = Change::Pause { modules: vec!["A".into(), "B".into()], paused: false };
        e.control(None, &resume, Value::Null).unwrap();
    })
    .await
    .unwrap();
    publication(&mut rx).await;
    host.stop();
    done.await.unwrap().unwrap().audit().unwrap();
}

#[tokio::test]
async fn a_reader_frees_its_peers_reserved_output_without_a_new_publication() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = pair(&dir, 5, 1);
    store.commit("A", &send(1)).unwrap();
    store.exchange("A", 1).unwrap();
    store.exchange("B", 1).unwrap();
    store.commit("A", &send(2)).unwrap();
    let token = store.head("B", "i").unwrap().unwrap().token.clone();
    // Wait for the second publication before testing the space at A.
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (host, done) =
        engine::start(store, Some(Box::new(move |event| tx.send(event).unwrap()))).unwrap();
    publication(&mut rx).await;
    let a = host.seat("A");
    assert_eq!(a.read().reply.outputs, ["o"]);
    assert!(a.read().writable.is_empty());
    host.commit("B", Commit { generation: 1, version: 1, take: Some(token), ..Default::default() })
        .await
        .unwrap();
    assert_eq!(a.read().writable, ["o"]);
    assert!(a.read().reply.outputs.is_empty());
    host.stop();
    done.await.unwrap().unwrap().audit().unwrap();
}
