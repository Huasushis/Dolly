mod common;
use common::*;
use dolly_store::{Change, Commit, Store, StoreError};
use dolly_wire::ErrorCode;
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn write(s: &mut Store, name: &str, port: &str, value: Value) -> Commit {
    let c = Commit { current: BTreeMap::from([(port.into(), value)]), ..next(s, name) };
    s.commit(name, &c).unwrap();
    c
}

fn rewire(s: &mut Store, change: impl FnOnce(&mut Value)) {
    let mut g = serde_json::to_value(s.graph()).unwrap();
    g["rev"] = json!(s.graph().rev + 1);
    change(&mut g);
    let g = graph(g);
    let edit = Change::Reconnect {
        base: s.cfg(),
        configuration: Value::Null,
        limits: s.limits().clone(),
        identities: identities(&g),
        graph: Box::new(g),
        discard: false,
    };
    s.control(None, &edit, Value::Null).unwrap();
}

#[test]
fn values_are_not_consumed_or_queued_and_have_local_sources() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let first = write(&mut s, "A", "x", json!(19));
    assert!(s.commit("A", &first).unwrap().repeated);
    let mut changed = first.clone();
    changed.current.insert("x".into(), json!(21));
    assert!(
        matches!(s.commit("A",&changed),Err(StoreError::Rejected(r)) if r.code==ErrorCode::Conflict)
    );
    write(&mut s, "A", "x", json!(20));
    write(&mut s, "A", "x", json!(21));
    assert!(s.current("C", "p").unwrap().is_empty());
    assert_eq!(step(&mut s, "A"), "V/A.x");
    let before = s.current("C", "p").unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(&*before[0].body, "21");
    assert_eq!(s.current("C", "p").unwrap(), before);
    assert_ne!(s.current("D", "p").unwrap()[0].source, before[0].source);
    assert!(s.snapshot("C").unwrap().ready.is_empty());
    write(&mut s, "A", "x", json!(21));
    assert_eq!(step(&mut s, "A"), "idle");
    write(&mut s, "A", "x", json!(22));
    write(&mut s, "A", "x", json!(21));
    assert_eq!(step(&mut s, "A"), "idle");
    assert_eq!(s.current("C", "p").unwrap(), before);
    write(&mut s, "A", "y", json!(21));
    assert_eq!(step(&mut s, "A"), "V/A.y");
    let other = s.current("C", "q").unwrap();
    assert_eq!(other[0].source.module, before[0].source.module);
    assert_ne!(other[0].source.output, before[0].source.output);
    write(&mut s, "B", "x", json!(21));
    step(&mut s, "B");
    let both = s.current("C", "p").unwrap();
    assert_eq!(both.len(), 2);
    assert_ne!(both[0].source.module, both[1].source.module);
    assert!(s.levels().unwrap().is_drained());
    offer(&mut s, "A", "x", 5).unwrap();
    assert_eq!(step(&mut s, "A"), "T/A.x");
    assert_eq!(step(&mut s, "C"), "R/H/C.p");
    let message = consume(&mut s, "C", "p");
    assert_eq!(message.source, before[0].source);
    write(&mut s, "B", "x", Value::Null);
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    assert_eq!(s.current("C", "p").unwrap(), both);
    assert_eq!(step(&mut s, "B"), "V/B.x");
    assert_eq!(s.current("C", "p").unwrap(), before);
    s.audit().unwrap();
}

#[test]
fn late_reader_disconnect_and_removing_a_port() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    rewire(&mut s, |g| g["hubs"]["H"]["to"] = json!(["D.p"]));
    write(&mut s, "A", "x", json!({"reading":21}));
    step(&mut s, "A");
    assert!(s.current("C", "p").unwrap().is_empty());
    rewire(&mut s, |g| g["hubs"]["H"]["to"] = json!(["C.p", "D.p"]));
    assert_eq!(s.current("C", "p").unwrap().len(), 1);
    assert_eq!(s.current("C", "q").unwrap().len(), 0);
    rewire(&mut s, |g| {
        g["hubs"]["H"]["from"] = json!(["B.x"]);
        g["ports"]["A"]["out"] = json!(["y"]);
    });
    rewire(&mut s, |g| {
        g["hubs"]["H"]["from"] = json!(["B.x", "A.x"]);
        g["ports"]["A"]["out"] = json!(["x", "y"]);
    });
    assert!(s.current("C", "p").unwrap().is_empty());
    let mut c = next(&s, "A");
    c.current.insert("x".into(), json!(42));
    c.current.insert("undeclared".into(), json!(0));
    assert!(matches!(s.commit("A",&c), Err(StoreError::Rejected(r)) if r.code==ErrorCode::Denied));
    assert!(!s.can_exchange("A"));
    s.audit().unwrap();
}

#[test]
fn an_unconnected_output_can_be_read_later_and_oversized_updates_are_atomic() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    rewire(&mut s, |g| g["hubs"]["H"]["from"] = json!(["B.x"]));
    write(&mut s, "A", "x", json!(false));
    assert!(!s.can_exchange("A"));
    assert!(s.current("C", "p").unwrap().is_empty());
    rewire(&mut s, |g| g["hubs"]["H"]["from"] = json!(["A.x", "B.x"]));
    let values = s.current("C", "p").unwrap();
    assert_eq!(&*values[0].body, "false");
    let mut oversized = next(&s, "A");
    oversized.current.insert("x".into(), json!("x".repeat(140000)));
    oversized.current.insert("y".into(), json!("x".repeat(140000)));
    assert!(
        matches!(s.commit("A",&oversized),Err(StoreError::Rejected(r)) if r.code==ErrorCode::TooLarge)
    );
    assert_eq!(s.current("C", "p").unwrap(), values);
    assert!(!s.can_exchange("A"));
    let c = next(&s, "A");
    s.start_generation("A").unwrap();
    let stale = Commit { current: [("x".into(), Value::Null)].into(), ..c };
    assert!(
        matches!(s.commit("A",&stale),Err(StoreError::Rejected(r)) if r.code==ErrorCode::Fenced)
    );
    s.audit().unwrap();
}
