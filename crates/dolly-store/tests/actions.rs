//! Requests of operators to modules.

mod common;
use common::*;
use dolly_store::{Change, Commit, Operation, Store, StoreError};
use dolly_wire::ErrorCode;
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn request(
    s: &mut Store,
    id: &str,
    module: &str,
    within: Option<u64>,
) -> Result<Value, StoreError> {
    let request = json!({"do": id});
    let change = Change::Request {
        module: module.into(),
        action: "tidy".into(),
        values: json!({"deep": true}),
        within,
    };
    let operation = Operation { id: id.into(), request };
    s.control(Some(&operation), &change, json!({})).map(|o| o.result)
}

fn carry_out(s: &mut Store, module: &str) -> Commit {
    let token = s.action(module).unwrap().token.clone();
    let c = Commit { take: Some(token), ..next(s, module) };
    s.commit(module, &c).unwrap();
    c
}

#[test]
fn an_action_is_carried_out_once_and_in_order() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    assert_eq!(request(&mut s, "one", "C", None).unwrap(), json!({"number": 1}));
    assert_eq!(request(&mut s, "one", "C", None).unwrap(), json!({"number": 1}), "repeated");
    request(&mut s, "two", "C", None).unwrap();
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    s.audit().unwrap();
    let values = json!({"deep": true});
    assert_eq!(s.waiting_actions().collect::<Vec<_>>(), [("C", "tidy", &values); 2]);
    let first = s.action("C").unwrap();
    assert_eq!((first.requested.name.as_str(), first.requested.number), ("tidy", 1));
    assert_eq!(first.requested.values, json!({"deep": true}));
    assert!(s.action("D").is_none());
    // Nobody else can take it, and only the first can be taken.
    let stolen = Commit { take: Some(first.token.clone()), ..next(&s, "D") };
    assert_eq!(code(s.commit("D", &stolen)), ErrorCode::NotHead);
    let c = carry_out(&mut s, "C");
    assert_eq!(s.waiting_actions().collect::<Vec<_>>(), [("C", "tidy", &values)]);
    assert!(s.commit("C", &c).unwrap().repeated);
    assert_eq!(s.action("C").unwrap().requested.number, 2);
    let again = Commit { take: c.take, ..next(&s, "C") };
    assert_eq!(code(s.commit("C", &again)), ErrorCode::NotHead);
    let done = s.action_records(Some(1), 10).unwrap().remove(0);
    assert_eq!((done.state.as_str(), done.version), ("done", Some(1)));
    assert_eq!(s.action_records(None, 10).unwrap()[0].state, "waiting");
    s.audit().unwrap();
}

#[test]
fn a_delivered_action_cannot_expire_after_a_restart() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    request(&mut s, "first", "C", Some(60)).unwrap();
    request(&mut s, "second", "C", Some(0)).unwrap();
    let first = s.action("C").unwrap();
    assert!(first.can_expire());
    assert!(!s.acknowledge_action("C", "unknown").unwrap());
    assert!(s.action("C").unwrap().can_expire());
    assert!(s.acknowledge_action("C", &first.token).unwrap());
    assert!(s.acknowledge_action("C", &first.token).unwrap());
    assert!(!s.action("C").unwrap().can_expire());
    s.audit().unwrap();
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    s.start_generation("C").unwrap();
    assert!(!s.action("C").unwrap().can_expire());
    assert_eq!(s.action("C").unwrap().token, first.token);
    carry_out(&mut s, "C");
    assert!(!s.acknowledge_action("C", &first.token).unwrap());
    assert_eq!(s.expire_actions(&BTreeSet::new()).unwrap(), ["C"]);
    assert!(s.action("C").is_none());
    s.audit().unwrap();
}

#[test]
fn a_one_second_deadline_allows_at_least_one_full_second() {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let before = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    request(&mut s, "soon", "C", Some(1)).unwrap();
    drop(s);
    let db = rusqlite::Connection::open(dir.file()).unwrap();
    let expires: i64 = db.query_row("SELECT expires FROM action", [], |r| r.get(0)).unwrap();
    assert!(Duration::from_secs(expires as u64) >= before + Duration::from_secs(1));
    // The same column in an older file already held whole seconds.
    db.execute("UPDATE action SET expires = 1", []).unwrap();
    drop(db);
    let mut s = Store::open(&dir.file()).unwrap();
    assert_eq!(s.next_expiry(), Some(Duration::ZERO));
    assert_eq!(s.expire_actions(&BTreeSet::new()).unwrap(), ["C"]);
    s.audit().unwrap();
}

#[test]
fn an_action_expiry_must_fit_in_the_database() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    for seconds in [i64::MAX as u64, u64::MAX] {
        assert!(matches!(
            request(&mut s, "later", "C", Some(seconds)),
            Err(StoreError::Refused(_))
        ));
    }
    assert!(s.action("C").is_none());
    s.audit().unwrap();
}

#[test]
fn actions_expire_and_are_limited() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    request(&mut s, "late", "C", Some(0)).unwrap();
    request(&mut s, "good", "C", Some(3600)).unwrap();
    let nobody = BTreeSet::new();
    assert_eq!(s.next_expiry().unwrap().as_secs(), 0);
    assert_eq!(s.expire_actions(&nobody).unwrap(), ["C"]);
    assert!(s.expire_actions(&nobody).unwrap().is_empty());
    assert!(s.next_expiry().unwrap().as_secs() > 3000);
    s.audit().unwrap();
    assert_eq!(s.action("C").unwrap().requested.number, 2);
    assert_eq!(s.action_records(Some(1), 1).unwrap()[0].state, "expired");
    for n in 0..15 {
        request(&mut s, &format!("n{n}"), "C", None).unwrap();
    }
    assert!(matches!(request(&mut s, "last", "C", None), Err(StoreError::Refused(_))));
    assert!(matches!(request(&mut s, "x", "Nobody", None), Err(StoreError::Refused(_))));
    // What a process already knows does not expire any more.
    request(&mut s, "known", "D", Some(0)).unwrap();
    request(&mut s, "unknown", "D", Some(0)).unwrap();
    assert_eq!(s.expire_actions(&BTreeSet::from(["D".into()])).unwrap(), ["D"]);
    assert!(s.expire_actions(&nobody).unwrap().is_empty());
    s.audit().unwrap();
    carry_out(&mut s, "D");
    assert!(s.action("D").is_none());
    // An action does not take the place of messages.
    offer(&mut s, "A", "x", 1).unwrap();
    settle(&mut s);
    consume(&mut s, "C", "p");
    s.audit().unwrap();
}
