//! One connection to one module process.
//!
//! Requests are answered independently of each other: an unanswered `wait` or
//! `apply` does not delay a `get`. Reading, writing and answering are separate,
//! so a module may keep sending requests while answers are on their way.

use crate::activity::Formats;
use crate::engine::{Activity, Handle, Seat, View};
use dolly_graph::Ports;
use dolly_store::{Arrival, Commit, Store, StoreError};
use dolly_wire::frame::{self, Decoder};
use dolly_wire::protocol::{
    self, ACTIONS, Apply, BYTES, CURRENT, EVENTS, Envelope, FEATURES, Hello, MAX_IN_FLIGHT,
    Request, Wait, response,
};
use dolly_wire::{ErrorCode, MAX_STATE, MAX_VALUE, Message, Rejection};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until, timeout};

/// Time for the first request of a new process.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(20);
/// A module that does not read its answers for this long is disconnected.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// The module said goodbye.
    Bye,
    /// The module closed the stream without `bye`.
    Closed,
    /// The module broke the protocol, or did not read its answers.
    Failed(String),
    /// The host ended the connection.
    Stopped,
}

type Outcome = Result<Map<String, Value>, Rejection>;

struct Answer {
    id: u64,
    outcome: Outcome,
    clock: u64,
    was_apply: bool,
}

struct Agreement {
    inputs: BTreeMap<String, BTreeSet<String>>,
    outputs: BTreeMap<String, BTreeSet<String>>,
    events: bool,
    current: bool,
    actions: bool,
    /// Inputs at which the module accepts attachments, if it knows them at all.
    attachments: Option<Vec<String>>,
}

struct Session {
    seat: Arc<Seat>,
    engine: Handle,
    generation: u64,
    rev: u64,
    ports: Ports,
    has_actions: bool,
    agreed: Option<Agreement>,
    out: mpsc::Sender<Vec<u8>>,
    /// Unanswered requests and, for each wait, the clock it was called with.
    open: BTreeMap<u64, Option<u64>>,
    applying: bool,
    /// Even an unanswered begin may already be in the writer's queue.
    began_upload: bool,
    answers: JoinSet<Answer>,
    alarms: u64,
    /// Request id of a `bye` that waits for the other answers.
    leaving: Option<u64>,
    /// Lets unanswered waits return early.
    hurry: watch::Sender<bool>,
}

/// The process on the other end, as the host knows it. The connection itself
/// cannot claim to be another module.
pub struct Peer {
    pub module: String,
    pub generation: u64,
    /// Version of the connections that the process was started with. Later ones
    /// do not concern it, or it would have been replaced.
    pub rev: u64,
    /// Ports from the package manifest.
    pub ports: Ports,
    /// Whether the package declares actions.
    pub has_actions: bool,
}

/// Serves the connection until it ends. `stop` ends it from the host's side.
/// `greeted` is called once the module has introduced itself correctly, with
/// whether it accepts notices.
pub async fn serve(
    engine: Handle,
    peer: Peer,
    reader: impl AsyncRead + Unpin,
    writer: impl AsyncWrite + Unpin + Send + 'static,
    mut stop: watch::Receiver<bool>,
    greeted: impl FnOnce(bool),
) -> End {
    let Peer { module, generation, rev, ports, has_actions } = peer;
    let seat = engine.seat(&module);
    let (out, frames) = mpsc::channel(MAX_IN_FLIGHT * 2);
    let writing = tokio::spawn(write_frames(writer, frames));
    let mut session = Session {
        seat: seat.clone(),
        engine,
        generation,
        rev,
        ports,
        has_actions,
        agreed: None,
        out,
        open: BTreeMap::new(),
        applying: false,
        began_upload: false,
        answers: JoinSet::new(),
        alarms: seat.view.borrow().alarm,
        leaving: None,
        hurry: watch::channel(false).0,
    };
    // A single large answer can fill the pipe. Notice the timeout even if
    // there is never another request that would try to send an answer.
    let out = session.out.clone();
    let end = tokio::select! {
        end = session.run(reader, greeted) => end,
        _ = stop.wait_for(|s| *s) => End::Stopped,
        _ = out.closed() => End::Closed,
    };
    drop(out);
    session.answers.shutdown().await;
    {
        let mut activity = seat.activity.lock().expect("no panic while held");
        seat.view.send_if_modified(|v| {
            if v.generation != generation {
                return false;
            }
            *activity = Activity::default();
            v.due.take().is_some()
        });
    }
    let cleanup = session.began_upload.then(|| session.engine.release_uploads(seat, generation));
    drop(session);
    // Deliver what is already queued, such as the answer to `bye`.
    // A process that exits can close its answer pipe first. Only the writer
    // knows whether the pipe closed or the module actually stopped reading.
    let end = match (end, timeout(WRITE_TIMEOUT, writing).await) {
        (End::Closed, Ok(Ok(reason))) => reason,
        (end, _) => end,
    };
    if let Some(done) = cleanup {
        // Replacement, removal and writer shutdown can discard queued work.
        // The next generation or worker clears any remaining temporary holds.
        let _ = done.await;
    }
    end
}

async fn write_frames(
    mut writer: impl AsyncWrite + Unpin,
    mut frames: mpsc::Receiver<Vec<u8>>,
) -> End {
    while let Some(bytes) = frames.recv().await {
        let write = async {
            writer.write_all(&bytes).await?;
            writer.flush().await
        };
        match timeout(WRITE_TIMEOUT, write).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => break,
            Err(_) => return stalled(),
        }
    }
    End::Closed
}

impl Session {
    async fn run(&mut self, mut reader: impl AsyncRead + Unpin, greeted: impl FnOnce(bool)) -> End {
        let mut decoder = Decoder::new();
        let mut buffer = vec![0; 1 << 16];
        let mut greeted = Some(greeted);
        let hello_deadline = Instant::now() + HELLO_TIMEOUT;
        let mut changes = self.seat.view.subscribe();
        let mut told_to_stop = false;
        loop {
            let due = {
                let view = self.seat.view.borrow();
                view.due.filter(|_| view.generation == self.generation)
            };
            let alarm_at = due
                .map(|(_, ms)| Instant::from_std(self.engine.origin + Duration::from_millis(ms)));
            let events = self.agreed.as_ref().is_some_and(|a| a.events);
            tokio::select! {
                biased;
                Some(done) = self.answers.join_next() => {
                    if let Ok(answer) = done
                        && let Err(end) = self.finish(answer).await
                    {
                        return end;
                    }
                }
                _ = sleep_until(alarm_at.unwrap_or_else(Instant::now)), if alarm_at.is_some() => {
                    let (number, _) = due.expect("alarm_at is set");
                    self.seat.view.send_if_modified(|v| {
                        if v.generation != self.generation || v.due != due {
                            return false;
                        }
                        v.due = None;
                        v.alarm = number;
                        v.clock += 1;
                        true
                    });
                }
                read = reader.read(&mut buffer), if self.leaving.is_none() => {
                    match read {
                        Ok(0) | Err(_) if decoder.is_empty() => return End::Closed,
                        Ok(0) | Err(_) => return End::Failed("the stream ended inside a frame".into()),
                        Ok(n) => decoder.push(&buffer[..n]),
                    }
                    while self.leaving.is_none() {
                        let value = match decoder.next_frame() {
                            Ok(None) => break,
                            Ok(Some(value)) => value,
                            Err(e) => return End::Failed(e.to_string()),
                        };
                        if let Err(end) = self.request(value).await {
                            return end;
                        }
                    }
                    if let Some(agreed) = &self.agreed
                        && let Some(greeted) = greeted.take()
                    {
                        greeted(agreed.events);
                    }
                }
                _ = sleep_until(hello_deadline), if self.agreed.is_none() => {
                    return End::Failed("no hello in time".into());
                }
                _ = changes.changed(), if events => {
                    let stopping = changes.borrow_and_update().stopping;
                    if stopping && !told_to_stop {
                        told_to_stop = true;
                        if self.send(&json!({"event": "stopping", "p": {}})).await.is_err() {
                            return End::Closed;
                        }
                    } else if self.out.capacity() == self.out.max_capacity()
                        && self.send(&json!({"event": "ready", "p": {}})).await.is_err()
                    {
                        // A notice is only sent while no other frame waits, so
                        // many changes become one notice.
                        return End::Closed;
                    }
                }
            }
            if let Some(id) = self.leaving
                && self.open.is_empty()
            {
                let clock = self.seat.view.borrow().clock;
                let _ = self.send(&response(id, Ok(Map::new()), clock)).await;
                return End::Bye;
            }
        }
    }

    async fn send(&self, value: &Value) -> Result<(), ()> {
        let bytes = frame::encode(value).expect("every answer fits, see dolly-wire/tests");
        self.out.send(bytes).await.map_err(|_| ())
    }

    fn note_activity(&self, change: impl FnOnce(&mut Activity)) {
        let mut activity = self.seat.activity.lock().expect("no panic while held");
        if self.seat.view.borrow().generation != self.generation {
            return;
        }
        change(&mut activity);
        activity.in_flight = self.open.len();
        activity.waiting_since = match self.open.len() {
            1 => self.open.values().next().copied().flatten(),
            _ => None,
        };
        drop(activity);
        self.engine.progress.notify_waiters();
    }

    async fn finish(&mut self, answer: Answer) -> Result<(), End> {
        self.open.remove(&answer.id);
        if answer.was_apply {
            self.applying = false;
        }
        let has_saved = answer.was_apply && answer.outcome.is_ok();
        self.note_activity(|a| {
            if has_saved {
                a.fruitless = 0;
            }
        });
        let value = response(answer.id, answer.outcome, answer.clock);
        self.send(&value).await.map_err(|()| End::Closed)
    }

    /// Handles one frame. An error ends the connection.
    async fn request(&mut self, value: Value) -> Result<(), End> {
        let (id, outcome) = match Envelope::from_value(value) {
            Err(None) => return Err(End::Failed("a request has no usable id".into())),
            Err(Some((id, rejection))) => (id, Err(rejection)),
            Ok(envelope) => (envelope.id, Request::parse(&envelope.op, envelope.parameters)),
        };
        if self.open.contains_key(&id) {
            return Err(End::Failed(format!("request id {id} is still in use")));
        }
        if self.seat.view.borrow().generation != self.generation {
            let replaced = Rejection::new(ErrorCode::Fenced, "this process has been replaced");
            return self.answer(id, Err(replaced)).await;
        }
        let request = match outcome {
            Ok(request) => request,
            Err(rejection) => return self.answer(id, Err(rejection)).await,
        };
        if let Request::Hello(hello) = request {
            let outcome = self.hello(hello);
            let refused = outcome.as_ref().err().map(ToString::to_string);
            self.answer(id, outcome).await?;
            return refused.map_or(Ok(()), |r| Err(End::Failed(format!("hello refused: {r}"))));
        }
        if self.agreed.is_none() {
            let rejection = Rejection::new(ErrorCode::BadShape, "the first request must be hello");
            return self.answer(id, Err(rejection)).await;
        }
        if self.open.len() >= MAX_IN_FLIGHT {
            let text = format!("more than {MAX_IN_FLIGHT} unanswered requests");
            return self.answer(id, Err(Rejection::new(ErrorCode::Busy, text))).await;
        }
        match request {
            Request::Hello(_) => unreachable!("handled above"),
            Request::Get => {
                self.note_activity(|a| a.fruitless = a.fruitless.saturating_add(1));
                let mut view = self.seat.read();
                if self.agreed.as_ref().is_some_and(|a| a.actions)
                    && view.action.as_ref().is_some_and(|a| a.can_expire())
                {
                    let (module, generation) = (self.seat.name.clone(), self.generation);
                    match self.engine.call(move |e| e.give_action(&module, generation)).await {
                        Ok(Ok(current)) => view = current,
                        Ok(Err(r)) => return self.answer(id, Err(r)).await,
                        Err(_) => return Err(End::Stopped),
                    }
                }
                let fields = self.get(&view);
                self.reply(id, Ok(fields), view.clock).await
            }
            Request::Current(p) => {
                self.note_activity(|a| a.fruitless = a.fruitless.saturating_add(1));
                let view = self.seat.read();
                self.reply(id, self.values(&view, &p.input), view.clock).await
            }
            Request::Peek(p) => {
                let (head, clock) = if let Some(answer) = self.seat.peek(&p.input) {
                    answer
                } else {
                    let (module, generation) = (self.seat.name.clone(), self.generation);
                    let input = p.input.clone();
                    match self.engine.call(move |e| e.peek(&module, generation, &input)).await {
                        Ok(Ok(answer)) => answer,
                        Ok(Err(r)) => return self.answer(id, Err(r)).await,
                        Err(_) => return Err(End::Stopped),
                    }
                };
                let outcome = self.peek(head.as_deref(), &p.input);
                self.reply(id, outcome, clock).await
            }
            Request::Notify => {
                self.engine.notify(&self.seat.name);
                self.answer(id, Ok(fields(json!({"accepted": true})))).await
            }
            Request::Wake(w) => {
                self.alarms += 1;
                let now = self.engine.origin.elapsed().as_millis() as u64;
                let due = w.after_ms.map(|ms| (self.alarms, now + ms));
                if !self.seat.view.send_if_modified(|v| {
                    if v.generation != self.generation {
                        return false;
                    }
                    v.due = due;
                    v.clock += 1;
                    true
                }) {
                    let replaced =
                        Rejection::new(ErrorCode::Fenced, "this process has been replaced");
                    return self.answer(id, Err(replaced)).await;
                }
                self.answer(id, Ok(fields(json!({"alarm": self.alarms})))).await
            }
            Request::Status(s) => {
                self.status(id, s.reference);
                Ok(())
            }
            Request::Wait(w) => {
                self.wait(id, w);
                Ok(())
            }
            Request::Apply(a) => match self.check_apply(a) {
                Ok(commit) => {
                    self.apply(id, commit);
                    Ok(())
                }
                Err(rejection) => self.answer(id, Err(rejection)).await,
            },
            Request::Begin(_) | Request::Put(_) | Request::Read(_)
                if self.agreed.as_ref().is_none_or(|a| a.attachments.is_none()) =>
            {
                let text = format!("this needs the feature {BYTES}");
                self.answer(id, Err(Rejection::new(ErrorCode::Unsupported, text))).await
            }
            Request::Begin(b) => {
                let generation = self.generation;
                self.began_upload = true;
                self.attachment(id, move |store, module, _| {
                    let handle = store.begin_attachment(module, generation, b.size)?;
                    Ok(json!({"attachment": handle}))
                });
                Ok(())
            }
            Request::Put(p) => {
                let generation = self.generation;
                self.attachment(id, move |store, module, _| {
                    store.put_chunk(module, generation, &p.attachment, p.offset, &p.data)?;
                    Ok(json!({"stored": p.offset + p.data.len() as u64}))
                });
                Ok(())
            }
            Request::Read(r) => {
                let g = self.generation;
                self.attachment(id, move |store, module, inputs| {
                    let (data, size) = store.read_attachment(
                        module,
                        g,
                        inputs,
                        &r.attachment,
                        r.offset,
                        r.length,
                    )?;
                    Ok(json!({"data": protocol::to_base64(&data), "size": size}))
                });
                Ok(())
            }
            Request::Bye => {
                self.leaving = Some(id);
                let _ = self.hurry.send(true);
                Ok(())
            }
        }
    }

    async fn answer(&self, id: u64, outcome: Outcome) -> Result<(), End> {
        let clock = self.seat.view.borrow().clock;
        self.reply(id, outcome, clock).await
    }

    async fn reply(&self, id: u64, outcome: Outcome, clock: u64) -> Result<(), End> {
        self.send(&response(id, outcome, clock)).await.map_err(|()| End::Closed)
    }

    #[allow(clippy::unnecessary_min_or_max, reason = "stays right when MINOR is no longer 0")]
    fn hello(&mut self, hello: Hello) -> Outcome {
        let bad = |text: &str| Err(Rejection::new(ErrorCode::BadShape, text));
        if self.agreed.is_some() {
            return bad("hello was already answered");
        }
        if hello.major != protocol::MAJOR {
            let text = format!("this host speaks protocol version {}", protocol::MAJOR);
            return Err(Rejection::new(ErrorCode::Unsupported, text));
        }
        let same = |given: &BTreeMap<String, Vec<String>>, declared: &[String]| {
            given.len() == declared.len() && declared.iter().all(|p| given.contains_key(p))
        };
        if !same(&hello.inputs, &self.ports.inputs) || !same(&hello.outputs, &self.ports.outputs) {
            return bad("the ports differ from those in the package manifest");
        }
        let (Some(inputs), Some(outputs)) =
            (Hello::formats(&hello.inputs), Hello::formats(&hello.outputs))
        else {
            return bad("every port needs a list of distinct, non-empty format names");
        };
        let features: BTreeSet<&str> = hello.features.iter().map(String::as_str).collect();
        if features.len() != hello.features.len() {
            return bad("a feature is listed twice");
        }
        let common: Vec<&str> = FEATURES.iter().copied().filter(|f| features.contains(f)).collect();
        let has = |feature: &str| common.contains(&feature);
        let uses = |list: &BTreeMap<String, BTreeSet<String>>| -> Vec<String> {
            let ports = list.iter().filter(|(_, formats)| formats.contains(BYTES));
            ports.map(|(port, _)| port.clone()).collect()
        };
        if !has(BYTES) && !(uses(&inputs).is_empty() && uses(&outputs).is_empty()) {
            return bad("the format bytes/1 needs the feature of the same name");
        }
        if self.has_actions && !has(ACTIONS) {
            return bad("the package declares actions, but the program does not accept actions/1");
        }
        let formats = Formats { inputs: inputs.clone(), outputs: outputs.clone() };
        *self.seat.formats.lock().expect("no panic while held") = Some(Arc::new(formats));
        self.agreed = Some(Agreement {
            events: has(EVENTS),
            current: has(CURRENT),
            actions: has(ACTIONS),
            attachments: has(BYTES).then(|| uses(&inputs)),
            inputs,
            outputs,
        });
        Ok(fields(json!({
            "major": protocol::MAJOR, "minor": hello.minor.min(protocol::MINOR), "features": common,
            "gen": self.generation, "rev": self.rev,
            "maxFrame": frame::MAX_FRAME, "maxValue": MAX_VALUE, "maxState": MAX_STATE,
        })))
    }

    fn get(&self, view: &View) -> Map<String, Value> {
        let state: Value = serde_json::from_str(&view.state).expect("stored by the host");
        let mut fields = fields(json!({
            "v": view.version, "state": state, "gen": view.generation, "rev": self.rev,
            "due": view.due.map(|(_, ms)| ms), "alarm": view.alarm,
            "ready": view.ready, "writable": view.writable,
        }));
        if !view.reply.outputs.is_empty() {
            fields.insert("reply".into(), json!(view.reply));
        }
        let agreed = self.agreed.as_ref().expect("checked by the caller");
        if agreed.current {
            let versions: BTreeMap<_, _> =
                view.current.iter().map(|(k, (version, _))| (k, version)).collect();
            fields.insert("current".into(), json!(versions));
        }
        if agreed.actions {
            let action = view.action.as_ref().map(|a| {
                json!({"token": a.token, "name": a.requested.name, "values": a.requested.values})
            });
            fields.insert("action".into(), action.unwrap_or_default());
        }
        if agreed.attachments.is_some() {
            fields.insert("held".into(), view.held.clone().into());
        }
        fields
    }

    fn values(&self, view: &View, input: &str) -> Outcome {
        let agreed = self.agreed.as_ref().expect("checked by the caller");
        if !agreed.current {
            return Err(Rejection::new(ErrorCode::Unsupported, "current requires current/1"));
        }
        if !agreed.inputs.contains_key(input) {
            return Err(Rejection::new(ErrorCode::Denied, "not an input"));
        }
        let Some((version, entries)) = view.current.get(input) else {
            return Ok(fields(json!({"version":0,"values":[]})));
        };
        // The envelope and each entry have fixed-size overhead. Reject the
        // complete read rather than returning a misleading partial snapshot.
        let mut room = frame::MAX_FRAME - 256;
        let mut values = Vec::new();
        for entry in entries.iter() {
            room = room.checked_sub(entry.body.len() + 192).ok_or_else(|| {
                Rejection::new(ErrorCode::TooLarge, "the values on this input do not fit one frame")
            })?;
            let value: Value =
                dolly_json::parse(entry.body.as_bytes()).expect("validated by the store");
            values.push(json!({"source":entry.source,"version":entry.version,"value":value}));
        }
        Ok(fields(json!({"version":version,"values":values})))
    }

    fn peek(&self, head: Option<&Arrival>, input: &str) -> Outcome {
        let agreed = self.agreed.as_ref().expect("checked by the caller");
        let Some(formats) = agreed.inputs.get(input) else {
            let text = format!("{input:?} is not an input of this module");
            return Err(Rejection::new(ErrorCode::Denied, text));
        };
        let Some(head) = head else {
            return Ok(fields(json!({"empty": true})));
        };
        let mut fields = head.message.view(formats).to_fields();
        fields.insert("token".into(), head.token.clone().into());
        fields.insert("ref".into(), head.reference.clone().into());
        if agreed.current {
            fields.insert("source".into(), json!(head.source));
        }
        Ok(fields)
    }

    fn check_apply(&self, a: Apply) -> Result<Commit, Rejection> {
        if self.applying {
            return Err(Rejection::new(ErrorCode::Busy, "another apply is unanswered"));
        }
        if a.rev != self.rev {
            let text = format!("this process has connections of version {}", self.rev);
            return Err(Rejection::new(ErrorCode::WrongRev, text));
        }
        if a.generation != self.generation {
            let text = format!("this process has generation {}", self.generation);
            return Err(Rejection::new(ErrorCode::Fenced, text));
        }
        let agreed = self.agreed.as_ref().expect("checked by the caller");
        let send = match a.send {
            None => None,
            Some(send) => {
                let message = Message::from_value(send.value)
                    .map_err(|e| Rejection::new(ErrorCode::BadShape, e.to_string()))?;
                let Some(allowed) = agreed.outputs.get(&send.out) else {
                    let text = format!("{:?} is not an output of this module", send.out);
                    return Err(Rejection::new(ErrorCode::Denied, text));
                };
                if let Some(f) = message.formats().into_iter().find(|f| !allowed.contains(*f)) {
                    let text = format!("format {f:?} was not announced for {:?}", send.out);
                    return Err(Rejection::new(ErrorCode::BadShape, text));
                }
                Some((send.out, message))
            }
        };
        if a.hold.is_some() && agreed.attachments.is_none() {
            let text = format!("\"hold\" needs the feature {BYTES}");
            return Err(Rejection::new(ErrorCode::BadShape, text));
        }
        if a.current.is_some() && !agreed.current {
            return Err(Rejection::new(ErrorCode::BadShape, "current requires current/1"));
        }
        Ok(Commit {
            generation: a.generation,
            version: a.n,
            state: a.state,
            current: a.current.unwrap_or_default(),
            take: a.take,
            send,
            hold: a.hold,
            accepts: agreed.attachments.clone().unwrap_or_default(),
        })
    }

    fn begin(&mut self, id: u64, waiting_since: Option<u64>) {
        self.open.insert(id, waiting_since);
        let has_to_wait = waiting_since == Some(self.seat.view.borrow().clock);
        self.note_activity(|a| {
            a.fruitless = if has_to_wait { 0 } else { a.fruitless.saturating_add(1) };
        });
    }

    fn apply(&mut self, id: u64, commit: Commit) {
        self.begin(id, None);
        self.applying = true;
        let seat = self.seat.clone();
        let version = commit.version;
        let answer = self.engine.commit(&seat.name, commit);
        self.answers.spawn(async move {
            let outcome = answer.await;
            let outcome = outcome.map(|c| fields(json!({"v": version, "staged": c.staged})));
            let clock = seat.view.borrow().clock;
            Answer { id, outcome, clock, was_apply: true }
        });
    }

    fn attachment(
        &mut self,
        id: u64,
        f: impl FnOnce(&mut Store, &str, &[String]) -> Result<Value, StoreError> + Send + 'static,
    ) {
        self.begin(id, None);
        let seat = self.seat.clone();
        let agreed = self.agreed.as_ref().expect("checked by the caller");
        let inputs = agreed.attachments.clone().expect("checked by the caller");
        let name = seat.name.clone();
        // Submitted here and not in the task, to keep the order of requests.
        let answer = self.engine.attachment(&seat.name, move |store| f(store, &name, &inputs));
        self.answers.spawn(async move {
            let outcome = answer.await.map(fields);
            let clock = seat.view.borrow().clock;
            Answer { id, outcome, clock, was_apply: false }
        });
    }

    fn status(&mut self, id: u64, reference: String) {
        self.begin(id, None);
        let (engine, seat) = (self.engine.clone(), self.seat.clone());
        self.answers.spawn(async move {
            let name = seat.name.clone();
            let outcome = match engine.call(move |e| e.status(&name, &reference)).await {
                Ok(Ok(status)) => Ok(fields(json!({"status": status}))),
                _ => Err(Rejection::new(ErrorCode::Busy, "the host is stopping")),
            };
            let clock = seat.view.borrow().clock;
            Answer { id, outcome, clock, was_apply: false }
        });
    }

    fn wait(&mut self, id: u64, w: Wait) {
        self.begin(id, Some(w.seen));
        let mut view = self.seat.view.subscribe();
        let mut hurry = self.hurry.subscribe();
        self.answers.spawn(async move {
            // `wait_for` looks at the current value before it sleeps, so a
            // change between the module's read and this point is not missed.
            tokio::select! {
                _ = view.wait_for(|v| v.clock != w.seen) => {}
                _ = hurry.wait_for(|h| *h) => {}
                _ = tokio::time::sleep(Duration::from_millis(w.timeout_ms)) => {}
            }
            let clock = view.borrow().clock;
            let outcome = Ok(fields(json!({"changed": clock != w.seen})));
            Answer { id, outcome, clock, was_apply: false }
        });
    }
}

fn stalled() -> End {
    End::Failed("the module does not read its answers".into())
}

fn fields(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(fields) => fields,
        _ => unreachable!("built from an object literal"),
    }
}
