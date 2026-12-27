//! The virtual clock in fault-injection builds keeps boundary tests independent
//! of the speed of the host and its filesystem.
#![cfg(feature = "fault-injection")]

mod common;
use common::*;
use dolly_graph::Graph;
use dolly_store::{Change, Commit, Fault, Obstacle, Store, StoreError};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::time::Duration;

fn pair(burst: u64, period_ms: u64) -> Graph {
    graph(json!({
        "rev": 1,
        "ports": {
            "A": {"in":["i"],"out":["o","notice"]},
            "B": {"in":["i"],"out":["o"]},
            "C": {"in":["copy","notice"],"out":[]}
        },
        "hubs": {
            "H": {"from":["A.o"],"to":["B.i"],"capacity":1},
            "G": {"from":["B.o"],"to":["A.i"],"capacity":1},
            "C": {"from":["A.o"],"to":["C.copy"],"capacity":1},
            "N": {"from":["A.notice"],"to":["C.notice"],"capacity":1}
        },
        "feedback":[{"members":["B","A"],"pace":{"burst":burst,"period_ms":period_ms}}]
    }))
}

fn at(s: &mut Store, milliseconds: u64) {
    s.set_pacing_time(Duration::from_millis(milliseconds));
}

fn balance(s: &Store) -> (u64, u64, u64) {
    let levels = s.levels().unwrap();
    let b = &levels.paced[0];
    assert_eq!(b.members, ["A", "B"]);
    (b.available, b.retry_ms, b.published)
}

fn pause(s: &mut Store, module: &str, paused: bool) {
    let change = Change::Pause { modules: vec![module.into()], paused };
    s.control(None, &change, Value::Null).unwrap();
}

fn edit(s: &mut Store, change: impl FnOnce(&mut Value)) -> dolly_store::Result<()> {
    let mut g = serde_json::to_value(s.graph()).unwrap();
    g["rev"] = json!(s.graph().rev + 1);
    change(&mut g);
    let g = graph(g);
    let request = Change::Reconnect {
        base: s.cfg(),
        configuration: Value::Null,
        limits: s.limits().clone(),
        identities: identities(&g),
        graph: Box::new(g),
        discard: false,
    };
    s.control(None, &request, Value::Null).map(drop)
}

// Send the only waiting message, receive it and queue the reply in the
// same step as consumption. A.o also has a reader outside the loop.
fn transfer(s: &mut Store, n: u64) {
    let (sender, receiver, hub) = if n % 2 == 0 { ("A", "B", "H") } else { ("B", "A", "G") };
    assert_eq!(step(s, sender), format!("T/{sender}.o"));
    if sender == "A" {
        assert_eq!(step(s, "C"), "R/C/C.copy");
        assert_eq!(consume(s, "C", "copy").message, message(n));
    }
    assert_eq!(step(s, receiver), format!("R/{hub}/{receiver}.i"));
    let head = s.head(receiver, "i").unwrap().unwrap();
    assert_eq!(head.message, message(n));
    let c = Commit {
        take: Some(head.token.clone()),
        send: Some(("o".into(), message(n + 1))),
        ..next(s, receiver)
    };
    s.commit(receiver, &c).unwrap();
    assert!(s.commit(receiver, &c).unwrap().repeated);
}

#[test]
fn two_way_traffic_resumes_at_the_boundary_and_idle_credit_is_capped() {
    let dir = Scratch::new();
    let mut s = create(&dir, &pair(4, 10), &small());
    at(&mut s, 0);
    assert_eq!(s.next_paced_exchange(), None);
    offer(&mut s, "A", "o", 0).unwrap();
    for n in 0..4 {
        transfer(&mut s, n);
    }
    assert_eq!(balance(&s), (0, 10, 4));
    assert_eq!(s.levels().unwrap().positions["C"], 2);
    assert_eq!(step(&mut s, "A"), "idle");
    at(&mut s, 9);
    assert_eq!(s.next_paced_exchange(), Some(Duration::from_millis(1)));
    assert!(matches!(s.blocked()["A.o"][0], Obstacle::Pace { retry_ms: 1, .. }));
    s.settle_pacing().unwrap();
    drop(s);

    let mut s = Store::open(&dir.file()).unwrap();
    at(&mut s, 0);
    assert_eq!(balance(&s), (0, 1, 4));
    s.set_pacing_time(Duration::from_nanos(999_999));
    assert_eq!(s.next_paced_exchange(), Some(Duration::from_nanos(1)));
    assert_eq!(balance(&s), (0, 1, 4));
    at(&mut s, 0);
    assert_eq!(s.next_paced_exchange(), Some(Duration::from_nanos(1)));
    assert_eq!(step(&mut s, "A"), "idle");
    at(&mut s, 1);
    let mut sent = 4;
    transfer(&mut s, sent);
    sent += 1;
    for elapsed in 1..=1000 {
        at(&mut s, 1 + elapsed);
        if !s.ready_paced_modules().is_empty() {
            transfer(&mut s, sent);
            sent += 1;
        }
        assert_eq!(sent, 5 + elapsed / 10);
    }
    assert_eq!(balance(&s), (0, 10, 105));
    s.set_pacing_time(Duration::MAX);
    for n in sent..sent + 4 {
        transfer(&mut s, n);
    }
    assert_eq!(balance(&s), (0, 10, 109));
    assert!(s.ready_paced_modules().is_empty());
    s.audit().unwrap();
}

#[test]
fn observation_never_writes_and_paused_or_capacity_blocked_work_needs_no_timer() {
    let dir = Scratch::new();
    let mut s = create(&dir, &pair(1, 60), &small());
    at(&mut s, 0);
    offer(&mut s, "A", "o", 1).unwrap();
    assert_eq!(step(&mut s, "A"), "T/A.o");
    offer(&mut s, "A", "o", 2).unwrap();
    assert_eq!(s.next_paced_exchange(), None);
    assert_eq!(step(&mut s, "B"), "R/H/B.i");
    assert_eq!(s.next_paced_exchange(), None, "the copy still has no space");
    assert_eq!(step(&mut s, "C"), "R/C/C.copy");
    pause(&mut s, "A", true);
    assert_eq!(s.next_paced_exchange(), None);
    pause(&mut s, "A", false);
    let db = Connection::open(dir.file()).unwrap();
    let version = || db.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0)).unwrap();
    let previous = version();
    for t in 0..60 {
        at(&mut s, t);
        assert!(!s.can_exchange("A"));
        assert_eq!(s.next_paced_exchange(), Some(Duration::from_millis(60 - t)));
        assert_eq!(balance(&s), (0, 60 - t, 1));
        assert!(matches!(s.blocked()["A.o"][0], Obstacle::Pace { .. }));
        assert_eq!(step(&mut s, "A"), "idle");
    }
    assert_eq!(previous, version());
    let refill = Change::Refill { members: vec!["B".into(), "A".into()], budget: 1 };
    assert!(matches!(s.control(None, &refill, Value::Null), Err(StoreError::Refused(_))));
    assert_eq!(balance(&s), (0, 1, 1));
    offer(&mut s, "A", "notice", 3).unwrap();
    assert_eq!(step(&mut s, "A"), "T/A.notice");
    assert_eq!(balance(&s), (0, 1, 1));
    at(&mut s, 60);
    assert_eq!(s.ready_paced_modules(), ["A"]);
    assert_eq!(step(&mut s, "A"), "T/A.o");
    assert_eq!(balance(&s), (0, 60, 2));
    assert_eq!(s.next_paced_exchange(), None);
    s.audit().unwrap();
}

#[test]
fn changing_connections_and_rates_preserves_credit_without_resetting_the_burst() {
    let dir = Scratch::new();
    let mut s = create(&dir, &pair(1, 10), &small());
    at(&mut s, 0);
    offer(&mut s, "A", "o", 0).unwrap();
    transfer(&mut s, 0);
    at(&mut s, 9);
    let rate = |v: &mut Value| v["feedback"][0]["pace"] = json!({"burst":4,"period_ms":20});
    s.inject(Some(Fault { step: 1, abort: false }));
    assert!(matches!(edit(&mut s, rate), Err(StoreError::Injected)));
    s.inject(None);
    assert_eq!(balance(&s), (0, 1, 1));
    s.audit().unwrap();
    edit(&mut s, rate).unwrap();
    assert_eq!(balance(&s), (0, 2, 1));
    at(&mut s, 10);
    edit(&mut s, |v| {
        v["feedback"][0]["members"] = json!(["A", "B"]);
        v["hubs"]["N"]["capacity"] = json!(3);
    })
    .unwrap();
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    at(&mut s, 0);
    assert_eq!(balance(&s), (0, 1, 1));
    at(&mut s, 1);
    transfer(&mut s, 1);
    at(&mut s, 66);
    assert_eq!(balance(&s), (3, 0, 2));
    edit(&mut s, |v| v["feedback"][0]["pace"]["burst"] = json!(1)).unwrap();
    assert_eq!(balance(&s), (1, 0, 2));
    transfer(&mut s, 2);
    assert_eq!(balance(&s), (0, 20, 3));
    s.audit().unwrap();
}

#[test]
fn a_finite_loop_only_switches_policy_explicitly() {
    let dir = Scratch::new();
    let mut g = serde_json::to_value(pair(2, 10)).unwrap();
    g["feedback"] = json!([{"members":["A","B"],"budget":1}]);
    let mut s = create(&dir, &graph(g), &small());
    offer(&mut s, "A", "o", 0).unwrap();
    transfer(&mut s, 0);
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    at(&mut s, 1_000_000);
    edit(&mut s, |v| v["hubs"]["N"]["capacity"] = json!(4)).unwrap();
    assert_eq!(s.levels().unwrap().loops[0].1, 0);
    assert!(s.levels().unwrap().paced.is_empty());
    assert!(matches!(s.blocked()["B.o"][0], Obstacle::Budget { .. }));
    edit(&mut s, |v| {
        v["feedback"] = json!([{"members":["A","B"],"pace":{"burst":1,"period_ms":10}}])
    })
    .unwrap();
    assert!(s.levels().unwrap().loops.is_empty());
    transfer(&mut s, 1);
    assert_eq!(balance(&s), (0, 10, 1));
    edit(&mut s, |v| v["feedback"] = json!([{"members":["A","B"],"budget":2}])).unwrap();
    drop(s);
    let s = Store::open(&dir.file()).unwrap();
    assert_eq!(s.levels().unwrap().loops[0].1, 2);
    assert!(s.levels().unwrap().paced.is_empty());
    s.audit().unwrap();
}

#[test]
fn malformed_or_missing_saved_balances_are_refused_instead_of_granting_fresh_tokens() {
    for sql in [
        "DELETE FROM meta WHERE key='pace/A,B'",
        "UPDATE meta SET value=json_set(value,'$.available',3) WHERE key='pace/A,B'",
        "UPDATE meta SET value=json_set(value,'$.version',2) WHERE key='pace/A,B'",
        "UPDATE meta SET value=json_set(value,'$.published',1) WHERE key='pace/A,B'",
        "UPDATE meta SET value=json_set(value,'$.carry_ns',1) WHERE key='pace/A,B'",
        "UPDATE meta SET value=json_set(value,'$.pace.period_ms',9) WHERE key='pace/A,B'",
    ] {
        let dir = Scratch::new();
        drop(create(&dir, &pair(2, 10), &small()));
        let db = Connection::open(dir.file()).unwrap();
        assert_eq!(db.execute(sql, []).unwrap(), 1);
        drop(db);
        assert!(matches!(Store::open(&dir.file()), Err(StoreError::Corrupt(_))));
    }
}

fn competitors() -> Graph {
    graph(json!({
        "rev":1,
        "ports":{
            "A":{"in":["i"],"out":["o"]},
            "B":{"in":["i"],"out":["o"]},
            "X":{"in":["a","b"],"out":["o"]}
        },
        "hubs":{
            "Z":{"from":["A.o"],"to":["X.a"],"capacity":1},
            "J":{"from":["B.o"],"to":["X.b"],"capacity":1},
            "K":{"from":["X.o"],"to":["A.i","B.i"],"capacity":1}
        },
        "feedback":[{"members":["A","B","X"],"pace":{"burst":1,"period_ms":10}}]
    }))
}

#[test]
fn senders_share_each_token_in_rotation_even_if_the_first_one_always_asks_first() {
    let dir = Scratch::new();
    let mut s = create(&dir, &competitors(), &small());
    at(&mut s, 0);
    for name in ["A", "B"] {
        offer(&mut s, name, "o", 0).unwrap();
    }
    for n in 0..100 {
        if n == 3 {
            drop(s);
            s = Store::open(&dir.file()).unwrap();
            at(&mut s, 0);
            assert!(s.ready_paced_modules().is_empty());
        }
        at(&mut s, if n < 3 { 10 * n } else { 10 * (n - 2) });
        let (winner, input) = if n % 2 == 0 { ("A", "a") } else { ("B", "b") };
        assert_eq!(s.ready_paced_modules(), [winner]);
        for sender in ["A", "B"] {
            let expected =
                if sender == winner { format!("T/{sender}.o") } else { "idle".to_string() };
            assert_eq!(step(&mut s, sender), expected);
        }
        assert!(step(&mut s, "X").starts_with("R/"));
        consume(&mut s, "X", input);
        offer(&mut s, winner, "o", n as i64).unwrap();
    }
    let levels = s.levels().unwrap();
    assert_eq!((levels.positions["Z"], levels.positions["J"]), (50, 50));
    assert_eq!(levels.paced[0].published, 100);
    s.audit().unwrap();
}

#[test]
fn rotation_skips_a_full_route_or_a_paused_sender() {
    let dir = Scratch::new();
    let mut s = create(&dir, &competitors(), &small());
    at(&mut s, 0);
    offer(&mut s, "A", "o", 0).unwrap();
    assert_eq!(step(&mut s, "A"), "T/A.o");
    offer(&mut s, "A", "o", 1).unwrap();
    assert_eq!(s.next_paced_exchange(), None);
    for n in 1..=3 {
        offer(&mut s, "B", "o", n).unwrap();
        assert_eq!(s.next_paced_exchange(), Some(Duration::from_millis(10)));
        at(&mut s, 10 * n as u64);
        assert_eq!(s.ready_paced_modules(), ["B"]);
        assert_eq!(step(&mut s, "B"), "T/B.o");
        if n == 1 {
            // Keep A's hub full so the second token can go to B again.
            assert_eq!(step(&mut s, "X"), "R/J/X.b");
            consume(&mut s, "X", "b");
        } else if n == 2 {
            assert_eq!(step(&mut s, "X"), "R/Z/X.a");
            assert_eq!(step(&mut s, "X"), "R/J/X.b");
            consume(&mut s, "X", "b");
            pause(&mut s, "A", true);
        }
    }
    at(&mut s, 40);
    assert!(s.ready_paced_modules().is_empty());
    pause(&mut s, "A", false);
    assert_eq!(s.ready_paced_modules(), ["A"]);
    assert_eq!(step(&mut s, "A"), "T/A.o");
    s.audit().unwrap();
}

#[test]
fn ready_groups_do_not_hide_a_different_groups_future_deadline() {
    let dir = Scratch::new();
    let mut g = serde_json::to_value(pair(1, 10)).unwrap();
    g["ports"]["D"] = json!({"in":["i"],"out":["o"]});
    g["hubs"]["D"] = json!({"from":["D.o"],"to":["D.i"],"capacity":1});
    g["feedback"]
        .as_array_mut()
        .unwrap()
        .push(json!({"members":["D"],"pace":{"burst":1,"period_ms":30}}));
    let mut s = create(&dir, &graph(g), &small());
    at(&mut s, 0);
    offer(&mut s, "A", "o", 0).unwrap();
    transfer(&mut s, 0);
    offer(&mut s, "D", "o", 0).unwrap();
    assert_eq!(step(&mut s, "D"), "T/D.o");
    assert_eq!(step(&mut s, "D"), "R/D/D.i");
    consume(&mut s, "D", "i");
    offer(&mut s, "D", "o", 1).unwrap();
    assert_eq!(s.next_paced_exchange(), Some(Duration::from_millis(10)));
    at(&mut s, 11);
    assert_eq!(s.ready_paced_modules(), ["B"]);
    assert_eq!(s.next_paced_exchange(), Some(Duration::from_millis(19)));
    at(&mut s, 30);
    assert_eq!(s.ready_paced_modules(), ["B", "D"]);
    assert_eq!(s.next_paced_exchange(), None);
    s.audit().unwrap();
}

#[test]
fn waiting_for_a_database_writer_cannot_earn_an_extra_burst() {
    let dir = Scratch::new();
    let period = Duration::from_millis(300);
    let mut s = create(&dir, &pair(1, 300), &small());
    offer(&mut s, "A", "o", 0).unwrap();
    let mut db = Connection::open(dir.file()).unwrap();
    let lock = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
    let (ready, started) = std::sync::mpsc::sync_channel(0);
    let writer = std::thread::spawn(move || {
        ready.send(()).unwrap();
        assert_eq!(step(&mut s, "A"), "T/A.o");
        Duration::from_millis(balance(&s).1)
    });
    started.recv().unwrap();
    std::thread::sleep(period + Duration::from_millis(50));
    let released = std::time::Instant::now();
    lock.rollback().unwrap();
    let wait = writer.join().unwrap();
    // Even a delayed test thread can account for time after unlocking.
    assert!(wait + released.elapsed() >= period);
}

#[test]
fn inspecting_and_reconfiguring_offline_earns_no_tokens() {
    let dir = Scratch::new();
    let mut s = create(&dir, &pair(1, 5), &small());
    at(&mut s, 0);
    offer(&mut s, "A", "o", 0).unwrap();
    transfer(&mut s, 0);
    at(&mut s, 2);
    s.settle_pacing().unwrap();
    drop(s);

    let mut offline = Store::open_offline(&dir.file()).unwrap();
    std::thread::sleep(Duration::from_millis(25));
    assert_eq!(balance(&offline), (0, 3, 1));
    edit(&mut offline, |g| g["hubs"]["N"]["capacity"] = json!(2)).unwrap();
    drop(offline);
    let mut s = Store::open_offline(&dir.file()).unwrap();
    assert_eq!(balance(&s), (0, 3, 1));
    s.start_pacing();
    std::thread::sleep(Duration::from_millis(15));
    assert_eq!(balance(&s), (1, 0, 1));
    assert_eq!(step(&mut s, "B"), "T/B.o");
    s.audit().unwrap();
}

#[test]
fn waiting_to_change_a_rate_earns_credit_at_the_old_rate() {
    let dir = Scratch::new();
    let mut s = create(&dir, &pair(1, 86_400_000), &small());
    offer(&mut s, "A", "o", 0).unwrap();
    transfer(&mut s, 0);
    let mut db = Connection::open(dir.file()).unwrap();
    let lock = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
    let (ready, started) = std::sync::mpsc::sync_channel(0);
    let worker = std::thread::spawn(move || {
        ready.send(()).unwrap();
        edit(&mut s, |g| g["feedback"][0]["pace"]["period_ms"] = json!(200)).unwrap();
        Duration::from_millis(balance(&s).1)
    });
    started.recv().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let released = std::time::Instant::now();
    lock.rollback().unwrap();
    let wait = worker.join().unwrap();
    assert!(wait + released.elapsed() >= Duration::from_millis(199));
}

#[test]
fn replacing_a_value_uses_one_turn_and_does_not_discard_an_event() {
    let dir = Scratch::new();
    let mut s = create(&dir, &pair(1, 10), &small());
    at(&mut s, 0);
    let put = |s: &mut Store, n: u64| {
        let c = Commit { current: [("o".into(), json!(n))].into(), ..next(s, "A") };
        s.commit("A", &c).unwrap();
    };
    put(&mut s, 1);
    assert_eq!(step(&mut s, "A"), "V/A.o");
    assert_eq!(balance(&s), (0, 10, 1));
    put(&mut s, 2);
    put(&mut s, 3);
    assert_eq!(s.levels().unwrap().pending_values, ["A.o"]);
    assert!(!s.levels().unwrap().is_drained());
    assert!(matches!(s.blocked()["A.o"][0], Obstacle::Pace { .. }));
    assert_eq!(&*s.current("B", "i").unwrap()[0].body, "1");
    assert_eq!(s.next_paced_exchange(), Some(Duration::from_millis(10)));
    pause(&mut s, "A", true);
    at(&mut s, 10);
    assert_eq!(step(&mut s, "A"), "paused");
    pause(&mut s, "A", false);
    assert_eq!(step(&mut s, "A"), "V/A.o");
    assert_eq!(balance(&s), (0, 10, 2));
    assert_eq!(&*s.current("B", "i").unwrap()[0].body, "3");
    assert_eq!(&*s.current("C", "copy").unwrap()[0].body, "3");
    // A newer value cannot overtake or erase the queued message.
    offer(&mut s, "A", "o", 7).unwrap();
    put(&mut s, 4);
    pause(&mut s, "B", true);
    at(&mut s, 20);
    assert_eq!(step(&mut s, "A"), "T/A.o");
    at(&mut s, 30);
    assert_eq!(step(&mut s, "A"), "V/A.o");
    assert!(s.current("B", "i").unwrap().is_empty());
    pause(&mut s, "B", false);
    assert_eq!(&*s.current("B", "i").unwrap()[0].body, "4");
    assert_eq!(step(&mut s, "B"), "R/H/B.i");
    assert_eq!(consume(&mut s, "B", "i").message, message(7));
    assert_eq!(balance(&s), (0, 10, 4));
    s.audit().unwrap();
}

#[test]
fn finite_credit_also_bounds_current_changes() {
    let dir = Scratch::new();
    let mut g = serde_json::to_value(pair(1, 10)).unwrap();
    g["feedback"] = json!([{"members":["A","B"],"budget":1}]);
    let mut s = create(&dir, &graph(g), &small());
    for n in 1..=2 {
        let c = Commit { current: [("o".into(), json!(n))].into(), ..next(&s, "A") };
        s.commit("A", &c).unwrap();
        assert_eq!(step(&mut s, "A"), if n == 1 { "V/A.o" } else { "idle" });
    }
    assert!(matches!(s.blocked()["A.o"][0], Obstacle::Budget { .. }));
    assert_eq!(s.levels().unwrap().loops[0].1, 0);
    s.control(
        None,
        &Change::Refill { members: vec!["A".into(), "B".into()], budget: 1 },
        Value::Null,
    )
    .unwrap();
    assert_eq!(step(&mut s, "A"), "V/A.o");
    assert_eq!(&*s.current("B", "i").unwrap()[0].body, "2");
}
