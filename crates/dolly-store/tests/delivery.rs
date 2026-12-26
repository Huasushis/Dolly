mod common;
use common::*;
use dolly_graph::Graph;
use dolly_store::{Change, Commit, Limits, MessageStatus, Operation, Store, StoreError};
use dolly_wire::{ErrorCode, MAX_STATE, Message};
use serde_json::json;

#[test]
fn pausing_stops_exchange_but_not_private_work() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let pause = |paused| Change::Pause { modules: vec!["A".into()], paused };
    s.control(None, &pause(true), json!(null)).unwrap();
    offer(&mut s, "A", "x", 1).unwrap();
    assert_eq!(step(&mut s, "A"), "paused");
    offer(&mut s, "A", "x", 2).unwrap();
    // The private queue is full now, and only the private queue.
    assert_eq!(code(offer(&mut s, "A", "x", 3)), ErrorCode::WouldBlock);
    let plain = next(&s, "A");
    s.commit("A", &plain).unwrap();
    assert_eq!(s.levels().unwrap().hubs["H"].items, 0);

    s.control(None, &pause(false), json!(null)).unwrap();
    assert_eq!(step(&mut s, "A"), "T/A.x");
    assert_eq!(s.levels().unwrap().hubs["H"].items, 1);
    s.audit().unwrap();
}

#[test]
fn publication_and_receipt_continue_in_order_after_reopening() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    offer(&mut s, "A", "x", 1).unwrap();
    offer(&mut s, "A", "x", 2).unwrap();
    offer(&mut s, "A", "y", 3).unwrap();
    assert_eq!(step(&mut s, "A"), "T/A.x");
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    assert_eq!(step(&mut s, "A"), "T/A.y");
    assert_eq!(step(&mut s, "A"), "T/A.x");
    assert_eq!(step(&mut s, "C"), "R/H/C.p");
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    assert_eq!(step(&mut s, "C"), "R/J/C.q");
    assert_eq!(step(&mut s, "C"), "R/H/C.p");
    s.audit().unwrap();
}

#[test]
fn an_exchange_needs_a_flush_even_when_no_commit_is_pending() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    offer(&mut s, "A", "x", 1).unwrap();
    s.defer_flush();
    assert!(!s.is_unflushed());
    for (module, expected) in [("A", "T/A.x"), ("C", "R/H/C.p")] {
        assert_eq!(step(&mut s, module), expected);
        assert!(s.is_unflushed());
        s.flush().unwrap();
        assert!(!s.is_unflushed());
    }
}

#[test]
fn a_full_direction_does_not_block_another() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    for n in 1..=2 {
        offer(&mut s, "A", "x", n).unwrap();
        assert_eq!(step(&mut s, "A"), "T/A.x");
        assert_eq!(step(&mut s, "C"), "R/H/C.p");
    }
    // D received nothing, so H is full. J still works.
    offer(&mut s, "A", "x", 3).unwrap();
    assert_eq!(step(&mut s, "A"), "idle");
    offer(&mut s, "A", "y", 4).unwrap();
    assert_eq!(step(&mut s, "A"), "T/A.y");
    assert_eq!(step(&mut s, "C"), "R/J/C.q");
    assert_eq!(s.head("C", "q").unwrap().unwrap().message, message(4));
    assert_eq!(step(&mut s, "D"), "R/H/D.p");
    assert_eq!(step(&mut s, "A"), "T/A.x");
    assert_eq!(s.head("D", "p").unwrap().unwrap().message, message(1));
    s.audit().unwrap();
}

#[test]
fn a_repeated_commit_is_recognised_even_after_a_restart() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    offer(&mut s, "B", "x", 5).unwrap();
    settle(&mut s);
    let head = s.head("C", "p").unwrap().unwrap();
    let commit =
        Commit { take: Some(head.token.clone()), state: json!({"b": 1, "a": 2}), ..next(&s, "C") };
    assert!(!s.commit("C", &commit).unwrap().repeated);
    assert!(s.commit("C", &commit).unwrap().repeated);
    let other = Commit { state: json!(0), ..commit.clone() };
    assert_eq!(code(s.commit("C", &other)), ErrorCode::Conflict);
    let without = Commit { take: None, ..commit.clone() };
    assert_eq!(code(s.commit("C", &without)), ErrorCode::Conflict);

    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    // A new process repeats with its own generation; the position is the same.
    let generation = s.start_generation("C").unwrap();
    assert_eq!(code(s.commit("C", &commit)), ErrorCode::Fenced);
    let again = Commit { generation, ..commit };
    assert!(s.commit("C", &again).unwrap().repeated);
    assert_eq!(&*s.snapshot("C").unwrap().state, r#"{"a":2,"b":1}"#);

    let stale = Commit { version: 2, ..again.clone() };
    assert_eq!(code(s.commit("C", &stale)), ErrorCode::NotHead);
    for version in [0, 3, 9] {
        let c = Commit { version, take: None, ..again.clone() };
        assert_eq!(code(s.commit("C", &c)), ErrorCode::Version);
    }
    s.audit().unwrap();
}

#[test]
fn refused_commits_name_the_reason() {
    let mut g = serde_json::to_value(fixture()).unwrap();
    g["ports"]["B"]["out"] = json!(["x", "loose"]);
    let dir = Scratch::new();
    let mut s = create(&dir, &graph(g), &small());
    let send =
        |s: &Store, port: &str| Commit { send: Some((port.into(), message(1))), ..next(s, "B") };
    let c = send(&s, "loose");
    assert_eq!(code(s.commit("B", &c)), ErrorCode::NoRoute);
    let c = send(&s, "absent");
    assert_eq!(code(s.commit("B", &c)), ErrorCode::Denied);
    let c = Commit { state: json!("x".repeat(MAX_STATE)), ..next(&s, "B") };
    assert_eq!(code(s.commit("B", &c)), ErrorCode::TooLarge);
    let c = Commit { state: json!("x".repeat(MAX_STATE - 2)), ..next(&s, "B") };
    s.commit("B", &c).unwrap();
    assert_eq!(code(s.exchange("B", 9)), ErrorCode::Fenced);
    // Tokens of another module are worthless.
    offer(&mut s, "B", "x", 1).unwrap();
    settle(&mut s);
    let token = s.head("C", "p").unwrap().unwrap().token.clone();
    let c = Commit { take: Some(token), ..next(&s, "D") };
    assert_eq!(code(s.commit("D", &c)), ErrorCode::NotHead);
}

#[test]
fn a_message_stays_until_its_last_reader_and_is_shared() {
    let dir = Scratch::new();
    let mut s = create(&dir, &branching(), &small());
    let staged = offer(&mut s, "A", "x", 7).unwrap().staged.unwrap();
    assert_eq!(s.status("A", &staged).unwrap(), MessageStatus::Queued);
    assert_eq!(s.status("B", &staged).unwrap(), MessageStatus::Unknown);
    settle(&mut s);
    assert_eq!(s.status("A", &staged).unwrap(), MessageStatus::Published);

    // Same publication on two inputs of C: one reference, two positions.
    let (p, q) = (s.head("C", "p").unwrap().unwrap(), s.head("C", "q").unwrap().unwrap());
    assert_eq!((&p.reference, &q.reference), (&staged, &staged));
    assert_ne!(p.token, q.token);
    let bodies = |dir: &Scratch| -> i64 {
        let db = rusqlite::Connection::open(dir.file()).unwrap();
        db.query_row("SELECT count(*) FROM message", [], |r| r.get(0)).unwrap()
    };
    assert_eq!(bodies(&dir), 1);
    consume(&mut s, "C", "p");
    consume(&mut s, "C", "q");
    assert_eq!(bodies(&dir), 1);
    consume(&mut s, "D", "p");
    assert_eq!(bodies(&dir), 0);
    assert!(s.levels().unwrap().is_drained());
    // The confirmation outlives the message.
    assert_eq!(s.status("A", &staged).unwrap(), MessageStatus::Published);
    for forged in ["", "zz", &staged[2..], &staged.to_uppercase(), &"0".repeat(48)] {
        assert_eq!(s.status("A", forged).unwrap(), MessageStatus::Unknown);
    }
    s.audit().unwrap();
}

/// A and B feed the same input of C through separate hubs.
fn two_sources() -> Graph {
    graph(json!({"rev": 1, "feedback": [], "ports": {
        "A": {"in": [], "out": ["o"]}, "B": {"in": [], "out": ["o"]}, "C": {"in": ["i"], "out": []}},
        "hubs": {"H1": {"from": ["A.o"], "to": ["C.i"], "capacity": 9},
                 "H2": {"from": ["B.o"], "to": ["C.i"], "capacity": 9}}}))
}

#[test]
fn a_waiting_message_keeps_its_token_when_another_source_receives() {
    let dir = Scratch::new();
    let mut s = create(&dir, &two_sources(), &small());
    offer(&mut s, "B", "o", 2).unwrap();
    settle(&mut s);
    let first = s.head("C", "i").unwrap().unwrap();
    offer(&mut s, "A", "o", 1).unwrap();
    settle(&mut s);
    assert!(s.has_head("C", "i", &first.token));
    assert!(!s.has_head("C", "other", &first.token));
    assert!(!s.has_head("B", "i", &first.token));
    let c = Commit { take: Some(first.token.clone()), ..next(&s, "C") };
    s.commit("C", &c).unwrap();
    assert!(!s.has_head("C", "i", &first.token));
    assert_eq!(consume(&mut s, "C", "i").message, message(1));
    s.audit().unwrap();
}

#[test]
fn an_input_alternates_between_its_sources() {
    let dir = Scratch::new();
    let mut s = create(&dir, &two_sources(), &Limits::default());
    for n in 0..3 {
        offer(&mut s, "A", "o", n).unwrap();
        offer(&mut s, "B", "o", 10 + n).unwrap();
    }
    settle(&mut s);
    let mut seen = Vec::new();
    for turn in 0..6 {
        // Looking again does not move on, and neither does a restart.
        let first = s.head("C", "i").unwrap().unwrap().token.clone();
        assert_eq!(s.head("C", "i").unwrap().unwrap().token, first);
        if turn % 2 == 1 {
            drop(s);
            s = Store::open(&dir.file()).unwrap();
        }
        let head = consume(&mut s, "C", "i");
        assert_eq!(head.token, first);
        seen.push(head.message.data()["k"].as_i64().unwrap());
    }
    assert_eq!(seen, [0, 10, 1, 11, 2, 12]);
}

#[test]
fn a_loop_stops_when_its_budget_is_used_up() {
    let g = graph(json!({"rev": 1, "ports": {"A": {"in": ["b"], "out": ["a"]}},
        "hubs": {"X": {"from": ["A.a"], "to": ["A.b"], "capacity": 1}},
        "feedback": [{"members": ["A"], "budget": 3}]}));
    let dir = Scratch::new();
    let mut s = create(&dir, &g, &small());
    offer(&mut s, "A", "a", 0).unwrap();
    for n in 1..=3 {
        assert_eq!([step(&mut s, "A"), step(&mut s, "A")], ["T/A.a", "R/X/A.b"]);
        let head = s.head("A", "b").unwrap().unwrap();
        let send = Some(("a".into(), message(n)));
        let c = Commit { take: Some(head.token.clone()), send, ..next(&s, "A") };
        s.commit("A", &c).unwrap();
    }
    assert_eq!(step(&mut s, "A"), "idle");
    // A restart does not refill the budget; an operator does.
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    assert!(!s.can_exchange("A"));
    let refill = Change::Refill { members: vec!["A".into()], budget: 1 };
    s.control(None, &refill, json!(null)).unwrap();
    assert_eq!(step(&mut s, "A"), "T/A.a");
    s.audit().unwrap();
}

#[test]
fn byte_limits_hold_back_messages_but_never_a_single_one() {
    let dir = Scratch::new();
    let limits =
        Limits { queue_items: 100, queue_bytes: 3000, hub_bytes: 2500, ..Limits::default() };
    let mut g = serde_json::to_value(fixture()).unwrap();
    g["hubs"]["H"]["capacity"] = json!(100);
    let mut s = create(&dir, &graph(g), &limits);
    let send = |s: &mut Store, size: usize| {
        let m = Message::from_value(json!({"data": {"k": "x".repeat(size)}})).unwrap();
        let c = Commit { send: Some(("x".into(), m)), ..next(s, "A") };
        s.commit("A", &c)
    };
    // Larger than every limit, but alone.
    send(&mut s, 9000).unwrap();
    assert_eq!(code(send(&mut s, 1)), ErrorCode::WouldBlock);
    assert!(!s.snapshot("A").unwrap().writable.contains(&"x".to_string()));
    assert_eq!(step(&mut s, "A"), "T/A.x");
    for _ in 0..2 {
        send(&mut s, 1000).unwrap();
    }
    // The hub is over its byte limit until both readers received the first.
    assert_eq!(step(&mut s, "A"), "idle");
    assert_eq!([step(&mut s, "C"), step(&mut s, "A")], ["R/H/C.p", "idle"]);
    assert_eq!([step(&mut s, "D"), step(&mut s, "A")], ["R/H/D.p", "T/A.x"]);
    // C holds 9000 bytes, so it cannot receive before it consumes.
    assert_eq!(step(&mut s, "C"), "idle");
    consume(&mut s, "C", "p");
    assert_eq!(step(&mut s, "C"), "R/H/C.p");
    s.audit().unwrap();
}

#[test]
fn a_full_store_refuses_new_messages_and_still_drains() {
    let dir = Scratch::new();
    let limits = Limits {
        queue_items: 1000,
        queue_bytes: 1 << 30,
        store_bytes: 1 << 20,
        ..Limits::default()
    };
    let mut s = create(&dir, &fixture(), &limits);
    let big = |s: &mut Store| {
        let m = Message::from_value(json!({"data": {"k": "x".repeat(100_000)}})).unwrap();
        let c = Commit { send: Some(("y".into(), m)), ..next(s, "A") };
        s.commit("A", &c)
    };
    let mut accepted = 0;
    while big(&mut s).is_ok() {
        accepted += 1;
        assert!(accepted < 50);
    }
    assert_eq!(code(big(&mut s)), ErrorCode::WouldBlock);
    assert!(s.snapshot("A").unwrap().writable.is_empty());
    let mut drained = 0;
    while !s.levels().unwrap().is_drained() {
        settle(&mut s);
        consume(&mut s, "C", "q");
        drained += 1;
    }
    assert_eq!(drained, accepted);
    big(&mut s).unwrap();
    s.audit().unwrap();
}

#[test]
fn contents_do_not_influence_the_order() {
    let order = |payload: serde_json::Value| {
        let dir = Scratch::new();
        let mut s = create(&dir, &fixture(), &small());
        let mut trace = Vec::new();
        for round in 0..6 {
            for m in ["A", "B"] {
                let send = Some(("x".to_string(), message(payload.clone())));
                let c = Commit { send, ..next(&s, m) };
                let _ = s.commit(m, &c);
            }
            for m in ["A", "B", "C", "D"] {
                trace.push(step(&mut s, m));
            }
            if round % 2 == 1 {
                consume(&mut s, "C", "p");
                consume(&mut s, "D", "p");
            }
        }
        trace
    };
    let first = order(json!("u"));
    assert_eq!(first, order(json!({"nested": [9, null, true]})));
    assert_eq!(first, order(json!(0)));
    assert!(first.contains(&"T/B.x".to_string()));
}

#[test]
fn an_operation_id_is_answered_once() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let op = Operation { id: "o-1".into(), request: json!({"cmd": "pause"}) };
    let pause = Change::Pause { modules: vec!["A".into()], paused: true };
    let first = s.control(Some(&op), &pause, json!({"done": 1})).unwrap();
    let resume = Change::Pause { modules: vec!["A".into()], paused: false };
    s.control(None, &resume, json!(null)).unwrap();
    // A late repetition returns the old answer and does not pause again.
    let again = s.control(Some(&op), &pause, json!({"done": 2})).unwrap();
    assert_eq!((first.repeated, again.repeated, &again.result), (false, true, &first.result));
    assert!(!s.snapshot("A").unwrap().paused);
    let reused = Operation { request: json!({"cmd": "other"}), ..op.clone() };
    assert!(matches!(s.control(Some(&reused), &pause, json!(0)), Err(StoreError::Refused(_))));
    // A failed change leaves no record.
    let op = Operation { id: "o-2".into(), request: json!({}) };
    let wrong = Change::Pause { modules: vec!["Z".into()], paused: true };
    assert!(s.control(Some(&op), &wrong, json!(0)).is_err());
    assert_eq!(s.operation("o-2").unwrap(), None);
}

#[test]
fn an_observed_process_change_can_only_replace_its_own_acceptance() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let op = Operation { id: "once".into(), request: json!({"cmd":"restart-module"}) };
    let pending = json!({"pending":true, "previousGen":1});
    let observed = json!({"gen":2});
    s.control(Some(&op), &Change::Note, pending.clone()).unwrap();
    let wrong = Operation { request: json!({"cmd":"other"}), ..op.clone() };
    assert!(s.finish_operation(&wrong, &pending, &observed).is_err());
    s.finish_operation(&op, &pending, &observed).unwrap();
    assert!(s.finish_operation(&op, &pending, &json!({"gen":3})).is_err());
    assert!(s.finish_operation(&op, &observed, &json!({"gen":3})).is_err());
    let again = s.control(Some(&op), &Change::Note, pending).unwrap();
    assert!(again.repeated);
    assert_eq!(again.result, observed);
}

#[test]
fn a_damaged_file_is_not_opened() {
    for damage in [
        "UPDATE meta SET value = '99' WHERE key = 'schema'",
        "UPDATE meta SET value = '{\"queueItems\":0}' WHERE key = 'limits'",
        "UPDATE hub SET head = head + 1 WHERE name = 'H'",
        "DELETE FROM message",
        "UPDATE message SET module = 'missing'; UPDATE delivery SET module = 'missing'",
        "DELETE FROM subscription WHERE port = 'D.p'",
        "UPDATE subscription SET consumed = received + 1",
        "DELETE FROM module WHERE name = 'B'",
    ] {
        let dir = Scratch::new();
        let mut s = create(&dir, &fixture(), &small());
        offer(&mut s, "A", "x", 1).unwrap();
        settle(&mut s);
        drop(s);
        let db = rusqlite::Connection::open(dir.file()).unwrap();
        db.execute_batch(damage).unwrap();
        assert!(db.changes() > 0);
        drop(db);
        assert!(matches!(Store::open(&dir.file()), Err(StoreError::Corrupt(_))), "{damage}");
    }
}

#[test]
fn reopening_after_every_exchange_preserves_each_delivery() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let reopen = |store: Store| {
        drop(store);
        Store::open(&dir.file()).unwrap()
    };
    // Each x publication has two readers, each y publication has one.
    for round in 0..4 {
        let first = round * 4;
        for offset in [0, 2] {
            offer(&mut s, "A", "x", first + offset).unwrap();
            offer(&mut s, "A", "y", first + offset + 1).unwrap();
        }
        for offset in 0..4 {
            let even = offset % 2 == 0;
            assert_eq!(step(&mut s, "A"), if even { "T/A.x" } else { "T/A.y" });
            s = reopen(s);
            assert_eq!(step(&mut s, "C"), if even { "R/H/C.p" } else { "R/J/C.q" });
            s = reopen(s);
            let original = consume(&mut s, "C", if even { "p" } else { "q" });
            assert_eq!(original.message, message(first + offset));
            if even {
                assert_eq!(step(&mut s, "D"), "R/H/D.p");
                s = reopen(s);
                let second = consume(&mut s, "D", "p");
                assert_eq!(second.message, original.message);
                assert_eq!(second.reference, original.reference);
            }
        }
    }
    assert_eq!(s.levels().unwrap().positions["H"], 8);
    assert_eq!(s.levels().unwrap().positions["J"], 8);
    for module in ["A", "C", "D"] {
        assert_eq!(step(&mut s, module), "idle");
        assert!(s.snapshot(module).unwrap().ready.is_empty());
    }
    s.audit().unwrap();
}
