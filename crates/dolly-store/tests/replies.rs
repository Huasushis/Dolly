//! A paced loop must leave room to consume and reply in the same transaction.
mod common;
use common::*;
use dolly_graph::Graph;
use dolly_store::{Commit, Limits, Store};
use dolly_wire::ErrorCode;
use serde_json::json;

fn ring() -> Graph {
    graph(json!({
        "rev":1, "ports":{
            "A":{"in":["i"],"out":["o"]}, "B":{"in":["i"],"out":["o"]},
            "X":{"in":[],"out":["o"]}
        },
        "hubs":{
            "H":{"from":["A.o"],"to":["B.i"],"capacity":1},
            "G":{"from":["B.o"],"to":["A.i"],"capacity":1},
            "F":{"from":["X.o"],"to":["A.i"],"capacity":1}
        },
        "feedback":[{"members":["A","B"],"pace":{"burst":1000,"period_ms":86400000}}]
    }))
}

fn one() -> Limits {
    Limits { queue_items: 1, ..small() }
}

fn fill(s: &mut Store) {
    for n in 1..=2 {
        for m in ["A", "B"] {
            offer(s, m, "o", n).unwrap();
        }
        settle(s);
    }
}

fn reply(s: &Store, module: &str, token: String) -> Commit {
    Commit { take: Some(token), send: Some(("o".into(), message(7))), ..next(s, module) }
}

#[test]
fn both_sides_keep_reply_room_without_exceeding_any_queue_limit() {
    for limits in [one(), Limits { queue_items: 8, queue_bytes: 1, hub_bytes: 1, ..small() }] {
        let dir = Scratch::new();
        let mut s = create(&dir, &ring(), &limits);
        fill(&mut s);
        for turn in 0..64 {
            if turn == 23 {
                drop(s);
                s = Store::open(&dir.file()).unwrap();
            }
            let before = s.levels().unwrap();
            for m in ["A", "B"] {
                let now = s.snapshot(m).unwrap();
                assert!(now.writable.is_empty());
                assert_eq!(now.reply_outputs, ["o"]);
                assert_eq!(code(offer(&mut s, m, "o", 99)), ErrorCode::WouldBlock);
                assert_eq!(s.snapshot(m).unwrap(), now);
            }
            assert_eq!(before, s.levels().unwrap());
            for m in ["A", "B"] {
                let token = s.head(m, "i").unwrap().unwrap().token.clone();
                assert!(s.can_reply(m, "o", "i", &token));
                let c = reply(&s, m, token);
                assert!(!s.commit(m, &c).unwrap().repeated);
                assert!(s.commit(m, &c).unwrap().repeated);
            }
            settle(&mut s);
            let after = s.levels().unwrap();
            assert_eq!(after.paced[0].published, 6 + turn * 2);
            for name in ["H", "G"] {
                assert_eq!(after.hubs[name].items, 1);
            }
            for port in ["H/B.i", "G/A.i"] {
                assert_eq!(after.inputs[port].items, 1);
            }
            assert!(after.outputs.values().all(|o| o.items == 0));
        }
        s.audit().unwrap();
    }
}

#[test]
fn an_outside_message_on_the_same_input_cannot_use_a_reply_place() {
    let dir = Scratch::new();
    let mut s = create(&dir, &ring(), &one());
    offer(&mut s, "X", "o", 0).unwrap();
    settle(&mut s);
    let first = s.head("A", "i").unwrap().unwrap().token.clone();
    s.remember_head("A", "i", &first).unwrap();
    fill(&mut s);
    assert!(!s.can_reply("A", "o", "i", &first));
    let c = reply(&s, "A", first.clone());
    assert_eq!(code(s.commit("A", &c)), ErrorCode::WouldBlock);
    assert_eq!(s.peeked_head("A", "i").unwrap().unwrap().token, first);
    consume(&mut s, "A", "i");
    let inner = s.head("A", "i").unwrap().unwrap().token.clone();
    assert!(s.can_reply("A", "o", "i", &inner));
    s.commit("A", &reply(&s, "A", inner)).unwrap();
    s.audit().unwrap();
}

#[test]
fn several_queued_senders_of_one_hub_share_the_reservation_after_reopen() {
    let mut g = serde_json::to_value(ring()).unwrap();
    g["ports"]["X"]["in"] = json!(["i"]);
    g["hubs"]["H"]["from"] = json!(["A.o", "X.o"]);
    g["hubs"]["G"]["to"] = json!(["A.i", "X.i"]);
    g["hubs"].as_object_mut().unwrap().remove("F");
    g["feedback"][0]["members"] = json!(["A", "B", "X"]);
    let dir = Scratch::new();
    let mut s = create(&dir, &graph(g), &one());
    offer(&mut s, "A", "o", 1).unwrap();
    settle(&mut s);
    offer(&mut s, "X", "o", 2).unwrap();
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    assert_eq!(code(offer(&mut s, "A", "o", 3)), ErrorCode::WouldBlock);
    consume(&mut s, "B", "i");
    offer(&mut s, "A", "o", 3).unwrap();
    s.audit().unwrap();
}

#[test]
fn legacy_budget_preserves_the_original_saturation_and_recovery_rules() {
    let mut g = serde_json::to_value(ring()).unwrap();
    g["feedback"] = json!([{"members":["A","B"],"budget":20}]);
    let dir = Scratch::new();
    let mut s = create(&dir, &graph(g), &one());
    fill(&mut s);
    for m in ["A", "B"] {
        offer(&mut s, m, "o", 3).unwrap();
    }
    settle(&mut s);
    for m in ["A", "B"] {
        assert!(!s.can_exchange(m));
        assert!(s.snapshot(m).unwrap().reply_outputs.is_empty());
        let token = s.head(m, "i").unwrap().unwrap().token.clone();
        let c = reply(&s, m, token);
        assert_eq!(code(s.commit(m, &c)), ErrorCode::WouldBlock);
    }
    consume(&mut s, "A", "i");
    assert_eq!(step(&mut s, "A"), "R/G/A.i");
    assert_eq!(step(&mut s, "B"), "T/B.o");
    s.audit().unwrap();
}

#[test]
fn an_outside_sender_on_a_shared_hub_cannot_spend_the_last_place() {
    let mut g = serde_json::to_value(ring()).unwrap();
    g["hubs"].as_object_mut().unwrap().remove("F");
    g["hubs"]["G"]["from"] = json!(["B.o", "X.o"]);
    g["hubs"]["H"]["from"] = json!(["A.o", "X.o"]);
    let dir = Scratch::new();
    let mut s = create(&dir, &graph(g), &one());
    for n in 1..=2 {
        offer(&mut s, "X", "o", n).unwrap();
        settle(&mut s);
    }
    assert!(s.snapshot("X").unwrap().writable.is_empty());
    assert!(s.snapshot("X").unwrap().reply_outputs.is_empty());
    assert_eq!(code(offer(&mut s, "X", "o", 3)), ErrorCode::WouldBlock);
    assert_eq!(s.levels().unwrap().paced[0].published, 0);
    for m in ["A", "B"] {
        let token = s.head(m, "i").unwrap().unwrap().token.clone();
        assert!(s.can_reply(m, "o", "i", &token));
        s.commit(m, &reply(&s, m, token)).unwrap();
    }
    settle(&mut s);
    assert_eq!(s.levels().unwrap().paced[0].published, 2);
    s.audit().unwrap();
}

#[test]
fn an_unseen_input_prefers_a_source_that_can_release_loop_capacity() {
    let dir = Scratch::new();
    let mut s = create(&dir, &ring(), &one());
    offer(&mut s, "X", "o", 90).unwrap();
    settle(&mut s);
    let candidate = s.head("A", "i").unwrap().unwrap();
    assert_eq!(candidate.message, message(90));
    fill(&mut s);
    let head = s.head("A", "i").unwrap().unwrap();
    assert_eq!(head.message, message(1));
    s.remember_head("A", "i", &head.token).unwrap();
    consume(&mut s, "B", "i");
    let mut s = {
        drop(s);
        Store::open(&dir.file()).unwrap()
    };
    let shown = s.peeked_head("A", "i").unwrap().unwrap();
    assert_eq!(shown.token, head.token);
    s.commit("A", &reply(&s, "A", shown.token.clone())).unwrap();
    assert_eq!(consume(&mut s, "A", "i").message, message(90));
    s.audit().unwrap();
}

#[test]
fn a_policy_change_cannot_inherit_a_ring_with_every_reply_place_occupied() {
    let mut g = serde_json::to_value(ring()).unwrap();
    g["feedback"] = json!([{"members":["A","B"],"budget":20}]);
    let dir = Scratch::new();
    let mut s = create(&dir, &graph(g), &one());
    fill(&mut s);
    for m in ["A", "B"] {
        offer(&mut s, m, "o", 3).unwrap();
    }
    let mut new = ring();
    new.rev = 2;
    let change = |graph: Graph| dolly_store::Change::Reconnect {
        base: 1,
        configuration: json!({}),
        limits: one(),
        identities: identities(&graph),
        graph: Box::new(graph),
        discard: false,
    };
    let before = s.levels().unwrap();
    let problems = s.obstacles(&new).unwrap();
    assert!(problems.iter().any(|p| p.contains("reply space")), "{problems:?}");
    assert!(s.prepare_change(&new, &one(), false).is_err());
    assert!(s.control(None, &change(new.clone()), json!({})).is_err());
    assert_eq!(s.levels().unwrap(), before);
    new.hubs.get_mut("G").unwrap().capacity = 2;
    s.control(None, &change(new), json!({})).unwrap();
    assert!(s.can_exchange("B"));
    s.audit().unwrap();
}

#[test]
fn shrinking_both_hubs_cannot_remove_the_last_reply_space() {
    let mut initial = ring();
    for hub in initial.hubs.values_mut() {
        hub.capacity = 2;
    }
    let dir = Scratch::new();
    let mut s = create(&dir, &initial, &one());
    fill(&mut s);
    for m in ["A", "B"] {
        offer(&mut s, m, "o", 3).unwrap();
    }
    let mut narrow = ring();
    narrow.rev = 2;
    assert!(s.obstacles(&narrow).unwrap().iter().any(|reason| reason.contains("reply space")));
    assert!(s.prepare_change(&narrow, &one(), true).is_err());
    assert_eq!(s.cfg(), 1);
    assert!(s.can_exchange("A"));
    narrow.hubs.get_mut("H").unwrap().capacity = 2;
    assert!(s.obstacles(&narrow).unwrap().is_empty());
    s.audit().unwrap();
}

#[test]
fn a_switch_checks_pending_external_fanout_before_inputs_fill() {
    let mut g = serde_json::to_value(ring()).unwrap();
    g["hubs"].as_object_mut().unwrap().remove("F");
    g["hubs"]["G"]["from"] = json!(["B.o", "X.o"]);
    g["hubs"]["H"]["from"] = json!(["A.o", "X.o"]);
    let mut paced = graph(g.clone());
    paced.rev = 2;
    g["feedback"] = json!([{"members":["A","B"],"budget":20}]);
    let dir = Scratch::new();
    let mut s = create(&dir, &graph(g), &one());
    offer(&mut s, "X", "o", 0).unwrap();
    assert_eq!(step(&mut s, "X"), "T/X.o");
    for m in ["A", "B", "X"] {
        offer(&mut s, m, "o", 1).unwrap();
    }
    assert!(s.levels().unwrap().inputs.values().all(|v| v.items == 0));
    assert!(s.obstacles(&paced).unwrap().iter().any(|p| p.contains("reply space")));
    assert!(s.prepare_change(&paced, &one(), false).is_err());
    s.audit().unwrap();
}
