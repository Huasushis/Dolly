//! The wire protocol, seen by a client that writes raw frames.

use dolly_graph::{Graph, Hub, Ports};
use dolly_host::engine::{self, Handle};
use dolly_host::session::{self, End, Peer};
use dolly_store::{Change, Limits, Store};
use dolly_wire::frame::{Decoder, encode};
use dolly_wire::protocol::to_base64;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf, split};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// `A.x -> H -> B.q` and `B.y -> G -> A.p`; `A.free` is not connected.
struct World {
    engine: Handle,
    finished: tokio::sync::oneshot::Receiver<dolly_store::Result<Store>>,
    directory: tempfile::TempDir,
}

fn ports(inputs: &[&str], outputs: &[&str]) -> Ports {
    let list = |p: &[&str]| p.iter().map(|s| s.to_string()).collect();
    Ports { inputs: list(inputs), outputs: list(outputs) }
}

fn hub(from: &str, to: &str) -> Hub {
    Hub { from: vec![from.into()], to: vec![to.into()], capacity: 2 }
}

fn world() -> World {
    world_with_hubs(BTreeMap::new())
}

fn world_with_hubs(mut hubs: BTreeMap<String, Hub>) -> World {
    let directory = tempfile::tempdir().unwrap();
    hubs.insert("H".into(), hub("A.x", "B.q"));
    hubs.insert("G".into(), hub("B.y", "A.p"));
    let graph = Graph {
        rev: 1,
        ports: BTreeMap::from([
            ("A".into(), ports(&["p"], &["x", "free"])),
            ("B".into(), ports(&["q"], &["y"])),
        ]),
        hubs,
        feedback: vec![dolly_graph::Feedback {
            members: vec!["A".into(), "B".into()],
            policy: dolly_graph::LoopPolicy::Budget(1000),
        }],
    };
    let limits = Limits { queue_items: 2, ..Limits::default() };
    let identities = BTreeMap::from([("A".into(), "ma".into()), ("B".into(), "mb".into())]);
    let path = directory.path().join("local.db");
    let store = Store::create(&path, &graph, &limits, &identities, &Value::Null).unwrap();
    let (engine, finished) = engine::start(store, None).unwrap();
    World { engine, finished, directory }
}

struct Client {
    reader: ReadHalf<DuplexStream>,
    writer: WriteHalf<DuplexStream>,
    decoder: Decoder,
    session: JoinHandle<End>,
    stop: watch::Sender<bool>,
    next: u64,
    generation: u64,
}

impl World {
    async fn reopen(self) -> World {
        self.engine.stop();
        drop(self.finished.await.unwrap().unwrap());
        let store = Store::open(&self.directory.path().join("local.db")).unwrap();
        let (engine, finished) = engine::start(store, None).unwrap();
        World { engine, finished, directory: self.directory }
    }

    async fn connect(&self, module: &'static str) -> Client {
        self.connect_as(module, false).await
    }

    async fn connect_as(&self, module: &'static str, has_actions: bool) -> Client {
        let generation =
            self.engine.call(move |e| e.start_generation(module).unwrap()).await.unwrap();
        let ports =
            if module == "A" { ports(&["p"], &["x", "free"]) } else { ports(&["q"], &["y"]) };
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        let (r, w) = split(theirs);
        let (stop, stopped) = watch::channel(false);
        let engine = self.engine.clone();
        let session = tokio::spawn(async move {
            let peer = Peer { module: module.into(), generation, rev: 1, ports, has_actions };
            session::serve(engine, peer, r, w, stopped, |_| ()).await
        });
        let (reader, writer) = split(ours);
        Client { reader, writer, decoder: Decoder::new(), session, stop, next: 0, generation }
    }

    async fn ready(&self, module: &'static str) -> Client {
        let mut c = self.connect(module).await;
        c.hello(module, &[]).await.unwrap();
        c
    }
}

impl Client {
    async fn raw(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).await.unwrap();
    }

    async fn submit(&mut self, op: &str, p: Value) -> u64 {
        self.next += 1;
        let frame = encode(&json!({"id": self.next, "op": op, "p": p})).unwrap();
        self.raw(&frame).await;
        self.next
    }

    /// The next frame, or `None` when the host closed the connection.
    async fn frame(&mut self) -> Option<Value> {
        let mut buffer = [0; 4096];
        loop {
            if let Some(value) = self.decoder.next_frame().unwrap() {
                return Some(value);
            }
            let read = self.reader.read(&mut buffer);
            match tokio::time::timeout(Duration::from_secs(10), read).await.unwrap() {
                Ok(0) | Err(_) => return None,
                Ok(n) => self.decoder.push(&buffer[..n]),
            }
        }
    }

    /// One request at a time: the answer is the next frame.
    async fn ask(&mut self, op: &str, p: Value) -> Result<Value, String> {
        let id = self.submit(op, p).await;
        let answer = self.frame().await.expect("connected");
        assert_eq!(answer["id"], id, "{answer}");
        match answer.get("ok") {
            Some(ok) => Ok(ok.clone()),
            None => Err(answer["error"]["code"].as_str().unwrap().to_string()),
        }
    }

    async fn hello(&mut self, module: &str, features: &[&str]) -> Result<Value, String> {
        let (inputs, outputs) = if module == "A" {
            (json!({"p": ["text", "json"]}), json!({"x": ["text", "json"], "free": ["text"]}))
        } else {
            (json!({"q": ["text"]}), json!({"y": ["json"]}))
        };
        self.ask(
            "hello",
            json!({"major": 1, "minor": 7, "features": features, "in": inputs, "out": outputs}),
        )
        .await
    }

    fn command(&self, n: u64, state: Value) -> Value {
        json!({"gen": self.generation, "rev": 1, "n": n, "state": state})
    }

    async fn send(&mut self, n: u64, out: &str, data: Value) -> Result<Value, String> {
        let mut p = self.command(n, json!(n));
        p["send"] = json!({"out": out, "value": {"data": data}});
        self.ask("apply", p).await
    }

    /// Waits until `get` satisfies the condition.
    async fn until(&mut self, condition: impl Fn(&Value) -> bool) -> Value {
        loop {
            let now = self.ask("get", json!({})).await.unwrap();
            if condition(&now) {
                return now;
            }
            let wait = json!({"seen": now["clock"], "timeoutMs": 5000});
            let changed = self.ask("wait", wait).await.unwrap();
            assert_eq!(changed["changed"], true, "nothing happened after {now}");
        }
    }

    async fn end(self) -> End {
        tokio::time::timeout(Duration::from_secs(10), self.session).await.unwrap().unwrap()
    }
}

#[tokio::test]
async fn messages_travel_between_two_modules_in_both_directions() {
    let w = world();
    let (mut a, mut b) = (w.ready("A").await, w.ready("B").await);
    let sent = a.send(1, "x", json!({"k": "w", "n": 5})).await.unwrap();
    assert_eq!(sent["v"], 1);
    let now = b.until(|g| g["ready"] == json!(["q"])).await;
    assert_eq!((&now["v"], &now["state"], &now["alarm"]), (&json!(0), &Value::Null, &json!(0)));
    let head = b.ask("peek", json!({"in": "q"})).await.unwrap();
    // B reads text only: the number is reported as missing.
    assert_eq!(head["data"], json!({"k": "w"}));
    assert_eq!(head["type"], json!({"k": "text"}));
    assert_eq!((&head["alt"], &head["missing"]), (&json!({}), &json!(["n"])));
    let mut p = b.command(1, json!({"seen": 1}));
    p["take"] = head["token"].clone();
    p["send"] =
        json!({"out": "y", "value": {"data": {"about": head["ref"]}, "type": {"about": "json"}}});
    b.ask("apply", p.clone()).await.unwrap();
    // The identical command again: the same answer, no second effect.
    let staged = b.ask("apply", p.clone()).await.unwrap()["staged"].clone();
    p["state"] = json!(0);
    assert_eq!(b.ask("apply", p).await, Err("CONFLICT".into()));
    assert_eq!(b.ask("peek", json!({"in": "q"})).await.unwrap()["empty"], true);
    a.until(|g| g["ready"] == json!(["p"])).await;
    let back = a.ask("peek", json!({"in": "p"})).await.unwrap();
    assert_eq!(back["data"]["about"], head["ref"]);
    assert_eq!(b.ask("status", json!({"ref": staged})).await.unwrap()["status"], "published");
    assert_eq!(a.ask("status", json!({"ref": staged})).await.unwrap()["status"], "unknown");
    assert_eq!(a.ask("notify", json!({})).await.unwrap()["accepted"], true);
    a.ask("bye", json!({})).await.unwrap();
    assert_eq!(a.end().await, End::Bye);
}

#[tokio::test]
async fn a_message_already_seen_on_an_input_stays_first_until_consumed() {
    let w = world_with_hubs(BTreeMap::from([("I".into(), hub("A.free", "B.q"))]));
    let (mut a, mut b) = (w.ready("A").await, w.ready("B").await);
    a.send(1, "free", json!({"k": "first"})).await.unwrap();
    b.until(|g| g["ready"] == json!(["q"])).await;
    let first = b.ask("peek", json!({"in": "q"})).await.unwrap();
    assert_eq!(first["data"]["k"], "first");
    // H would come before I if both messages had been waiting at the first peek.
    a.send(2, "x", json!({"k": "second"})).await.unwrap();
    b.until(|g| g["clock"] != first["clock"]).await;
    let same = b.ask("peek", json!({"in": "q"})).await.unwrap();
    assert_eq!(same["token"], first["token"]);

    for client in [a, b] {
        client.stop.send(true).unwrap();
        assert_eq!(client.end().await, End::Stopped);
    }
    let w = w.reopen().await;
    let mut b = w.ready("B").await;
    let again = b.ask("peek", json!({"in": "q"})).await.unwrap();
    assert_eq!(again["token"], first["token"]);
    assert_eq!(again["data"], first["data"]);
    let mut p = b.command(1, Value::Null);
    p["take"] = first["token"].clone();
    b.ask("apply", p).await.unwrap();
    let next = b.ask("peek", json!({"in": "q"})).await.unwrap();
    assert_eq!(next["data"]["k"], "second");
}

#[tokio::test]
async fn a_view_alone_does_not_choose_between_hubs() {
    let w = world_with_hubs(BTreeMap::from([("I".into(), hub("A.free", "B.q"))]));
    let (mut a, mut b) = (w.ready("A").await, w.ready("B").await);
    a.send(1, "free", json!({"k": "first"})).await.unwrap();
    let before = b.until(|g| g["ready"] == json!(["q"])).await;
    a.send(2, "x", json!({"k": "second"})).await.unwrap();
    b.until(|g| g["clock"] != before["clock"]).await;
    // No peek yet, so H comes before I.
    let selected = b.ask("peek", json!({"in": "q"})).await.unwrap();
    assert_eq!(selected["data"]["k"], "second");
    let again = b.ask("peek", json!({"in": "q"})).await.unwrap();
    assert_eq!(again, selected);
}

#[tokio::test]
async fn hello_comes_first_and_must_match_the_manifest() {
    let w = world();
    let mut c = w.connect("A").await;
    assert_eq!(c.ask("get", json!({})).await, Err("BAD_SHAPE".into()));
    let answer = c.hello("A", &["events/1", "bytes/1", "other/9"]).await.unwrap();
    assert_eq!(answer["features"], json!(["events/1", "bytes/1"]));
    assert_eq!((&answer["major"], &answer["minor"]), (&json!(1), &json!(0)));
    assert_eq!((&answer["maxFrame"], &answer["gen"]), (&json!(1048576), &json!(1)));
    assert!(matches!(c.hello("A", &[]).await, Err(e) if e == "BAD_SHAPE"));
    assert!(c.frame().await.is_none());

    let refusals = [
        (json!({"major": 2, "minor": 0, "features": [], "in": {}, "out": {}}), "UNSUPPORTED"),
        (json!({"major": 1, "minor": 0, "features": [], "in": {}, "out": {}}), "BAD_SHAPE"),
        (json!({"major": 1, "minor": 0, "features": [], "in": {}, "out": {}, "x": 1}), "BAD_SHAPE"),
    ];
    for (hello, code) in refusals {
        let mut c = w.connect("A").await;
        assert_eq!(c.ask("hello", hello).await, Err(code.into()));
        if code == "UNSUPPORTED" {
            assert!(c.frame().await.is_none(), "another major version ends the connection");
        }
    }
}

#[tokio::test]
async fn refused_requests_change_nothing() {
    let w = world();
    let mut a = w.ready("A").await;
    let ok = a.command(1, json!(1));
    let changed = |field: &str, value: Value| {
        let mut p = ok.clone();
        p[field] = value;
        p
    };
    let message = |data: Value| json!({"out": "x", "value": data});
    let mut stateless = ok.clone();
    stateless.as_object_mut().unwrap().remove("state");
    let cases = [
        ("apply", changed("gen", json!(9)), "FENCED"),
        ("apply", changed("rev", json!(2)), "WRONG_REV"),
        ("apply", changed("n", json!(2)), "VERSION"),
        ("apply", changed("take", json!("t")), "NOT_HEAD"),
        ("apply", changed("take", Value::Null), "BAD_SHAPE"),
        ("apply", changed("other", json!(1)), "BAD_SHAPE"),
        ("apply", stateless, "BAD_SHAPE"),
        ("apply", changed("state", json!("s".repeat(262_143))), "TOO_LARGE"),
        ("apply", changed("send", json!({"out": "p", "value": {"data": {"k": 1}}})), "DENIED"),
        (
            "apply",
            changed("send", json!({"out": "free", "value": {"data": {"k": "t"}}})),
            "NO_ROUTE",
        ),
        (
            "apply",
            changed("send", json!({"out": "free", "value": {"data": {"k": 1}}})),
            "BAD_SHAPE",
        ),
        ("apply", changed("send", message(json!({"data": {}}))), "BAD_SHAPE"),
        (
            "apply",
            changed("send", message(json!({"data": {"k": 1}, "type": {"j": "text"}}))),
            "BAD_SHAPE",
        ),
        (
            "apply",
            changed("send", message(json!({"data": {"k": "b"}, "type": {"k": "image/png"}}))),
            "BAD_SHAPE",
        ),
        (
            "apply",
            changed("send", message(json!({"data": {"k": "b".repeat(262_144)}}))),
            "TOO_LARGE",
        ),
        ("peek", json!({"in": "x"}), "DENIED"),
        ("peek", json!({}), "BAD_SHAPE"),
        ("wake", json!({}), "BAD_SHAPE"),
        ("wake", json!({"afterMs": 86_400_001}), "BAD_SHAPE"),
        ("wait", json!({"seen": 0, "timeoutMs": 60_001}), "BAD_SHAPE"),
        ("get", json!({"x": 1}), "BAD_SHAPE"),
        ("begin", json!({"size": 1}), "UNSUPPORTED"),
    ];
    for (op, p, code) in cases {
        let shown = p.to_string();
        let shown = &shown[..shown.len().min(150)];
        assert_eq!(a.ask(op, p.clone()).await, Err(code.into()), "{op} {shown}");
    }
    assert_eq!(a.ask("get", json!({})).await.unwrap()["v"], 0);
    a.ask("apply", ok).await.unwrap();
}

#[tokio::test]
async fn damaged_streams_end_the_connection() {
    let mut huge = (1u32 << 20 | 1).to_be_bytes().to_vec();
    huge.extend([b' '; 8]);
    let frame = |body: &[u8]| [&(body.len() as u32).to_be_bytes()[..], body].concat();
    let cases = [
        vec![0, 0, 0, 0],
        huge,
        frame(b"[1]"),
        frame(br#"{"id":1,"id":2,"op":"get","p":{}}"#),
        frame(br#"{"id":0,"op":"get","p":{}}"#),
        frame(br#"{"op":"get","p":{}}"#),
        frame(b"{\"id\":1,\"op\":\"\xff\",\"p\":{}}"),
        frame(
            format!(r#"{{"id":1,"op":"get","p":{}1{}}}"#, "[".repeat(40), "]".repeat(40))
                .as_bytes(),
        ),
    ];
    let w = world();
    for bytes in cases {
        let mut c = w.connect("A").await;
        c.raw(&bytes).await;
        assert!(c.frame().await.is_none());
        assert!(matches!(c.end().await, End::Failed(_)));
    }
    // Half a frame, then the end of the stream.
    let Client { mut writer, reader, session, stop, .. } = w.connect("A").await;
    writer.write_all(&[0, 0, 0, 9, b'{']).await.unwrap();
    writer.shutdown().await.unwrap();
    assert!(matches!(session.await.unwrap(), End::Failed(_)));
    drop((reader, stop));
}

#[tokio::test]
async fn frames_may_arrive_byte_by_byte_or_joined() {
    let w = world();
    let mut a = w.ready("A").await;
    let get = |id: u64| encode(&json!({"id": id, "op": "get", "p": {}})).unwrap();
    for byte in get(100) {
        a.raw(&[byte]).await;
    }
    assert_eq!(a.frame().await.unwrap()["id"], 100);
    a.raw(&[get(101), get(102), get(103)].concat()).await;
    for id in 101..104 {
        assert_eq!(a.frame().await.unwrap()["id"], id);
    }
}

#[tokio::test]
async fn unanswered_requests_are_limited_and_do_not_block_others() {
    let w = world();
    let mut a = w.ready("A").await;
    let clock = a.ask("get", json!({})).await.unwrap()["clock"].clone();
    let wait = json!({"seen": clock, "timeoutMs": 60_000});
    let mut waiting = Vec::new();
    for _ in 0..8 {
        waiting.push(a.submit("wait", wait.clone()).await);
    }
    assert_eq!(a.ask("get", json!({})).await, Err("BUSY".into()));
    // An alarm is a change, so it ends all of them.
    w.engine.seat("A").update(|_| ());
    for _ in 0..8 {
        let answer = a.frame().await.unwrap();
        assert_eq!(answer["ok"]["changed"], true);
        waiting.retain(|id| answer["id"] != *id);
    }
    assert!(waiting.is_empty());

    // Two commands at once: one is refused, whichever order they are stored in.
    let first = a.command(1, json!("first"));
    a.submit("apply", first).await;
    let second = a.command(2, json!("second"));
    a.submit("apply", second).await;
    let answers = [a.frame().await.unwrap(), a.frame().await.unwrap()];
    assert_eq!(answers.iter().filter(|x| x["error"]["code"] == "BUSY").count(), 1, "{answers:?}");
    assert_eq!(answers.iter().filter(|x| x["ok"]["v"] == 1).count(), 1);

    // The same id twice, while the first is unanswered.
    let clock = a.ask("get", json!({})).await.unwrap()["clock"].clone();
    let id = a.submit("wait", json!({"seen": clock, "timeoutMs": 60_000})).await;
    let again = encode(&json!({"id": id, "op": "get", "p": {}})).unwrap();
    a.raw(&again).await;
    assert!(matches!(a.end().await, End::Failed(_)));
}

#[tokio::test]
async fn an_unanswered_wait_survives_another_answer() {
    let w = world();
    let mut a = w.ready("A").await;
    let now = a.ask("get", json!({})).await.unwrap();
    let wait = a.submit("wait", json!({"seen": now["clock"], "timeoutMs": 60_000})).await;
    let status = a.ask("status", json!({"ref": "unknown"})).await.unwrap();
    assert_eq!(status["status"], "unknown");
    assert!(w.engine.seat("A").is_waiting());
    w.engine.seat("A").update(|_| ());
    assert_eq!(a.frame().await.unwrap()["id"], wait);
    assert!(!w.engine.seat("A").is_waiting());
}

#[tokio::test]
async fn alarms_replace_each_other_and_can_be_cancelled() {
    let w = world();
    let mut a = w.ready("A").await;
    let before = a.ask("get", json!({})).await.unwrap();
    let scheduled = a.ask("wake", json!({"afterMs": 60_000})).await.unwrap();
    assert_ne!(scheduled["clock"], before["clock"]);
    let first = scheduled["alarm"].clone();
    let started = Instant::now();
    let second = a.ask("wake", json!({"afterMs": 50})).await.unwrap()["alarm"].clone();
    assert_eq!((first, &second), (json!(1), &json!(2)));
    assert!(a.ask("get", json!({})).await.unwrap()["due"].is_u64());
    let rung = a.until(|g| g["alarm"] == second).await;
    assert!(started.elapsed() >= Duration::from_millis(49), "{:?}", started.elapsed());
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(rung["due"], Value::Null);
    let scheduled = a.ask("wake", json!({"afterMs": 30})).await.unwrap();
    let cancelled = a.ask("wake", json!({"afterMs": null})).await.unwrap();
    assert_ne!(cancelled["clock"], scheduled["clock"]);
    let now = a.ask("get", json!({})).await.unwrap();
    assert_eq!(now["due"], Value::Null);
    let quiet = a.ask("wait", json!({"seen": now["clock"], "timeoutMs": 80})).await.unwrap();
    assert_eq!(quiet["changed"], false);
    assert_eq!(a.ask("get", json!({})).await.unwrap()["alarm"], second);
}

#[tokio::test]
async fn bye_ends_waits_early_and_then_the_connection() {
    let w = world();
    let mut a = w.ready("A").await;
    let clock = a.ask("get", json!({})).await.unwrap()["clock"].clone();
    let wait = a.submit("wait", json!({"seen": clock, "timeoutMs": 60_000})).await;
    let bye = a.submit("bye", json!({})).await;
    let started = Instant::now();
    assert_eq!(a.frame().await.unwrap()["id"], wait);
    assert_eq!(a.frame().await.unwrap()["id"], bye);
    assert!(a.frame().await.is_none());
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(a.end().await, End::Bye);
}

#[tokio::test]
async fn a_full_output_does_not_stop_the_other_direction() {
    let w = world();
    let (mut a, mut b) = (w.ready("A").await, w.ready("B").await);
    // B never reads: 2 in its inbox, 2 in the hub, 2 waiting to be published.
    let mut n = 0;
    loop {
        match a.send(n + 1, "x", json!({"k": "w"})).await {
            Ok(_) => n += 1,
            Err(code) => {
                assert_eq!(code, "WOULD_BLOCK");
                let now = a.ask("get", json!({})).await.unwrap();
                if now["writable"] == json!([]) && n == 6 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        assert!(n <= 6);
    }
    // Private work and the other direction continue.
    let p = a.command(n + 1, json!("still working"));
    a.ask("apply", p).await.unwrap();
    b.send(1, "y", json!({"n": 1})).await.unwrap();
    a.until(|g| g["ready"] == json!(["p"])).await;
    // One consumed message makes room for one more.
    let token = b.ask("peek", json!({"in": "q"})).await.unwrap()["token"].clone();
    let mut p = b.command(2, Value::Null);
    p["take"] = token;
    b.ask("apply", p).await.unwrap();
    a.until(|g| g["writable"] == json!(["x"])).await;
}

#[tokio::test]
async fn pausing_stops_exchanges_but_not_private_work() {
    let w = world();
    let (mut a, mut b) = (w.ready("A").await, w.ready("B").await);
    let change = |paused| Change::Pause { modules: vec!["A".into()], paused };
    w.engine.call(move |e| e.control(None, &change(true), Value::Null).unwrap()).await.unwrap();
    a.send(1, "x", json!({"k": "1"})).await.unwrap();
    a.send(2, "x", json!({"k": "2"})).await.unwrap();
    let clock = b.ask("get", json!({})).await.unwrap()["clock"].clone();
    let wait = b.ask("wait", json!({"seen": clock, "timeoutMs": 100})).await.unwrap();
    assert_eq!(wait["changed"], false, "nothing arrives while the sender is paused");
    w.engine.call(move |e| e.control(None, &change(false), Value::Null).unwrap()).await.unwrap();
    for (n, k) in [(1, "1"), (2, "2")] {
        b.until(|g| g["ready"] == json!(["q"])).await;
        let head = b.ask("peek", json!({"in": "q"})).await.unwrap();
        assert_eq!(head["data"]["k"], k);
        let mut p = b.command(n, Value::Null);
        p["take"] = head["token"].clone();
        b.ask("apply", p).await.unwrap();
    }
    assert_eq!(b.ask("peek", json!({"in": "q"})).await.unwrap()["empty"], true);
}

#[tokio::test]
async fn changing_queue_limits_wakes_a_sender_without_changing_connections() {
    let w = world();
    let mut a = w.ready("A").await;
    let pause = Change::Pause { modules: vec!["A".into()], paused: true };
    w.engine.call(move |e| e.control(None, &pause, Value::Null).unwrap()).await.unwrap();
    a.send(1, "x", json!({"k": "1"})).await.unwrap();
    a.send(2, "x", json!({"k": "2"})).await.unwrap();
    let full = a.ask("get", json!({})).await.unwrap();
    assert_eq!(full["writable"], json!([]));
    let limits = Limits { queue_items: 3, ..Limits::default() };
    let change = Change::Configure { base: 1, configuration: Value::Null, limits };
    w.engine.call(move |e| e.control(None, &change, Value::Null).unwrap()).await.unwrap();
    let now = a.ask("get", json!({})).await.unwrap();
    assert_eq!(now["writable"], json!(["x"]));
    assert_ne!(now["clock"], full["clock"]);
    a.send(3, "x", json!({"k": "3"})).await.unwrap();
}

#[tokio::test]
async fn the_storage_limit_changes_what_other_senders_can_do() {
    let w = world();
    let mut a = w.ready("A").await;
    let mut b = w.ready("B").await;
    let limits = Limits { store_bytes: 1 << 20, ..Limits::default() };
    let change = Change::Configure { base: 1, configuration: Value::Null, limits };
    w.engine.call(move |e| e.control(None, &change, Value::Null).unwrap()).await.unwrap();
    let pause = Change::Pause { modules: vec!["B".into()], paused: true };
    w.engine.call(move |e| e.control(None, &pause, Value::Null).unwrap()).await.unwrap();
    // B fills the database with private data and then releases some space.
    // A's own queue never changes.
    let initial = a.ask("get", json!({})).await.unwrap();
    assert_eq!(initial["writable"], json!(["x"]));
    for n in 1..=4 {
        b.send(n, "y", json!({"k": [n, "s".repeat(200_000)]})).await.unwrap();
    }
    b.ask("apply", b.command(5, json!("s".repeat(250_000)))).await.unwrap();
    assert!(w.engine.call(|e| e.store().is_full().unwrap()).await.unwrap());
    let full = a.ask("get", json!({})).await.unwrap();
    assert_eq!(full["writable"], json!([]));
    assert_ne!(full["clock"], initial["clock"]);
    b.ask("apply", b.command(6, Value::Null)).await.unwrap();
    assert!(!w.engine.call(|e| e.store().is_full().unwrap()).await.unwrap());
    let free = a.ask("get", json!({})).await.unwrap();
    assert_eq!(free["writable"], json!(["x"]));
    assert_ne!(free["clock"], full["clock"]);
}

#[tokio::test]
async fn a_replaced_process_cannot_change_anything() {
    let w = world();
    let mut old = w.ready("A").await;
    let new = w.ready("A").await;
    let stale = old.command(1, json!("late"));
    assert_eq!(old.ask("apply", stale).await, Err("FENCED".into()));
    assert_eq!((old.generation, new.generation), (1, 2));
}

#[tokio::test]
async fn notices_arrive_only_when_asked_for() {
    let w = world();
    let mut b = w.connect("B").await;
    b.hello("B", &["events/1"]).await.unwrap();
    let mut a = w.ready("A").await;
    a.send(1, "x", json!({"k": "w"})).await.unwrap();
    loop {
        let notice = b.frame().await.unwrap();
        assert_eq!(notice, json!({"event": "ready", "p": {}}));
        if !w.engine.seat("B").view.borrow().ready.is_empty() {
            break;
        }
    }
    w.engine.seat("B").update(|v| v.stopping = true);
    while b.frame().await.unwrap()["event"] != "stopping" {}
    // The other end hears nothing it did not ask for.
    w.engine.seat("A").update(|v| v.stopping = true);
    a.ask("get", json!({})).await.unwrap();
    a.stop.send(true).unwrap();
    assert_eq!(a.end().await, End::Stopped);
}

#[tokio::test]
async fn a_closed_answer_pipe_is_not_a_timeout() {
    let w = world();
    let generation = w.engine.call(|e| e.start_generation("B").unwrap()).await.unwrap();
    let peer = Peer {
        module: "B".into(),
        generation,
        rev: 1,
        ports: ports(&["q"], &["y"]),
        has_actions: false,
    };
    let (mut requests, reader) = tokio::io::duplex(1024);
    let (answers, writer) = tokio::io::duplex(1024);
    let (_stop, stopped) = watch::channel(false);
    // During a crash the module can close its input before its output.
    drop(answers);
    let frame = encode(&json!({"id": 1, "op": "hello", "p": {
        "major": 1, "minor": 0, "features": [], "in": {"q": ["text"]}, "out": {"y": ["json"]}
    }}))
    .unwrap();
    requests.write_all(&frame).await.unwrap();
    let end = session::serve(w.engine.clone(), peer, reader, writer, stopped, |_| ()).await;
    assert_eq!(end, End::Closed);
}

#[tokio::test]
async fn one_unread_answer_is_enough_to_time_out() {
    let w = world();
    let mut a = w.ready("A").await;
    a.ask("apply", a.command(1, json!("s".repeat(200_000)))).await.unwrap();
    // One answer cannot fit in the pipe. No further request will be sent.
    a.submit("get", json!({})).await;
    assert!(matches!(a.end().await, End::Failed(m) if m.contains("does not read")));
}

#[tokio::test]
async fn a_module_that_does_not_read_is_disconnected() {
    let w = world();
    let mut a = w.ready("A").await;
    // Never read the answers. The buffer in between holds 64 KiB.
    let mut p = a.command(1, json!("s".repeat(200_000)));
    p["rev"] = json!(1);
    a.ask("apply", p).await.unwrap();
    let started = Instant::now();
    let get = encode(&json!({"id": 900, "op": "get", "p": {}})).unwrap();
    while !a.session.is_finished() && started.elapsed() < Duration::from_secs(20) {
        let write = a.writer.write_all(&get);
        let _ = tokio::time::timeout(Duration::from_millis(100), write).await;
    }
    assert!(matches!(a.end().await, End::Failed(m) if m.contains("does not read")));
}

/// Like `ready`, for the format `bytes/1` at every port.
async fn with_attachments(w: &World, module: &'static str) -> Client {
    let mut c = w.connect(module).await;
    let all = json!(["text", "json", "bytes/1"]);
    let (inputs, outputs) = if module == "A" {
        (json!({"p": all}), json!({"x": all, "free": all}))
    } else {
        (json!({"q": all}), json!({"y": all}))
    };
    let hello =
        json!({"major": 1, "minor": 0, "features": ["bytes/1"], "in": inputs, "out": outputs});
    c.ask("hello", hello).await.unwrap();
    c
}

#[tokio::test]
async fn attachments_are_stored_sent_and_read_over_the_connection() {
    let w = world();
    let (mut a, mut b) = (with_attachments(&w, "A").await, with_attachments(&w, "B").await);
    let contents: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
    let begun = a.ask("begin", json!({"size": contents.len()})).await.unwrap();
    let handle = begun["attachment"].clone();
    // All at once: requests about attachments are carried out in order.
    for (i, chunk) in contents.chunks(65_536).enumerate() {
        let offset = i * 65_536;
        let put = json!({"attachment": handle, "offset": offset, "data": to_base64(chunk)});
        a.submit("put", put).await;
    }
    let message = json!({"data": {"k": handle}, "type": {"k": "bytes/1"}});
    let mut p = a.command(1, json!(null));
    p["send"] = json!({"out": "x", "value": message});
    let id = a.submit("apply", p).await;
    for _ in 0..3 {
        let answer = a.frame().await.unwrap();
        assert!(answer.get("ok").is_some(), "{answer}");
        assert!(answer["id"].as_u64().unwrap() <= id);
    }

    b.until(|g| g["ready"] == json!(["q"])).await;
    let head = b.ask("peek", json!({"in": "q"})).await.unwrap();
    assert_eq!((&head["data"]["k"], &head["type"]["k"]), (&handle, &json!("bytes/1")));
    let part = json!({"attachment": handle, "offset": 65_530, "length": 65_536});
    let read = b.ask("read", part.clone()).await.unwrap();
    let expected = json!({"data": to_base64(&contents[65_530..]), "size": 70_000});
    assert_eq!((&read["data"], &read["size"]), (&expected["data"], &expected["size"]));
    let mut p = b.command(1, json!(null));
    p["take"] = head["token"].clone();
    p["hold"] = json!([handle]);
    b.ask("apply", p).await.unwrap();
    assert_eq!(b.ask("get", json!({})).await.unwrap()["held"], json!([handle]));
    b.ask("read", part.clone()).await.unwrap();
    // The next process still holds it, and can give it up.
    let mut b = with_attachments(&w, "B").await;
    b.ask("read", part.clone()).await.unwrap();
    let mut p = b.command(2, json!(null));
    p["hold"] = json!([]);
    b.ask("apply", p).await.unwrap();
    assert_eq!(b.ask("read", part).await, Err("DENIED".into()));
}

#[tokio::test]
async fn features_have_to_be_agreed_on() {
    let w = world();
    let mut a = w.ready("A").await;
    for (op, p) in [
        ("begin", json!({"size": 1})),
        ("put", json!({"attachment": "", "offset": 0, "data": ""})),
        ("read", json!({"attachment": "", "offset": 0, "length": 1})),
    ] {
        assert_eq!(a.ask(op, p).await, Err("UNSUPPORTED".into()));
    }
    let mut p = a.command(1, json!(null));
    p["hold"] = json!([]);
    assert_eq!(a.ask("apply", p).await, Err("BAD_SHAPE".into()));
    let now = a.ask("get", json!({})).await.unwrap();
    assert!(now.get("held").is_none() && now.get("action").is_none());

    let mut a = with_attachments(&w, "A").await;
    for p in [
        json!({"attachment": "", "offset": 0, "data": "a"}),
        json!({"attachment": "", "offset": 0, "data": [1]}),
        json!({"attachment": "", "offset": -1, "data": ""}),
    ] {
        assert_eq!(a.ask("put", p).await, Err("BAD_SHAPE".into()));
    }
    for length in [0, 65_537] {
        let p = json!({"attachment": "", "offset": 0, "length": length});
        assert_eq!(a.ask("read", p).await, Err("BAD_SHAPE".into()));
    }

    // Using the format without knowing the feature is a mistake, and so is a
    // package with actions whose program does not know them.
    let hello = |format: &str, features: Value| {
        let (inputs, outputs) = (json!({"q": [format]}), json!({"y": ["json"]}));
        json!({"major": 1, "minor": 0, "features": features, "in": inputs, "out": outputs})
    };
    let mut b = w.connect("B").await;
    assert_eq!(b.ask("hello", hello("bytes/1", json!([]))).await, Err("BAD_SHAPE".into()));
    let mut b = w.connect_as("B", true).await;
    assert_eq!(b.ask("hello", hello("text", json!([]))).await, Err("BAD_SHAPE".into()));
}

#[tokio::test]
async fn a_delivered_action_loses_its_deadline_before_a_restart() {
    let w = world();
    let mut old = w.ready("B").await;
    let request = Change::Request {
        module: "B".into(),
        action: "first".into(),
        values: json!({}),
        within: Some(3600),
    };
    w.engine.call(move |e| e.control(None, &request, json!({}))).await.unwrap().unwrap();
    let expiry = || w.engine.call(|e| e.store().next_expiry());
    // A process without the feature did not see the request.
    assert!(old.ask("get", json!({})).await.unwrap().get("action").is_none());
    old.stop.send(true).unwrap();
    assert_eq!(old.end().await, End::Stopped);
    assert!(expiry().await.unwrap().is_some());
    let mut b = w.connect_as("B", true).await;
    b.hello("B", &["actions/1"]).await.unwrap();
    let action = b.ask("get", json!({})).await.unwrap()["action"].clone();
    assert_eq!(action["name"], "first");
    b.stop.send(true).unwrap();
    assert_eq!(b.end().await, End::Stopped);
    let mut next = w.connect_as("B", true).await;
    next.hello("B", &["actions/1"]).await.unwrap();
    assert_eq!(expiry().await.unwrap(), None);
    assert_eq!(next.ask("get", json!({})).await.unwrap()["action"], action);
}

#[tokio::test]
async fn an_action_expires_only_until_a_process_knows_it() {
    let w = world();
    let mut b = w.connect_as("B", true).await;
    b.hello("B", &["actions/1"]).await.unwrap();
    assert_eq!(b.ask("get", json!({})).await.unwrap()["action"], Value::Null);
    let request = |name: &str| Change::Request {
        module: "B".into(),
        action: name.into(),
        values: json!({"n": 1}),
        within: Some(1),
    };
    let ask = async |name: &str| {
        let change = request(name);
        w.engine.call(move |e| e.control(None, &change, json!({}))).await.unwrap().unwrap();
    };
    ask("first").await;
    ask("second").await;
    let now = b.until(|g| !g["action"].is_null()).await;
    assert_eq!(
        (&now["action"]["name"], &now["action"]["values"]),
        (&json!("first"), &json!({"n": 1}))
    );
    // Both are late now. The process has the first one and may finish it.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let mut p = b.command(1, json!("done"));
    p["take"] = now["action"]["token"].clone();
    b.ask("apply", p).await.unwrap();
    assert_eq!(b.ask("get", json!({})).await.unwrap()["action"], Value::Null);
    let records = w.engine.call(|e| e.store().action_records(None, 9)).await.unwrap().unwrap();
    let states: Vec<&str> = records.iter().map(|r| r.state.as_str()).collect();
    assert_eq!(states, ["expired", "done"]);
    assert_eq!(w.engine.call(|e| e.counters().missed).await.unwrap(), 0);
}

#[tokio::test]
async fn closing_the_connection_releases_only_temporary_uploads() {
    for end in [End::Bye, End::Closed, End::Stopped] {
        let w = world();
        let mut a = with_attachments(&w, "A").await;
        let keep = a.ask("begin", json!({"size":0})).await.unwrap()["attachment"].clone();
        let mut c = a.command(1, json!("saved"));
        c["hold"] = json!([keep]);
        a.ask("apply", c).await.unwrap();
        let half = a.ask("begin", json!({"size":90000})).await.unwrap()["attachment"].clone();
        let data = to_base64(&vec![7; dolly_store::CHUNK as usize]);
        a.ask("put", json!({"attachment":half, "offset":0, "data":data})).await.unwrap();
        a.ask("begin", json!({"size":0})).await.unwrap();
        match end {
            End::Bye => {
                a.ask("bye", json!({})).await.unwrap();
            }
            End::Closed => a.writer.shutdown().await.unwrap(),
            End::Stopped => a.stop.send(true).unwrap(),
            End::Failed(_) => unreachable!(),
        }
        assert_eq!(a.end().await, end);
        let held = w.engine.call(|e| e.store().held_now("A")).await.unwrap();
        assert_eq!(held, [keep.as_str().unwrap()], "{end:?}");
    }
}

#[tokio::test]
async fn a_late_close_keeps_the_next_process_upload_and_alarm() {
    let w = world();
    let mut old = with_attachments(&w, "A").await;
    old.ask("begin", json!({"size":0})).await.unwrap();
    old.ask("wake", json!({"afterMs":60000})).await.unwrap();
    let mut new = with_attachments(&w, "A").await;
    assert_eq!(new.ask("get", json!({})).await.unwrap()["due"], Value::Null);
    let key = new.ask("begin", json!({"size":0})).await.unwrap()["attachment"].clone();
    new.ask("wake", json!({"afterMs":60000})).await.unwrap();
    let due = new.ask("get", json!({})).await.unwrap()["due"].clone();
    assert!(due.is_number());
    assert_eq!(old.ask("wake", json!({"afterMs":null})).await, Err("FENCED".into()));
    old.writer.shutdown().await.unwrap();
    assert_eq!(old.end().await, End::Closed);
    assert_eq!(new.ask("get", json!({})).await.unwrap()["due"], due);
    let held = w.engine.call(|e| e.store().held_now("A")).await.unwrap();
    assert_eq!(held, [key.as_str().unwrap()]);
}

#[tokio::test]
async fn a_removed_module_cannot_release_uploads_of_another_with_the_same_name() {
    let w = world();
    let mut old = with_attachments(&w, "A").await;
    old.ask("begin", json!({"size":0})).await.unwrap();
    let (generation, key) = w
        .engine
        .call(|e| {
            let mut graph = e.store().graph().clone();
            let mut only_b = graph.clone();
            only_b.ports.remove("A");
            only_b.feedback.clear();
            only_b.hubs.clear();
            only_b.rev = 2;
            graph.rev = 3;
            let b = ("B".into(), "mb".into());
            let a = ("A".into(), "replacement".into());
            for (graph, identities) in
                [(only_b, BTreeMap::from([b.clone()])), (graph, BTreeMap::from([a, b]))]
            {
                let change = Change::Reconnect {
                    base: graph.rev - 1,
                    configuration: Value::Null,
                    limits: e.store().limits().clone(),
                    graph: Box::new(graph),
                    identities,
                    discard: true,
                };
                e.control(None, &change, json!({})).unwrap();
            }
            let g = e.start_generation("A").unwrap();
            (g, e.store().begin_attachment("A", g, 0).unwrap())
        })
        .await
        .unwrap();
    assert_eq!(old.generation, generation);
    assert_eq!(old.ask("begin", json!({"size":0})).await, Err("FENCED".into()));
    old.writer.shutdown().await.unwrap();
    assert_eq!(old.end().await, End::Closed);
    assert_eq!(w.engine.call(|e| e.store().held_now("A")).await.unwrap(), [key]);
}

#[tokio::test]
async fn a_busy_database_delays_cleanup_without_restarting_the_module() {
    let w = world();
    let mut a = with_attachments(&w, "A").await;
    let key = a.ask("begin", json!({"size":0})).await.unwrap()["attachment"].clone();
    let mut other = rusqlite::Connection::open(w.directory.path().join("local.db")).unwrap();
    let lock = other.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
    a.ask("bye", json!({})).await.unwrap();
    assert_eq!(a.end().await, End::Bye);
    let (failed, held) =
        w.engine.call(|e| (e.counters().failed, e.store().held_now("A"))).await.unwrap();
    assert!(failed > 0);
    assert_eq!(held, [key.as_str().unwrap()]);
    assert!(!w.engine.call(|e| e.is_quiet()).await.unwrap());
    lock.rollback().unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let progress = w.engine.progress.notified();
            tokio::pin!(progress);
            progress.as_mut().enable();
            if w.engine.call(|e| e.store().held_now("A").is_empty()).await.unwrap() {
                break;
            }
            progress.await;
        }
    })
    .await
    .unwrap();
    assert!(w.engine.call(|e| e.is_quiet()).await.unwrap());
}

#[tokio::test]
async fn cleanup_that_can_wake_a_sender_is_not_idle() {
    let w = world();
    w.engine
        .call(|e| {
            let g = e.start_generation("A").unwrap();
            let s = e.store();
            let key = s.begin_attachment("A", g, 1).unwrap();
            s.put_chunk("A", g, &key, 0, b"x").unwrap();
            s.release_uploads("A", g).unwrap();
            assert!(s.has_garbage());
            assert!(!e.is_quiet());
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn frequent_status_queries_cannot_starve_attachment_cleanup() {
    let w = world();
    let g = w.engine.call(|e| e.start_generation("A").unwrap()).await.unwrap();
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (proceed, wait) = std::sync::mpsc::channel();
    let blocked = w.engine.attachment("A", move |_| {
        entered.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(10)).unwrap();
        Ok(())
    });
    ready.await.unwrap();
    let upload = w.engine.attachment("A", move |s| {
        let key = s.begin_attachment("A", g, 1)?;
        s.put_chunk("A", g, &key, 0, b"x")?;
        s.release_uploads("A", g)
    });
    // One read and 31 queries fill each batch of 32 commands per turn.
    // Poll each query once to enqueue it without waiting for the reply.
    let mut last = None;
    for _ in 0..128 {
        last = Some(w.engine.attachment("B", |s| Ok(s.has_garbage())));
        for _ in 0..31 {
            let mut query = std::pin::pin!(w.engine.call(|e| e.counters().failed));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(query.as_mut().poll(&mut cx).is_pending());
        }
    }
    proceed.send(()).unwrap();
    blocked.await.unwrap();
    upload.await.unwrap();
    assert!(!last.unwrap().await.unwrap());
}

#[tokio::test]
async fn a_writer_restart_cleans_up_even_if_the_module_never_runs_again() {
    let w = world();
    let keep = w
        .engine
        .call(|e| {
            let g = e.start_generation("A").unwrap();
            let s = e.store();
            let key = s.begin_attachment("A", g, 3).unwrap();
            s.put_chunk("A", g, &key, 0, b"old").unwrap();
            let keep = s.begin_attachment("A", g, 0).unwrap();
            let c = dolly_store::Commit {
                generation: g,
                version: 1,
                hold: Some(vec![keep.clone()]),
                ..Default::default()
            };
            s.commit("A", &c).unwrap();
            keep
        })
        .await
        .unwrap();
    let w = w.reopen().await;
    let all = w.engine.call(|e| e.store().held_now("A")).await.unwrap();
    assert_eq!(all, [keep]);
}

#[tokio::test]
async fn disconnect_after_pending_uploads_preserves_submission_order() {
    let w = world();
    let mut a = with_attachments(&w, "A").await;
    let keep = a.ask("begin", json!({"size":0})).await.unwrap()["attachment"].clone();
    let mut c = a.command(1, json!("saved"));
    c["hold"] = json!([keep]);
    // Both requests must already be queued when the writer resumes.
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (proceed, wait) = std::sync::mpsc::channel();
    let blocked = w.engine.attachment("A", move |_| {
        entered.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(10)).unwrap();
        Ok(())
    });
    ready.await.unwrap();
    a.submit("apply", c).await;
    a.submit("begin", json!({"size": 0})).await;
    a.writer.shutdown().await.unwrap();
    assert!(a.frame().await.is_none());
    proceed.send(()).unwrap();
    blocked.await.unwrap();
    assert_eq!(a.end().await, End::Closed);
    let (v, holds, all) = w
        .engine
        .call(|e| {
            let s = e.store();
            (s.snapshot("A").unwrap().version, s.held("A"), s.held_now("A"))
        })
        .await
        .unwrap();
    assert_eq!(v, 1);
    assert_eq!(holds, [keep.as_str().unwrap()]);
    assert_eq!(all, holds);
}

#[tokio::test]
async fn freeing_abandoned_chunks_wakes_an_unrelated_sender() {
    let w = world();
    let limits = Limits { store_bytes: 1 << 20, ..Limits::default() };
    let change = Change::Configure { base: 1, configuration: Value::Null, limits };
    w.engine.call(move |e| e.control(None, &change, Value::Null).unwrap()).await.unwrap();
    let mut a = with_attachments(&w, "A").await;
    let mut b = w.ready("B").await;
    let used = w.engine.call(|e| e.store().levels().unwrap().file_bytes).await.unwrap();
    let size = (1 << 20) - used;
    let h = a.ask("begin", json!({"size":size})).await.unwrap()["attachment"].clone();
    for offset in (0..size).step_by(dolly_store::CHUNK as usize) {
        let length = (size - offset).min(dolly_store::CHUNK);
        let data = to_base64(&vec![9; length as usize]);
        match a.ask("put", json!({"attachment":h,"offset":offset,"data":data})).await {
            Ok(_) => {}
            Err(e) if e == "WOULD_BLOCK" => break,
            Err(e) => panic!("{e}"),
        }
    }
    assert!(w.engine.call(|e| e.store().is_full().unwrap()).await.unwrap());
    let full = b.ask("get", json!({})).await.unwrap();
    assert_eq!(full["writable"], json!([]));
    a.writer.shutdown().await.unwrap();
    assert_eq!(a.end().await, End::Closed);
    let free = b.until(|v| v["writable"] == json!(["y"])).await;
    assert_ne!(free["clock"], full["clock"]);
    assert!(w.engine.call(|e| e.store().held_now("A").is_empty()).await.unwrap());
}

#[tokio::test]
async fn current_is_negotiated_separately_from_event_and_message_delivery() {
    let w = world();
    let mut old = w.ready("A").await;
    assert_eq!(old.ask("current", json!({"in":"p"})).await.unwrap_err(), "UNSUPPORTED");
    let mut first = old.command(1, Value::Null);
    first["current"] = json!({"x":12});
    assert_eq!(old.ask("apply", first).await.unwrap_err(), "BAD_SHAPE");
    assert!(old.ask("get", json!({})).await.unwrap().get("current").is_none());
    let mut a = w.connect("A").await;
    let mut b = w.connect("B").await;
    a.hello("A", &["current/1"]).await.unwrap();
    b.hello("B", &["current/1"]).await.unwrap();
    assert_eq!(b.ask("current", json!({"in":"y"})).await.unwrap_err(), "DENIED");
    let empty = b.ask("current", json!({"in":"q"})).await.unwrap();
    assert_eq!(empty["values"], json!([]));
    let mut first = a.command(1, json!({"private":42}));
    first["current"] = json!({"x":{"answer":21},"free":false});
    a.ask("apply", first.clone()).await.unwrap();
    a.ask("apply", first).await.unwrap();
    let ready = b.until(|now| now["current"]["q"].is_number()).await;
    assert_eq!(ready["ready"], json!([]));
    let one = b.ask("current", json!({"in":"q"})).await.unwrap();
    assert_eq!(one["values"].as_array().unwrap().len(), 1);
    assert_eq!(one["values"][0]["value"], json!({"answer":21}));
    assert_eq!(one["version"], ready["current"]["q"]);
    let mut same = a.command(2, json!("new private state"));
    same["current"] = json!({"x":{"answer":21}});
    a.ask("apply", same).await.unwrap();
    let still = b.ask("current", json!({"in":"q"})).await.unwrap();
    assert_eq!(one, still);
    a.send(3, "x", json!({"m":"one"})).await.unwrap();
    b.until(|now| !now["ready"].as_array().unwrap().is_empty()).await;
    let head = b.ask("peek", json!({"in":"q"})).await.unwrap();
    assert_eq!(head["source"], one["values"][0]["source"]);
    let mut clear = a.command(4, Value::Null);
    clear["current"] = json!({"x":null});
    a.ask("apply", clear).await.unwrap();
    b.until(|now| now["current"] == json!({})).await;
    assert_eq!(b.ask("current", json!({"in":"q"})).await.unwrap()["values"], json!([]));
    assert_eq!(b.ask("peek", json!({"in":"q"})).await.unwrap()["ref"], head["ref"]);
    let mut legacy = w.ready("B").await;
    let before = legacy.ask("peek", json!({"in":"q"})).await.unwrap();
    assert!(before.get("source").is_none());
    assert_eq!(before["ref"], head["ref"]);
}
