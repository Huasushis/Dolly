use dolly_wire::frame::{Decoder, FrameError, MAX_FRAME, encode};
use dolly_wire::message::{Message, MessageError};
use dolly_wire::protocol::{Envelope, ErrorCode, MAX_WAIT_MS, Request, response};
use dolly_wire::{MAX_KEYS, MAX_STATE, MAX_VALUE};
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn accept(formats: &[&str]) -> BTreeSet<String> {
    formats.iter().map(|s| s.to_string()).collect()
}

#[test]
fn frames_survive_any_split_and_join() {
    let value = json!({"id": 7, "op": "get", "p": {"é": "😀"}});
    let one = encode(&value).unwrap();
    let joined = [one.clone(), one.clone(), one.clone()].concat();
    for size in 1..=joined.len() {
        let mut decoder = Decoder::new();
        let mut seen = 0;
        for piece in joined.chunks(size) {
            decoder.push(piece);
            while let Some(v) = decoder.next_frame().unwrap() {
                assert_eq!(v, value);
                seen += 1;
            }
        }
        assert_eq!((seen, decoder.is_empty()), (3, true), "pieces of {size}");
    }
}

#[test]
fn a_bad_length_is_refused_before_the_body() {
    for length in [0, MAX_FRAME as u32 + 1, u32::MAX] {
        let mut decoder = Decoder::new();
        decoder.push(&length.to_be_bytes());
        assert_eq!(decoder.next_frame(), Err(FrameError::Length(length.into())));
    }
    let mut decoder = Decoder::new();
    decoder.push(&(MAX_FRAME as u32).to_be_bytes());
    decoder.push(b"{");
    assert_eq!(decoder.next_frame(), Ok(None));
    assert!(!decoder.is_empty());
}

#[test]
fn a_frame_holds_one_strict_object() {
    let body = |text: &[u8]| {
        let mut decoder = Decoder::new();
        decoder.push(&(text.len() as u32).to_be_bytes());
        decoder.push(text);
        decoder.next_frame()
    };
    assert_eq!(body(b"{}").unwrap(), Some(json!({})));
    assert_eq!(body(b"[1]"), Err(FrameError::NotAnObject));
    let deep = format!("{{\"x\":{}{}}}", "[".repeat(32), "]".repeat(32));
    for bad in
        [&b"{}{}"[..], b"{\"x\":1,\"x\":2}", b"{\"x\":NaN}", b"{\"b\":\"\xff\"}", deep.as_bytes()]
    {
        assert!(matches!(body(bad), Err(FrameError::Json(_))));
    }
}

#[test]
fn a_reader_sees_what_it_understands_and_is_told_about_the_rest() {
    let message = Message::from_value(json!({
        "data": {"a": null, "b": "t", "c": "r"}, "type": {"c": "f/9"}, "alt": {"c": "u"}
    }))
    .unwrap();
    let text_only = message.view(&accept(&["text"]));
    assert_eq!(
        Value::Object(text_only.to_fields()),
        json!({
            "data": {"b": "t"}, "type": {"b": "text"}, "alt": {"c": "u"}, "missing": ["a", "c"]
        })
    );
    let all = message.view(&accept(&["text", "json", "f/9"]));
    assert_eq!(
        Value::Object(all.to_fields()),
        json!({
            "data": {"a": null, "b": "t", "c": "r"},
            "type": {"a": "json", "b": "text", "c": "f/9"}, "alt": {"c": "u"}, "missing": []
        })
    );
    // Without text, descriptions are not shown, but the gap is.
    let json_only = message.view(&accept(&["json"]));
    assert!(json_only.alt.is_empty());
    assert_eq!(json_only.missing, ["b", "c"]);
}

#[test]
fn malformed_messages_are_refused() {
    let check = |v: Value, e: MessageError| assert_eq!(Message::from_value(v).unwrap_err(), e);
    check(json!([]), MessageError::Shape);
    check(json!({"type": {}}), MessageError::Shape);
    check(json!({"data": {"a": 1}, "extra": 1}), MessageError::Shape);
    check(json!({"data": {"a": 1}, "type": null}), MessageError::Shape);
    check(json!({"data": {}}), MessageError::EmptyKey);
    check(json!({"data": {"": 1}}), MessageError::EmptyKey);
    check(json!({"data": {"a": 1}, "alt": {"b": "v"}}), MessageError::UnknownKey("b".into()));
    check(json!({"data": {"a": 1}, "alt": {"a": ""}}), MessageError::Annotation("a".into()));
    check(json!({"data": {"a": 1}, "type": {"a": 2}}), MessageError::Annotation("a".into()));
    check(json!({"data": {"a": 1}, "type": {"a": "text"}}), MessageError::NotText("a".into()));
    let many: serde_json::Map<_, _> = (0..=MAX_KEYS).map(|i| (i.to_string(), json!(0))).collect();
    check(json!({"data": many}), MessageError::TooLarge);
    let long = Message::from_value(json!({"data": {"a": "x".repeat(MAX_VALUE)}})).unwrap();
    assert_eq!(long.encode(), Err(MessageError::TooLarge));
}

#[test]
fn empty_annotations_do_not_change_the_encoding() {
    let plain = Message::from_value(json!({"data": {"a": 1}})).unwrap();
    let noisy = Message::from_value(json!({"alt": {}, "type": {}, "data": {"a": 1}})).unwrap();
    assert_eq!(plain.encode(), noisy.encode());
}

#[test]
fn every_accepted_value_fits_into_an_answer() {
    // Keys repeat in `data`, `type` and `alt`; control characters take six bytes.
    let wide = |keys: usize, size: usize, fill: &str| {
        let key = |i: usize| format!("{i:03}{}", fill.repeat(size));
        let data: serde_json::Map<_, _> = (0..keys).map(|i| (key(i), json!(0))).collect();
        let alt: serde_json::Map<_, _> = (0..keys).map(|i| (key(i), json!("x"))).collect();
        Message::from_value(json!({"data": data, "alt": alt})).unwrap()
    };
    for (keys, size, fill) in
        [(1, 130_000, "k"), (512, 245, "k"), (512, 40, "\u{1}"), (1, 21_700, "\u{1}")]
    {
        let message = wide(keys, size, fill);
        assert!(message.encode().unwrap().len() > MAX_VALUE * 95 / 100);
        for formats in [&["json", "text"][..], &["text"], &["json"]] {
            let mut fields = message.view(&accept(formats)).to_fields();
            fields.insert("token".into(), "t".repeat(64).into());
            fields.insert("ref".into(), "r".repeat(64).into());
            encode(&response(u64::MAX >> 11, Ok(fields), u64::MAX >> 11)).unwrap();
        }
    }
    const { assert!(MAX_STATE + 64 * 1024 < MAX_FRAME) };
}

#[test]
fn envelopes_without_an_id_cannot_be_answered() {
    for bad in
        [json!({}), json!({"id": 0}), json!({"id": 1.0}), json!({"id": "1"}), json!({"id": -1})]
    {
        assert_eq!(Envelope::from_value(bad), Err(None));
    }
    for bad in [
        json!({"id": 3, "op": 1, "p": {}}),
        json!({"id": 3, "op": "get"}),
        json!({"id": 3, "op": "get", "p": []}),
        json!({"id": 3, "op": "get", "p": {}, "x": 1}),
    ] {
        let (id, rejection) = Envelope::from_value(bad).unwrap_err().unwrap();
        assert_eq!((id, rejection.code), (3, ErrorCode::BadShape));
    }
}

#[test]
fn parameters_are_closed_and_exact() {
    let code = |op: &str, p: Value| Request::parse(op, p).unwrap_err().code;
    let apply = json!({"gen": 1, "rev": 1, "n": 1, "state": null});
    assert!(
        matches!(Request::parse("apply", apply.clone()), Ok(Request::Apply(a)) if a.take.is_none())
    );
    for (field, value) in [
        ("n", json!(0)),
        ("n", json!(1.0)),
        ("n", json!(true)),
        ("gen", json!(-1)),
        ("take", Value::Null),
        ("send", Value::Null),
        ("send", json!({"out": "x"})),
        ("current", Value::Null),
        ("current", json!([{"foo":"bar"}])),
        ("other", json!(1)),
    ] {
        let mut p = apply.clone();
        p[field] = value;
        assert_eq!(code("apply", p), ErrorCode::BadShape, "{field}");
    }
    let mut stateless = apply;
    stateless.as_object_mut().unwrap().remove("state");
    assert_eq!(code("apply", stateless), ErrorCode::BadShape);

    assert_eq!(code("wake", json!({})), ErrorCode::BadShape);
    assert!(Request::parse("wake", json!({"afterMs": null})).is_ok());
    assert_eq!(code("wait", json!({"seen": 0, "timeoutMs": MAX_WAIT_MS + 1})), ErrorCode::BadShape);
    assert_eq!(code("get", json!({"x": 1})), ErrorCode::BadShape);
    assert_eq!(code("current", json!({"in":"x","from":"M"})), ErrorCode::BadShape);
    assert_eq!(code("current", json!({})), ErrorCode::BadShape);
    assert!(matches!(Request::parse("current", json!({"in":"x"})), Ok(Request::Current(_))));
    assert_eq!(code("steal", json!({})), ErrorCode::Unsupported);
}

#[test]
fn message_status_names_match_the_protocol() {
    use dolly_wire::protocol::MessageStatus::*;
    for (status, name) in
        [(Queued, "queued"), (Published, "published"), (Expired, "expired"), (Unknown, "unknown")]
    {
        assert_eq!(json!(status), name);
        assert_eq!(
            serde_json::from_value::<dolly_wire::protocol::MessageStatus>(json!(name)).unwrap(),
            status
        );
    }
}
