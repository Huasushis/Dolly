//! Changing the connections of a stopped instance.

mod common;
use common::*;
use dolly_graph::Graph;
use dolly_store::{CHUNK, Change, Commit, Limits, Store, StoreError};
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
fn a_failed_reload_cannot_commit_new_connections() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let (_, larger) = change(&s, |g| g["hubs"]["H"]["capacity"] = json!(3));
    // Simulate an incomplete set of subscriptions just before the reload.
    let db = rusqlite::Connection::open(dir.file()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER incomplete AFTER INSERT ON history BEGIN
            DELETE FROM subscription WHERE port = 'D.p';
         END;",
    )
    .unwrap();
    drop(db);
    assert!(matches!(s.control(None, &larger, json!(null)), Err(StoreError::Corrupt(_))));
    drop(s);
    let s = Store::open(&dir.file()).unwrap();
    assert_eq!(s.cfg(), 1);
    assert_eq!(s.graph(), &fixture());
    s.audit().unwrap();
}

#[test]
fn a_module_keeps_its_turn_when_connections_change() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    offer(&mut s, "A", "x", 1).unwrap();
    offer(&mut s, "A", "x", 2).unwrap();
    offer(&mut s, "A", "y", 3).unwrap();
    assert_eq!(step(&mut s, "A"), "T/A.x");
    let (_, larger) = change(&s, |g| g["hubs"]["H"]["capacity"] = json!(3));
    s.control(None, &larger, json!(null)).unwrap();
    assert_eq!(step(&mut s, "A"), "T/A.y");
    s.audit().unwrap();
}

#[test]
fn a_saved_source_is_cleared_when_its_subscription_is_discarded() {
    let dir = Scratch::new();
    let mut s = create(&dir, &branching(), &small());
    offer(&mut s, "A", "x", 1).unwrap();
    settle(&mut s);
    // Only q can receive from more than one hub.
    for input in ["p", "q"] {
        let head = s.head("C", input).unwrap().unwrap();
        assert!(s.peeked_head("C", input).unwrap().is_none());
        s.remember_head("C", input, &head.token).unwrap();
        assert_eq!(s.peeked_head("C", input).unwrap().is_some(), input == "q");
    }
    offer(&mut s, "A", "y", 2).unwrap();
    settle(&mut s);
    let (_, larger) = change(&s, |g| g["hubs"]["H"]["capacity"] = json!(3));
    s.control(None, &larger, json!(null)).unwrap();
    assert_eq!(s.peeked_head("C", "q").unwrap().unwrap().message, message(1));
    // The candidate without a prior peek would be J, before K.
    assert_eq!(s.head("C", "q").unwrap().unwrap().message, message(2));
    let (_, mut without) = change(&s, |g| {
        g["hubs"].as_object_mut().unwrap().remove("K");
    });
    if let Change::Reconnect { discard, .. } = &mut without {
        *discard = true;
    }
    s.control(None, &without, json!({})).unwrap();
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    assert!(s.peeked_head("C", "q").unwrap().is_none());
    assert_eq!(consume(&mut s, "C", "q").message, message(2));
    s.audit().unwrap();
}

#[test]
fn a_recreated_hub_does_not_reuse_a_message_token() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    offer(&mut s, "A", "y", 1).unwrap();
    settle(&mut s);
    let first = consume(&mut s, "C", "q");
    let (_, without) = change(&s, |g| {
        g["hubs"].as_object_mut().unwrap().remove("J");
    });
    s.control(None, &without, json!(null)).unwrap();
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    let (_, again) = change(&s, |g| g["hubs"]["J"] = json!(fixture().hubs["J"]));
    s.control(None, &again, json!(null)).unwrap();
    offer(&mut s, "A", "y", 2).unwrap();
    settle(&mut s);
    let stale = Commit { take: Some(first.token.clone()), ..next(&s, "C") };
    assert_eq!(code(s.commit("C", &stale)), ErrorCode::NotHead);
    assert_eq!(consume(&mut s, "C", "q").message, message(2));
    s.audit().unwrap();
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
fn a_sender_stays_until_its_last_reader_is_done() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let handle = attach(&mut s, "B", b"from B");
    let send = Some(("x".into(), with_attachment(&handle)));
    let sent = Commit { send, ..next(&s, "B") };
    let reference = s.commit("B", &sent).unwrap().staged.unwrap();
    assert_eq!(step(&mut s, "B"), "T/B.x");
    let (g, mut without) = change(&s, |g| {
        g["ports"].as_object_mut().unwrap().remove("B");
        g["hubs"]["H"]["from"] = json!(["A.x"]);
    });
    let refused = s.control(None, &without, json!(null));
    assert!(matches!(refused, Err(StoreError::Refused(_))), "{refused:?}");
    assert_eq!(s.drain(&g).unwrap().len(), 2);
    assert_eq!(code(offer(&mut s, "B", "x", 2)), ErrorCode::WouldBlock);
    // Other writers can continue on the same hub.
    offer(&mut s, "A", "x", 3).unwrap();
    settle(&mut s);
    assert_eq!(consume(&mut s, "C", "p").reference, reference);
    let left = s.drain(&g).unwrap();
    assert_eq!(left.len(), 1);
    assert!(left[0].contains("D.p") && left[0].contains("B"), "{left:?}");

    // Even with discard, D still reads H and must get the published message.
    if let Change::Reconnect { discard, .. } = &mut without {
        *discard = true;
    }
    assert!(matches!(s.control(None, &without, json!({})), Err(StoreError::Refused(_))));
    s.audit().unwrap();
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    assert_eq!(read(&s, "D", &["p"], &handle).unwrap(), b"from B");
    assert_eq!(consume(&mut s, "D", "p").reference, reference);
    assert!(s.drain(&g).unwrap().is_empty());
    assert_eq!(s.control(None, &without, json!({})).unwrap().result["discarded"], 0);
    assert_eq!(s.levels().unwrap().attachments.items, 0);
    for module in ["C", "D"] {
        assert_eq!(consume(&mut s, module, "p").message, message(3));
    }
    s.audit().unwrap();
}

#[test]
fn queues_still_fit_while_processes_are_stopping() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    offer(&mut s, "B", "x", 9).unwrap();
    let (graph, mut without_b) = change(&s, |g| {
        g["ports"].as_object_mut().unwrap().remove("B");
        g["hubs"]["H"]["from"] = json!(["A.x"]);
    });
    let smaller = Limits { queue_items: 1, ..small() };
    if let Change::Reconnect { limits, discard, .. } = &mut without_b {
        *limits = smaller.clone();
        *discard = true;
    }
    assert!(s.prepare_change(&graph, &smaller, true).unwrap().is_empty());
    assert_eq!(step(&mut s, "B"), "idle", "the message must not reach a reader that stays");
    s.unseal();
    assert!(s.can_exchange("B"));

    // A can still send. Both its output and the queues that receive from H
    // have to respect the smaller limit until the change is complete.
    assert!(s.prepare_change(&graph, &smaller, true).unwrap().is_empty());
    offer(&mut s, "A", "x", 1).unwrap();
    assert_eq!(code(offer(&mut s, "A", "x", 2)), ErrorCode::WouldBlock);
    assert_eq!(step(&mut s, "A"), "T/A.x");
    offer(&mut s, "A", "x", 2).unwrap();
    assert_eq!(step(&mut s, "A"), "T/A.x");
    for reader in ["C", "D"] {
        assert_ne!(step(&mut s, reader), "idle");
        assert_eq!(step(&mut s, reader), "idle");
    }
    let result = s.control(None, &without_b, json!({})).unwrap();
    assert_eq!(result.result["discarded"], 1);
    for reader in ["C", "D"] {
        assert_eq!(consume(&mut s, reader, "p").message, message(1));
        step(&mut s, reader);
        assert_eq!(consume(&mut s, reader, "p").message, message(2));
    }
    s.audit().unwrap();
}

#[test]
fn a_smaller_hub_needs_room_only_for_readers_that_stay() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    for n in 1..=2 {
        offer(&mut s, "B", "x", n).unwrap();
        step(&mut s, "B");
        step(&mut s, "C");
        consume(&mut s, "C", "p");
    }
    let (_, mut without) = change(&s, |g| {
        g["ports"].as_object_mut().unwrap().remove("B");
        g["hubs"]["H"] = json!({"from":["A.x"], "to":["C.p"], "capacity":1});
    });
    if let Change::Reconnect { discard, .. } = &mut without {
        *discard = true;
    }
    let outcome = s.control(None, &without, json!({})).unwrap();
    assert_eq!(outcome.result["discarded"], 2);
    assert!(s.levels().unwrap().is_drained());
    s.audit().unwrap();
}

#[test]
fn more_storage_is_available_without_reopening_the_database() {
    let dir = Scratch::new();
    let mut limits = Limits { store_bytes: 1 << 20, ..small() };
    let mut s = create(&dir, &fixture(), &limits);
    limits.store_bytes = 128 << 20;
    let more = Change::Configure { base: 1, configuration: json!({}), limits };
    s.control(None, &more, json!(null)).unwrap();
    // A refused change must leave the connection's page limit alone too.
    let (_, mut invalid) = change(&s, |g| g["hubs"]["H"]["capacity"] = json!(4));
    if let Change::Reconnect { limits, identities, .. } = &mut invalid {
        limits.store_bytes = 1 << 20;
        identities.remove("A");
    }
    assert!(matches!(s.control(None, &invalid, json!(null)), Err(StoreError::Refused(_))));
    assert_eq!(s.limits().store_bytes, 128 << 20);
    // Exceed the original limit including the space reserved for draining.
    let size = 66 << 20;
    let handle = s.begin_attachment("A", 1, size).unwrap();
    let data = vec![0; CHUNK as usize];
    for n in 0..size / CHUNK {
        s.put_chunk("A", 1, &handle, n * CHUNK, &data).unwrap();
    }
    assert_eq!(s.levels().unwrap().attachments.bytes, size);
}

#[test]
fn a_smaller_queue_must_fit_the_messages_that_stay() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    for n in 1..=2 {
        offer(&mut s, "B", "x", n).unwrap();
    }
    let limits = Limits { queue_items: 1, ..small() };
    let smaller = Change::Configure { base: 1, configuration: json!({}), limits: limits.clone() };
    let refused = s.control(None, &smaller, json!(null));
    assert!(matches!(&refused, Err(StoreError::Refused(m)) if m.contains("B.x")), "{refused:?}");
    settle(&mut s);
    consume(&mut s, "C", "p");
    let (_, mut rewire) = change(&s, |g| g["hubs"]["H"]["capacity"] = json!(3));
    if let Change::Reconnect { limits: new, discard, .. } = &mut rewire {
        *new = limits.clone();
        *discard = true;
    }
    for change in [&smaller, &rewire] {
        let refused = s.control(None, change, json!({}));
        assert!(
            matches!(&refused, Err(StoreError::Refused(m)) if m.contains("D.p")),
            "{refused:?}"
        );
        assert_eq!(s.cfg(), 1);
        s.audit().unwrap();
    }
    // Only the queue of D is still too large. Removing it is allowed on request.
    if let Change::Reconnect { graph, .. } = &mut rewire {
        graph.hubs.get_mut("H").unwrap().to = vec!["C.p".into()];
    }
    let result = s.control(None, &rewire, json!({})).unwrap();
    assert_eq!(result.result["discarded"], 2);
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    assert_eq!(s.limits(), &limits);
    assert_eq!(consume(&mut s, "C", "p").message, message(2));
    s.audit().unwrap();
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

#[test]
fn discarding_an_unpublished_message_expires_its_receipt_after_reopening() {
    use dolly_store::MessageStatus;
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let kept = offer(&mut s, "A", "y", 1).unwrap().staged.unwrap();
    let lost = offer(&mut s, "A", "x", 2).unwrap().staged.unwrap();
    let (_, mut replacement) = change(&s, |g| g["hubs"]["H"]["from"] = json!(["B.x"]));
    assert!(s.control(None, &replacement, json!({})).is_err());
    assert_eq!(s.status("A", &lost).unwrap(), MessageStatus::Queued);
    if let Change::Reconnect { discard, .. } = &mut replacement {
        *discard = true;
    }
    s.control(None, &replacement, json!({})).unwrap();
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    assert_eq!(s.status("A", &kept).unwrap(), MessageStatus::Queued);
    assert_eq!(s.status("B", &lost).unwrap(), MessageStatus::Unknown);
    assert_eq!(s.status("A", &lost).unwrap(), MessageStatus::Expired);
    let next = offer(&mut s, "A", "y", 3).unwrap().staged.unwrap();
    settle(&mut s);
    assert_eq!(s.status("A", &next).unwrap(), MessageStatus::Published);
}

#[test]
fn smaller_byte_limits_apply_to_the_remaining_output_hub_and_input_queues() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let limits = Limits { queue_bytes: 1, hub_bytes: 1, ..small() };
    let smaller = Change::Configure { base: 1, configuration: json!({}), limits: limits.clone() };
    let check = |s: &mut Store, place: &str| {
        let preview = s.obstacles_with_limits(&fixture(), &limits).unwrap();
        assert!(preview.iter().any(|m| m.contains(place)), "{place}: {preview:?}");
        assert!(matches!(s.control(None, &smaller, json!({})), Err(StoreError::Refused(_))));
        assert_eq!(s.cfg(), 1);
    };
    offer(&mut s, "A", "x", 1).unwrap();
    offer(&mut s, "A", "x", 2).unwrap();
    check(&mut s, "A.x");
    assert_eq!(step(&mut s, "A"), "T/A.x");
    assert_eq!(step(&mut s, "A"), "T/A.x");
    check(&mut s, "H");
    settle(&mut s);
    consume(&mut s, "C", "p");
    check(&mut s, "D.p");
    consume(&mut s, "D", "p");
    // One message is always allowed, even when it is larger than the limit.
    s.control(None, &smaller, json!({})).unwrap();
    s.audit().unwrap();
}

#[test]
fn new_byte_limits_apply_while_processes_stop_and_release_on_cancel() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let limits = Limits { queue_bytes: 1, hub_bytes: 1, ..small() };
    assert!(s.prepare_change(&fixture(), &limits, false).unwrap().is_empty());
    offer(&mut s, "A", "x", 1).unwrap();
    assert_eq!(code(offer(&mut s, "A", "x", 2)), ErrorCode::WouldBlock);
    assert_eq!(step(&mut s, "A"), "T/A.x");
    offer(&mut s, "A", "x", 2).unwrap();
    assert_eq!(step(&mut s, "A"), "idle");
    settle(&mut s);
    assert_eq!(s.levels().unwrap().hubs["H"].items, 1);
    s.unseal();
    settle(&mut s);
    assert_eq!(s.levels().unwrap().hubs["H"].items, 0);
}

#[test]
fn an_input_keeps_its_only_waiting_head_when_another_source_is_added() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    offer(&mut s, "A", "y", 1).unwrap();
    settle(&mut s);
    let first = s.head("C", "q").unwrap().unwrap();
    s.remember_head("C", "q", &first.token).unwrap();
    let (_, add) = change(&s, |g| {
        g["hubs"]["Earlier"] = json!({"from":["A.x"],"to":["C.q"],"capacity":2});
    });
    s.control(None, &add, json!({})).unwrap();
    offer(&mut s, "A", "x", 2).unwrap();
    settle(&mut s);
    drop(s);

    let mut s = Store::open(&dir.file()).unwrap();
    assert_eq!(s.head("C", "q").unwrap().unwrap().message, message(2));
    let saved = s.peeked_head("C", "q").unwrap().expect("the first message was already shown");
    assert_eq!(saved.token, first.token);
    let take = Commit { take: Some(first.token.clone()), ..next(&s, "C") };
    s.commit("C", &take).unwrap();
    assert!(s.peeked_head("C", "q").unwrap().is_none());
    assert_eq!(consume(&mut s, "C", "q").message, message(2));
    s.audit().unwrap();
}

#[test]
fn a_new_reader_cannot_receive_messages_already_in_the_outbox() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    offer(&mut s, "A", "x", 1).unwrap();
    let (graph, mut add) = change(&s, |g| {
        g["ports"]["E"] = json!({"in":["p"], "out":[]});
        g["hubs"]["H"]["to"] = json!(["C.p", "D.p", "E.p"]);
    });
    let attempt = s.control(None, &add, json!({}));
    if attempt.is_ok() {
        settle(&mut s);
        assert!(
            s.head("E", "p").unwrap().is_none(),
            "the new reader got a message sent before it was connected"
        );
    }
    assert!(matches!(attempt, Err(StoreError::Refused(_))));
    assert!(s.obstacles(&graph).unwrap().iter().any(|m| m.contains("A.x")));
    if let Change::Reconnect { discard, .. } = &mut add {
        *discard = true;
    }
    // Discard cannot take the waiting message away from the original readers.
    assert!(matches!(s.control(None, &add, json!({})), Err(StoreError::Refused(_))));
    assert_eq!(s.cfg(), 1);
    assert!(!s.drain(&graph).unwrap().is_empty());
    assert_eq!(code(offer(&mut s, "A", "x", 2)), ErrorCode::WouldBlock);
    assert_eq!(code(offer(&mut s, "B", "x", 3)), ErrorCode::WouldBlock);
    offer(&mut s, "A", "y", 4).unwrap();
    settle(&mut s);
    assert!(s.drain(&graph).unwrap().is_empty());
    assert_eq!(code(offer(&mut s, "B", "x", 5)), ErrorCode::WouldBlock);
    let done = s.control(None, &add, json!({})).unwrap();
    assert_eq!(done.result["discarded"], 0);
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    s.start_generation("E").unwrap();
    assert!(s.head("E", "p").unwrap().is_none());
    for reader in ["C", "D"] {
        assert_eq!(consume(&mut s, reader, "p").message, message(1));
    }
    offer(&mut s, "B", "x", 6).unwrap();
    settle(&mut s);
    assert_eq!(consume(&mut s, "E", "p").message, message(6));
    s.audit().unwrap();
}

#[test]
fn replacing_every_reader_with_discard_does_not_replay_the_outbox() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let receipt = offer(&mut s, "A", "x", 1).unwrap().staged.unwrap();
    offer(&mut s, "A", "x", 2).unwrap();
    let (_, mut replace) = change(&s, |g| {
        g["ports"]["E"] = json!({"in":["p"], "out":[]});
        g["hubs"]["H"]["to"] = json!(["E.p"]);
    });
    assert!(matches!(s.control(None, &replace, json!({})), Err(StoreError::Refused(_))));
    if let Change::Reconnect { discard, limits, .. } = &mut replace {
        limits.queue_items = 1;
        *discard = true;
    }
    let result = s.control(None, &replace, json!({})).unwrap();
    assert_eq!(result.result["discarded"], 4, "two messages for each of two removed readers");
    settle(&mut s);
    assert!(s.head("E", "p").unwrap().is_none());
    assert_eq!(s.status("A", &receipt).unwrap(), dolly_store::MessageStatus::Expired);
    s.audit().unwrap();
}
