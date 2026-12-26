//! Changing the connections of a stopped instance.

mod common;
use common::*;
use dolly_graph::Graph;
use dolly_store::{Change, Commit, Limits, Store, StoreError};
use dolly_wire::ErrorCode;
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
        discard: false,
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
            discard: false,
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

#[test]
fn draining_seals_only_what_is_in_the_way() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    offer(&mut s, "A", "x", 1).unwrap();
    offer(&mut s, "A", "y", 2).unwrap();
    let (g, without_d) = change(&s, |g| {
        g["ports"].as_object_mut().unwrap().remove("D");
        g["hubs"]["H"]["to"] = json!(["C.p"]);
    });
    // Sent while D is connected, so D has to get it, published or not.
    assert_eq!(s.drain(&g).unwrap(), ["A.x has 1 unpublished messages"]);
    assert!(s.control(None, &without_d, json!(null)).is_err());
    settle(&mut s);
    assert_eq!(s.drain(&g).unwrap(), ["D.p has 1 unread messages from H"]);
    // Both writers of H wait. A.y leads elsewhere and is not concerned.
    assert_eq!(code(offer(&mut s, "A", "x", 3)), ErrorCode::WouldBlock);
    assert_eq!(code(offer(&mut s, "B", "x", 3)), ErrorCode::WouldBlock);
    assert_eq!(s.snapshot("A").unwrap().writable, ["y"]);
    offer(&mut s, "A", "y", 4).unwrap();
    consume(&mut s, "D", "p");
    assert!(s.drain(&g).unwrap().is_empty());
    s.control(None, &without_d, json!(null)).unwrap();
    s.audit().unwrap();
    // What C had not read is still there, and A may send again.
    assert_eq!(consume(&mut s, "C", "p").message, message(1));
    offer(&mut s, "A", "x", 5).unwrap();

    // Giving up opens the outputs again.
    let (g, _) = change(&s, |g| g["hubs"]["H"]["from"] = json!(["B.x"]));
    s.drain(&g).unwrap();
    assert_eq!(code(offer(&mut s, "A", "x", 6)), ErrorCode::WouldBlock);
    s.unseal();
    offer(&mut s, "A", "x", 6).unwrap();
}

#[test]
fn a_module_with_work_left_may_still_send_the_results() {
    let dir = Scratch::new();
    // A chain that is taken apart as a whole.
    let g = graph(json!({
        "ports": {"A": {"in": [], "out": ["x"]}, "B": {"in": ["p"], "out": ["y"]},
                  "C": {"in": ["q"], "out": []}, "E": {"in": ["p"], "out": []}},
        "hubs": {"H": {"from": ["A.x"], "to": ["B.p"], "capacity": 2},
                 "K": {"from": ["B.y"], "to": ["C.q"], "capacity": 2}},
        "feedback": [], "rev": 1
    }));
    let mut s = create(&dir, &g, &small());
    offer(&mut s, "A", "x", 1).unwrap();
    settle(&mut s);
    let (next_graph, apart) = change(&s, |g| {
        g["hubs"] = json!({"N": {"from": ["A.x"], "to": ["E.p"], "capacity": 2}});
    });
    assert!(!s.drain(&next_graph).unwrap().is_empty());
    assert_eq!(code(offer(&mut s, "A", "x", 2)), ErrorCode::WouldBlock);
    let head = s.head("B", "p").unwrap().unwrap();
    let send = Some(("y".to_string(), message(10)));
    let result = Commit { take: Some(head.token.clone()), send, ..next(&s, "B") };
    s.commit("B", &result).unwrap();
    // Now B is done as well, and K is on its way out.
    assert!(!s.drain(&next_graph).unwrap().is_empty());
    assert_eq!(code(offer(&mut s, "B", "y", 11)), ErrorCode::WouldBlock);
    settle(&mut s);
    consume(&mut s, "C", "q");
    assert!(s.drain(&next_graph).unwrap().is_empty());
    s.control(None, &apart, json!(null)).unwrap();
    s.audit().unwrap();
}

#[test]
fn messages_are_discarded_only_on_request() {
    let dir = Scratch::new();
    let mut s = create(&dir, &branching(), &small());
    let handle = attach(&mut s, "A", b"for D and C");
    let send = Some(("x".to_string(), with_attachment(&handle)));
    let sent = Commit { send, ..next(&s, "A") };
    s.commit("A", &sent).unwrap();
    settle(&mut s);
    offer(&mut s, "A", "x", 2).unwrap();
    offer(&mut s, "A", "x", 3).unwrap();
    settle(&mut s);
    offer(&mut s, "A", "x", 4).unwrap();
    offer(&mut s, "A", "x", 5).unwrap();
    settle(&mut s);
    let (g, change) = change(&s, |g| {
        g["ports"].as_object_mut().unwrap().remove("D");
        g["hubs"]["H"]["to"] = json!(["C.p"]);
        g["hubs"].as_object_mut().unwrap().remove("K");
    });
    // C.q has received two and one waits in K, which is full. So nothing
    // later could be published, not even to H.
    let expected = [
        "A.x has 2 unpublished messages",
        "C.q has 3 unread messages from K",
        "D.p has 3 unread messages from H",
    ];
    assert_eq!(s.obstacles(&g).unwrap(), expected);
    assert!(matches!(s.control(None, &change, json!(null)), Err(StoreError::Refused(_))));
    let Change::Reconnect { base, configuration, limits, graph, identities, .. } = change else {
        unreachable!()
    };
    let change =
        Change::Reconnect { base, configuration, limits, graph, identities, discard: true };
    let done = s.control(None, &change, json!({})).unwrap();
    assert_eq!(done.result["discarded"], 2 + 3 + 3);
    s.audit().unwrap();
    // C still has what it received on the hub that remains.
    let first = consume(&mut s, "C", "p");
    assert_eq!(first.message, with_attachment(&handle));
    while s.collect_garbage().unwrap() {}
    s.audit().unwrap();
    assert_eq!(s.levels().unwrap().attachments.items, 0);
}

#[test]
fn unpublished_messages_that_a_reader_misses_are_counted() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    offer(&mut s, "A", "x", 1).unwrap();
    // D stays, but does not read from H any more.
    let (_, mut change) = change(&s, |g| g["hubs"]["H"]["to"] = json!(["C.p"]));
    let refused = s.control(None, &change, json!(null));
    assert!(matches!(&refused, Err(StoreError::Refused(m)) if m.contains("A.x")), "{refused:?}");
    if let Change::Reconnect { discard, .. } = &mut change {
        *discard = true;
    }
    let done = s.control(None, &change, json!({})).unwrap();
    assert_eq!(done.result["discarded"], 1, "for D");
    settle(&mut s);
    assert_eq!(consume(&mut s, "C", "p").message, message(1), "C still gets it");
    s.audit().unwrap();
}

#[test]
fn earlier_configurations_are_kept() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    for n in 2..=130u64 {
        let configuration = json!({"number": n});
        let change = Change::Configure { base: n - 1, configuration, limits: small() };
        s.control(None, &change, json!(null)).unwrap();
    }
    let kept: Vec<u64> = s.history(None).unwrap().iter().map(|p| p.cfg).collect();
    assert_eq!((kept.len(), kept[0], kept[99]), (100, 130, 31));
    assert_eq!(s.history(Some(77)).unwrap()[0].configuration, json!({"number": 77}));
    assert!(s.history(Some(30)).unwrap().is_empty());
}

#[test]
fn a_file_of_the_first_version_is_upgraded() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    offer(&mut s, "A", "x", 1).unwrap();
    drop(s);
    let db = rusqlite::Connection::open(dir.file()).unwrap();
    db.execute_batch(
        "DROP TABLE history; DROP TABLE action; DROP TABLE attachment; DROP TABLE chunk;
         DROP TABLE mention; DROP TABLE holder; UPDATE meta SET value = '1' WHERE key = 'schema'",
    )
    .unwrap();
    drop(db);
    let s = Store::open(&dir.file()).unwrap();
    s.audit().unwrap();
    assert_eq!(s.history(None).unwrap().len(), 1);
    assert_eq!(s.levels().unwrap().outputs["A.x"].items, 1);
}
