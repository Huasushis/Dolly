//! A message, a right to read its attachment, and reusable pages have different lifetimes.
mod common;
use common::*;
use dolly_store::{CHUNK, Commit, Store};
use dolly_wire::{ErrorCode, Message};
use rusqlite::{Connection, OpenFlags};
use serde_json::json;

// Each message in these tests has exactly one attachment reference. Count
// the actual rows independently of the in-memory queues, even during cleanup.
fn check_rows(dir: &Scratch, messages: u64, attachments: u64, holds: u64) -> (u64, u64) {
    let db = Connection::open_with_flags(dir.file(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let number = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap() as u64;
    assert_eq!(number("SELECT count(*) FROM message"), messages);
    assert_eq!(number("SELECT count(*) FROM mention"), messages);
    assert_eq!(number("SELECT count(*) FROM attachment"), attachments);
    assert_eq!(number("SELECT count(*) FROM holder"), holds);
    let reusable = number("PRAGMA freelist_count") * number("PRAGMA page_size");
    (number("SELECT count(*) FROM chunk"), reusable)
}

#[test]
fn the_last_reader_releases_the_contents_and_the_next_upload_reuses_space() {
    let dir = Scratch::new();
    let mut store = create(&dir, &branching(), &small());
    let mut bytes = vec![0; 8 << 20];
    let chunks = bytes.len() as u64 / CHUNK;
    let mut freed = 0;
    for pass in 1..=2 {
        for (index, chunk) in bytes.chunks_mut(CHUNK as usize).enumerate() {
            chunk.fill(index as u8 + pass);
        }
        let handle = attach(&mut store, "A", &bytes);
        let body = Message::from_value(json!({
            "data": {"file": handle, "text": "x".repeat(98_000)}, "type": {"file": "bytes/1"}
        }))
        .unwrap();
        let send = Commit { send: Some(("x".into(), body.clone())), ..next(&store, "A") };
        let reference = store.commit("A", &send).unwrap().staged.unwrap();
        settle(&mut store);
        for input in ["p", "q"] {
            assert_eq!(consume(&mut store, "C", input).reference, reference);
        }
        drop(store);
        store = Store::open(&dir.file()).unwrap();
        let (waiting, reusable) = check_rows(&dir, 1, 1, 0);
        assert_eq!(waiting, chunks);
        if pass == 2 {
            assert!(freed > reusable + bytes.len() as u64 / 2, "second upload bypassed free pages");
        }
        assert!(!store.collect_garbage().unwrap());
        let last = store.head("D", "p").unwrap().unwrap();
        assert_eq!(last.reference, reference);
        assert!(last.message == body, "message changed after reopening");
        assert!(read(&store, "D", &["p"], &handle).unwrap() == bytes, "attachment changed");
        let file_bytes = dir.file().metadata().unwrap().len();
        consume(&mut store, "D", "p");
        let consumed = store.levels().unwrap();
        assert!(consumed.is_drained());
        assert_eq!(consumed.attachments.items, 0);
        assert_eq!(code(read(&store, "D", &["p"], &handle)), ErrorCode::Denied);
        assert_eq!(check_rows(&dir, 0, 0, 0).0, chunks);

        let mut remaining = chunks;
        let mut batches = 0;
        while remaining > 0 {
            assert!(store.collect_garbage().unwrap());
            batches += 1;
            let (left, free) = check_rows(&dir, 0, 0, 0);
            assert!(left < remaining);
            if batches == 1 {
                assert!(left > 0, "the writer must yield between batches");
                drop(store);
                store = Store::open(&dir.file()).unwrap();
                assert!(store.has_garbage());
            }
            remaining = left;
            freed = free;
        }
        assert!(!store.collect_garbage().unwrap());
        assert!(freed > reusable + bytes.len() as u64 / 2);
        store.audit().unwrap();
        let cleaned = store.levels().unwrap().file_bytes;
        println!(
            "pass {pass}, {chunks} chunks, {batches} batches, file with waiting reader {file_bytes} bytes, \
             occupied bytes {} after last consumption and {cleaned} after cleanup, \
             reusable bytes {reusable} with waiting reader and {freed} after cleanup",
            consumed.file_bytes
        );
    }
}

#[test]
fn saving_a_handle_in_state_does_not_hold_the_attachment() {
    let dir = Scratch::new();
    let mut store = create(&dir, &fixture(), &small());
    let file = attach(&mut store, "A", b"keep me");
    let send = Commit { send: Some(("x".into(), with_attachment(&file))), ..next(&store, "A") };
    store.commit("A", &send).unwrap();
    settle(&mut store);
    for module in ["C", "D"] {
        let take = store.head(module, "p").unwrap().unwrap().token.clone();
        let commit = Commit {
            take: Some(take),
            accepts: vec!["p".into()],
            state: json!(file),
            hold: (module == "C").then(|| vec![file.clone()]),
            ..next(&store, module)
        };
        store.commit(module, &commit).unwrap();
    }
    let temporary = attach(&mut store, "C", b"unfinished work");
    check_rows(&dir, 0, 2, 2);
    store.start_generation("C").unwrap();
    drop(store);
    let mut store = Store::open(&dir.file()).unwrap();
    check_rows(&dir, 0, 1, 1);
    assert_eq!(code(read(&store, "C", &[], &temporary)), ErrorCode::Denied);
    assert_eq!(read(&store, "C", &[], &file).unwrap(), b"keep me");
    assert_eq!(code(read(&store, "D", &[], &file)), ErrorCode::Denied);
    let release = Commit { hold: Some(vec![]), state: json!(file), ..next(&store, "C") };
    store.commit("C", &release).unwrap();
    check_rows(&dir, 0, 0, 0);
    for module in ["C", "D"] {
        assert_eq!(&*store.snapshot(module).unwrap().state, json!(file).to_string());
        assert_eq!(code(read(&store, module, &[], &file)), ErrorCode::Denied);
    }
    store.audit().unwrap();
}
