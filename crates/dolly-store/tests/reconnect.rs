//! Changing the connections of a stopped instance.

mod common;
use common::*;
use dolly_graph::Graph;
use dolly_store::{Change, Limits, Store, StoreError};
use serde_json::{Value, json};

fn change(s: &Store, edit: impl FnOnce(&mut Value)) -> (Graph, Change) {
    let mut g = serde_json::to_value(s.graph()).unwrap();
    g["rev"] = json!(s.graph().rev + 1);
    edit(&mut g);
    let g = graph(g);
    let change = Change::Reconnect {
        base: s.cfg(),
        configuration: json!({"made": "later"}),
        limits: Limits::default(),
        identities: identities(&g),
        graph: Box::new(g.clone()),
    };
    (g, change)
}

#[test]
fn a_new_reader_sees_only_later_messages() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    offer(&mut s, "A", "x", 1).unwrap();
    settle(&mut s);
    let (_, change) = change(&s, |g| {
        g["ports"]["E"] = json!({"in": ["p"], "out": []});
        g["hubs"]["H"]["to"].as_array_mut().unwrap().push(json!("E.p"));
    });
    s.control(None, &change, json!(null)).unwrap();
    s.audit().unwrap();
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    assert_eq!((s.cfg(), s.graph().rev, s.configuration()), (2, 2, &json!({"made": "later"})));
    assert_eq!(s.head("E", "p").unwrap(), None);
    // Unread messages of the others stay where they were.
    assert_eq!(consume(&mut s, "C", "p").message, message(1));
    s.start_generation("E").unwrap();
    offer(&mut s, "A", "x", 2).unwrap();
    settle(&mut s);
    assert_eq!(consume(&mut s, "E", "p").message, message(2));
    s.audit().unwrap();
}

#[test]
fn waiting_messages_are_never_dropped_or_rerouted() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    offer(&mut s, "A", "x", 1).unwrap();
    settle(&mut s);
    let (_, without_d) = change(&s, |g| {
        g["ports"].as_object_mut().unwrap().remove("D");
        g["hubs"]["H"]["to"] = json!(["C.p"]);
    });
    let refused = s.control(None, &without_d, json!(null));
    assert!(matches!(&refused, Err(StoreError::Refused(m)) if m.contains("D.p")), "{refused:?}");
    assert_eq!((s.cfg(), s.graph().rev), (1, 1));

    // D is the slowest reader. Once it is done, the rest is unaffected.
    consume(&mut s, "D", "p");
    offer(&mut s, "A", "y", 5).unwrap();
    s.control(None, &without_d, json!(null)).unwrap();
    s.audit().unwrap();
    assert_eq!(s.head("C", "p").unwrap().unwrap().message, message(1));

    // An unpublished message keeps the route of its output in place.
    let (g, moved) = change(&s, |g| g["hubs"]["J"]["from"] = json!(["B.x"]));
    assert_eq!(s.obstacles(&g).unwrap().len(), 1, "{:?}", s.obstacles(&g));
    assert!(s.control(None, &moved, json!(null)).is_err());
}

#[test]
fn a_replaced_module_starts_empty() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let old = offer(&mut s, "B", "x", 1).unwrap().staged.unwrap();
    settle(&mut s);
    consume(&mut s, "C", "p");
    consume(&mut s, "D", "p");
    let (_, without) = change(&s, |g| {
        g["ports"].as_object_mut().unwrap().remove("B");
        g["hubs"]["H"]["from"] = json!(["A.x"]);
    });
    s.control(None, &without, json!(null)).unwrap();
    let (g, mut again) = change(&s, |g| {
        g["ports"]["B"] = json!({"in": [], "out": ["x"]});
        g["hubs"]["H"]["from"] = json!(["A.x", "B.x"]);
    });
    if let Change::Reconnect { identities: ids, .. } = &mut again {
        *ids = identities(&g);
        ids.insert("B".into(), "another".into());
    }
    s.control(None, &again, json!(null)).unwrap();
    s.start_generation("B").unwrap();
    assert_eq!(s.snapshot("B").unwrap().version, 0);
    let new = offer(&mut s, "B", "x", 1).unwrap().staged.unwrap();
    assert_ne!(old, new);
    assert_eq!(s.status("B", &old).unwrap(), dolly_store::MessageStatus::Unknown);
    s.audit().unwrap();
}

#[test]
fn a_stale_or_inconsistent_change_is_refused() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let (_, good) = change(&s, |g| g["hubs"]["H"]["capacity"] = json!(9));
    let Change::Reconnect { configuration, limits, graph: g, identities: ids, .. } = good.clone()
    else {
        unreachable!()
    };
    let with =
        |base, graph: &Graph, ids: &std::collections::BTreeMap<String, String>| Change::Reconnect {
            base,
            configuration: configuration.clone(),
            limits: limits.clone(),
            graph: Box::new(graph.clone()),
            identities: ids.clone(),
        };
    let mut skipped = (*g).clone();
    skipped.rev = 3;
    let mut other = ids.clone();
    other.insert("A".into(), "someone else".into());
    let mut fewer = ids.clone();
    fewer.remove("A");
    for bad in
        [with(2, &g, &ids), with(1, &skipped, &ids), with(1, &g, &other), with(1, &g, &fewer)]
    {
        assert!(matches!(s.control(None, &bad, json!(null)), Err(StoreError::Refused(_))));
    }
    s.control(None, &good, json!(null)).unwrap();
    assert!(s.control(None, &good, json!(null)).is_err());
    s.audit().unwrap();
}
