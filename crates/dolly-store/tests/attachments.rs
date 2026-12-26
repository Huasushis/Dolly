//! Attachments: who may read them, and that they disappear.

mod common;
use common::*;
use dolly_store::{CHUNK, Commit, Limits, Store};
use dolly_wire::ErrorCode;
use serde_json::json;

fn contents(bytes: usize) -> Vec<u8> {
    (0..bytes).map(|i| (i * 7 + i / 251) as u8).collect()
}

fn send(s: &mut Store, module: &str, port: &str, handle: &str) {
    let send = Some((port.to_string(), with_attachment(handle)));
    let c = Commit { send, ..next(s, module) };
    s.commit(module, &c).unwrap();
}

fn stored(s: &Store) -> (u64, u64) {
    let level = s.levels().unwrap().attachments;
    (level.items, level.bytes)
}

#[test]
fn an_attachment_travels_with_its_message() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let whole = contents(CHUNK as usize * 2 + 100);
    let handle = attach(&mut s, "A", &whole);
    assert_eq!(read(&s, "A", &[], &handle).unwrap(), whole, "its author holds it");
    assert_eq!(code(read(&s, "C", &["p"], &handle)), ErrorCode::Denied, "not sent yet");
    send(&mut s, "A", "x", &handle);
    assert_eq!(code(read(&s, "A", &[], &handle)), ErrorCode::Denied, "sent, not held any more");
    assert_eq!(code(read(&s, "C", &["p"], &handle)), ErrorCode::Denied, "not received yet");
    settle(&mut s);
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    assert_eq!(read(&s, "C", &["p"], &handle).unwrap(), whole);
    // Not at an input that accepts no attachments, and not for others.
    assert_eq!(code(read(&s, "C", &[], &handle)), ErrorCode::Denied);
    assert_eq!(code(read(&s, "C", &["q"], &handle)), ErrorCode::Denied);
    assert_eq!(code(read(&s, "B", &["p"], &handle)), ErrorCode::Denied);
    // Parts of it, also across chunks.
    let part = s.read_attachment("C", 1, &["p".into()], &handle, CHUNK - 5, 10).unwrap();
    assert_eq!(part, (whole[CHUNK as usize - 5..CHUNK as usize + 5].to_vec(), whole.len() as u64));
    let beyond = s.read_attachment("C", 1, &["p".into()], &handle, 1 << 40, 10).unwrap();
    assert!(beyond.0.is_empty());

    consume(&mut s, "C", "p");
    assert_eq!(code(read(&s, "C", &["p"], &handle)), ErrorCode::Denied, "consumed, not held");
    assert_eq!(stored(&s), (1, whole.len() as u64), "D has not consumed it");
    consume(&mut s, "D", "p");
    assert_eq!(stored(&s), (0, 0));
    assert!(s.has_garbage());
    s.audit().unwrap();
    while s.collect_garbage().unwrap() {
        s.audit().unwrap();
    }
    assert!(!s.has_garbage());
}

#[test]
fn a_module_holds_what_it_asks_to_hold() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let handle = attach(&mut s, "A", b"to keep");
    send(&mut s, "A", "x", &handle);
    settle(&mut s);
    let token = s.head("C", "p").unwrap().unwrap().token.clone();
    let hold = Some(vec![handle.clone()]);
    // Holding it needs the right to read it.
    let foreign = Commit { hold: hold.clone(), ..next(&s, "B") };
    assert_eq!(code(s.commit("B", &foreign)), ErrorCode::Denied);
    let unaccepted = Commit { take: Some(token), hold, ..next(&s, "C") };
    assert_eq!(code(s.commit("C", &unaccepted)), ErrorCode::Denied);
    let c = Commit { accepts: vec!["p".into()], ..unaccepted };
    s.commit("C", &c).unwrap();
    assert!(s.commit("C", &c).unwrap().repeated);
    let other = Commit { hold: None, ..c };
    assert_eq!(code(s.commit("C", &other)), ErrorCode::Conflict);
    consume(&mut s, "D", "p");
    // Beyond its process, and beyond commits that say nothing about it.
    s.start_generation("C").unwrap();
    let c = next(&s, "C");
    s.commit("C", &c).unwrap();
    assert_eq!(read(&s, "C", &[], &handle).unwrap(), b"to keep");
    assert_eq!(s.held("C"), [handle.as_str()]);
    // It can also be sent on.
    s.audit().unwrap();
    let c = Commit { hold: Some(vec![]), ..next(&s, "C") };
    s.commit("C", &c).unwrap();
    assert_eq!(code(read(&s, "C", &[], &handle)), ErrorCode::Denied);
    assert_eq!(stored(&s), (0, 0));
    s.audit().unwrap();
}

#[test]
fn what_was_not_sent_ends_with_the_process() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let complete = attach(&mut s, "A", &contents(100_000));
    let half = s.begin_attachment("A", 1, CHUNK * 2).unwrap();
    s.put_chunk("A", 1, &half, 0, &contents(CHUNK as usize)).unwrap();
    assert_eq!(stored(&s).0, 2);
    let c = Commit { send: Some(("x".into(), with_attachment(&half))), ..next(&s, "A") };
    assert_eq!(code(s.commit("A", &c)), ErrorCode::BadShape, "not complete");
    s.start_generation("A").unwrap();
    assert_eq!(stored(&s), (0, 0));
    assert_eq!(code(read(&s, "A", &[], &complete)), ErrorCode::Denied);
    s.audit().unwrap();
    assert_eq!(code(s.put_chunk("A", 1, &half, CHUNK, &contents(1))), ErrorCode::Fenced);
    assert_eq!(code(s.put_chunk("A", 2, &half, CHUNK, &contents(1))), ErrorCode::Denied);
}

#[test]
fn closing_a_connection_releases_only_its_own_uploads() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let sent = attach(&mut s, "A", b"queued");
    send(&mut s, "A", "x", &sent);
    let saved = attach(&mut s, "A", b"held");
    let c = Commit { hold: Some(vec![saved.clone()]), ..next(&s, "A") };
    s.commit("A", &c).unwrap();
    let generation = s.start_generation("A").unwrap();
    let other = attach(&mut s, "B", b"still uploading");
    let complete = attach(&mut s, "A", b"unused");
    let half = s.begin_attachment("A", generation, CHUNK + 1).unwrap();
    s.put_chunk("A", generation, &half, 0, &contents(CHUNK as usize)).unwrap();

    // The previous connection closes after its successor has begun uploading.
    s.release_uploads("A", generation - 1).unwrap();
    assert_eq!(s.held_now("A"), [saved.as_str(), &complete, &half]);
    s.release_uploads("A", generation).unwrap();
    s.release_uploads("A", generation).unwrap();
    assert_eq!(s.held_now("A"), [saved.as_str()]);
    assert_eq!(s.snapshot("A").unwrap().generation, generation);
    assert_eq!(code(read(&s, "A", &[], &complete)), ErrorCode::Denied);
    assert_eq!(code(s.put_chunk("A", generation, &half, CHUNK, &[1])), ErrorCode::Denied);
    assert_eq!(read(&s, "B", &[], &other).unwrap(), b"still uploading");
    assert!(s.has_garbage());
    while s.collect_garbage().unwrap() {}
    assert_eq!(read(&s, "A", &[], &saved).unwrap(), b"held");
    assert!(s.commit("A", &Commit { generation, ..c }).unwrap().repeated);
    settle(&mut s);
    assert_eq!(read(&s, "C", &["p"], &sent).unwrap(), b"queued");
    s.audit().unwrap();
}

#[test]
fn abandoned_uploads_can_be_released_before_any_module_restarts() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let sent = attach(&mut s, "A", b"unread");
    send(&mut s, "A", "x", &sent);
    settle(&mut s);
    let first = s.head("D", "p").unwrap().unwrap();
    let saved = attach(&mut s, "A", b"keep");
    let c = Commit { hold: Some(vec![saved.clone()]), ..next(&s, "A") };
    s.commit("A", &c).unwrap();
    attach(&mut s, "A", b"");
    attach(&mut s, "B", b"unused");
    s.begin_attachment("D", 1, CHUNK).unwrap();
    drop(s);

    let mut s = Store::open(&dir.file()).unwrap();
    assert_eq!(stored(&s).0, 5, "opening the file alone must not release uploads");
    s.release_abandoned_uploads().unwrap();
    assert_eq!(stored(&s), (2, 10));
    assert!(s.has_garbage());
    drop(s);
    let mut s = Store::open(&dir.file()).unwrap();
    s.release_abandoned_uploads().unwrap();
    while s.collect_garbage().unwrap() {}
    for module in s.modules() {
        assert_eq!(s.snapshot(module).unwrap().generation, 1);
        assert_eq!(s.held_now(module), s.held(module));
    }
    assert_eq!(read(&s, "A", &[], &saved).unwrap(), b"keep");
    assert_eq!(read(&s, "D", &["p"], &sent).unwrap(), b"unread");
    assert_eq!(consume(&mut s, "D", "p"), first);
    s.audit().unwrap();
}

#[test]
fn chunks_come_in_order_and_may_be_repeated() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let size = CHUNK + 3;
    let whole = contents(size as usize);
    let (first, last) = whole.split_at(CHUNK as usize);
    let handle = s.begin_attachment("A", 1, size).unwrap();
    let mut put =
        |module: &str, offset: u64, data: &[u8]| s.put_chunk(module, 1, &handle, offset, data);
    assert_eq!(code(put("A", CHUNK, last)), ErrorCode::BadShape);
    assert_eq!(code(put("A", 0, &first[1..])), ErrorCode::BadShape);
    assert_eq!(code(put("B", 0, first)), ErrorCode::Denied);
    put("A", 0, first).unwrap();
    put("A", 0, first).unwrap();
    assert_eq!(code(put("A", 0, &contents(CHUNK as usize + 1)[1..])), ErrorCode::Conflict);
    assert_eq!(code(put("A", CHUNK, first)), ErrorCode::BadShape);
    put("A", CHUNK, last).unwrap();
    put("A", CHUNK, last).unwrap();
    assert_eq!(code(put("A", CHUNK * 2, last)), ErrorCode::BadShape);
    assert_eq!(read(&s, "A", &[], &handle).unwrap(), whole);
    // A handle from another store means nothing here.
    let elsewhere = Scratch::new();
    let foreign = attach(&mut create(&elsewhere, &fixture(), &small()), "A", b"");
    assert_eq!(code(read(&s, "A", &[], &foreign)), ErrorCode::Denied);
}

#[test]
fn texts_that_look_like_handles_permit_nothing() {
    let dir = Scratch::new();
    let mut s = create(&dir, &fixture(), &small());
    let handle = attach(&mut s, "A", b"secret");
    // Sent as plain text: C knows the handle, but may not read it.
    let plain = dolly_wire::Message::from_value(json!({"data": {"k": handle}})).unwrap();
    let c = Commit { send: Some(("x".into(), plain)), ..next(&s, "A") };
    s.commit("A", &c).unwrap();
    settle(&mut s);
    assert_eq!(code(read(&s, "C", &["p"], &handle)), ErrorCode::Denied);
    // And it cannot send it on as an attachment either.
    let c = Commit { send: Some(("x".into(), with_attachment(&handle))), ..next(&s, "B") };
    assert_eq!(code(s.commit("B", &c)), ErrorCode::Denied);
    for wrong in ["", "00", &handle[2..], &handle.to_uppercase(), &"0".repeat(48)] {
        assert_eq!(code(read(&s, "A", &[], wrong)), ErrorCode::Denied);
    }
}

#[test]
fn attachments_are_limited() {
    let dir = Scratch::new();
    let limits = Limits { store_bytes: 4 << 20, ..small() };
    let mut s = create(&dir, &fixture(), &limits);
    assert_eq!(code(s.begin_attachment("A", 1, 5 << 20)), ErrorCode::TooLarge);
    let large = attach(&mut s, "A", &contents(3 << 20));
    assert_eq!(code(s.begin_attachment("B", 1, 2 << 20)), ErrorCode::WouldBlock);
    // Space comes back when it is not needed any more.
    send(&mut s, "A", "x", &large);
    settle(&mut s);
    consume(&mut s, "C", "p");
    consume(&mut s, "D", "p");
    while s.collect_garbage().unwrap() {}
    attach(&mut s, "B", &contents(2 << 20));
    for _ in 0..15 {
        attach(&mut s, "B", b"");
    }
    assert_eq!(code(s.begin_attachment("B", 1, 1)), ErrorCode::Denied);
    s.audit().unwrap();
}

#[test]
fn missing_attachment_data_and_invalid_state_are_reported_at_open() {
    for change in ["DELETE FROM chunk", "UPDATE module SET state='not-json' WHERE name='A'"] {
        let dir = Scratch::new();
        let mut s = create(&dir, &fixture(), &small());
        attach(&mut s, "A", b"content");
        drop(s);
        let db = rusqlite::Connection::open(dir.file()).unwrap();
        assert!(db.execute(change, []).unwrap() > 0);
        drop(db);
        assert!(
            matches!(Store::open(&dir.file()), Err(dolly_store::StoreError::Corrupt(_))),
            "{change}"
        );
    }
}
