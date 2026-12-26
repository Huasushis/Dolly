//! Framed requests to the host.

use crate::{Error, Result};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const MAX_FRAME: usize = 1 << 20;
const MAX_IN_FLIGHT: usize = 8;

struct State {
    last_id: u64,
    open: BTreeMap<u64, (String, Sender<Result<Value>>)>,
    closed: Option<String>,
    stopping: bool,
    /// Moves when an answer or notice arrives or `Connection::wake` is called.
    changes: u64,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    writer: Mutex<Box<dyn Write + Send>>,
}

/// Requests to the host, usable from several threads. Most modules only need
/// [`Module`](crate::Module). The operations are described in
/// `docs/protocol.md` of the Dolly repository.
#[derive(Clone)]
pub struct Connection {
    shared: Arc<Shared>,
}

/// An unanswered request.
pub struct Pending(Receiver<Result<Value>>);

impl Pending {
    /// The answer, if it has arrived.
    pub fn poll(&self) -> Option<Result<Value>> {
        self.0.try_recv().ok()
    }

    pub fn wait(self) -> Result<Value> {
        self.0.recv().unwrap_or_else(|_| Err(Error::Disconnected("the reader stopped".into())))
    }
}

impl Connection {
    pub fn new(reader: impl Read + Send + 'static, writer: impl Write + Send + 'static) -> Self {
        let state =
            State { last_id: 0, open: BTreeMap::new(), closed: None, stopping: false, changes: 0 };
        let shared = Arc::new(Shared {
            state: Mutex::new(state),
            changed: Condvar::new(),
            writer: Mutex::new(Box::new(writer)),
        });
        let connection = Connection { shared };
        let other = connection.clone();
        std::thread::spawn(move || other.read(reader));
        connection
    }

    /// Sends a request without waiting for the answer.
    pub fn submit(&self, op: &str, parameters: Value) -> Result<Pending> {
        let (sender, receiver) = channel();
        // Held until the frame is written, so that ids appear in order.
        let mut writer = self.shared.writer.lock().expect("no panic while held");
        let mut state = self.shared.state.lock().expect("no panic while held");
        while state.closed.is_none() && state.open.len() >= MAX_IN_FLIGHT {
            state = self.shared.changed.wait(state).expect("no panic while held");
        }
        if let Some(reason) = &state.closed {
            return Err(Error::Disconnected(reason.clone()));
        }
        state.last_id += 1;
        let id = state.last_id;
        let body = json!({"id": id, "op": op, "p": parameters}).to_string();
        if body.len() > MAX_FRAME {
            return Err(Error::Refused {
                op: op.into(),
                code: "TOO_LARGE".into(),
                message: format!("the request has {} bytes", body.len()),
                retry: false,
            });
        }
        state.open.insert(id, (op.to_string(), sender));
        drop(state);
        let mut frame = (body.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(body.as_bytes());
        // If this fails the reading thread notices the end and reports it.
        let _ = writer.write_all(&frame).and_then(|()| writer.flush());
        Ok(Pending(receiver))
    }

    /// Sends a request and waits for its answer.
    ///
    /// For a message reference from `apply`, the `status` field returned by
    /// `request("status", json!({"ref": reference}))?` is `queued`, `published`,
    /// `expired` or `unknown`. An expired receipt says nothing about delivery.
    pub fn request(&self, op: &str, parameters: Value) -> Result<Value> {
        self.submit(op, parameters)?.wait()
    }

    /// Whether the host asked the module to end, or is gone.
    pub fn is_stopping(&self) -> bool {
        let state = self.shared.state.lock().expect("no panic while held");
        state.stopping || state.closed.is_some()
    }

    pub(crate) fn stop(&self) {
        self.change(|s| s.stopping = true);
    }

    pub(crate) fn wake(&self) {
        self.change(|_| ());
    }

    /// Number of changes so far, for [`wait_for_change`](Self::wait_for_change).
    pub(crate) fn changes(&self) -> u64 {
        self.shared.state.lock().expect("no panic while held").changes
    }

    /// Returns when something changed since `seen`, or at `limit`.
    pub(crate) fn wait_for_change(&self, seen: u64, limit: Option<Instant>) {
        let mut state = self.shared.state.lock().expect("no panic while held");
        while state.changes == seen {
            let left = limit
                .map_or(Duration::from_secs(3600), |l| l.saturating_duration_since(Instant::now()));
            if left.is_zero() {
                return;
            }
            state = self.shared.changed.wait_timeout(state, left).expect("no panic while held").0;
        }
    }

    fn change(&self, f: impl FnOnce(&mut State)) {
        let mut state = self.shared.state.lock().expect("no panic while held");
        f(&mut state);
        state.changes += 1;
        self.shared.changed.notify_all();
    }

    fn read(&self, mut reader: impl Read) {
        let reason = loop {
            match read_frame(&mut reader) {
                Ok(frame) => self.deliver(frame),
                Err(e) => break e.to_string(),
            }
        };
        self.change(|s| {
            s.closed = Some(reason.clone());
            for (_, (_, sender)) in std::mem::take(&mut s.open) {
                let _ = sender.send(Err(Error::Disconnected(reason.clone())));
            }
        });
    }

    fn deliver(&self, frame: Value) {
        self.change(|s| {
            if let Some(event) = frame["event"].as_str() {
                s.stopping |= event == "stopping";
                return;
            }
            let Some((op, sender)) = frame["id"].as_u64().and_then(|id| s.open.remove(&id)) else {
                return;
            };
            let answer = match frame.get("ok") {
                Some(ok) => Ok(ok.clone()),
                None => {
                    let text = |k: &str| frame["error"][k].as_str().unwrap_or_default().to_string();
                    let retry = frame["error"]["retry"] == true;
                    Err(Error::Refused { op, code: text("code"), message: text("message"), retry })
                }
            };
            let _ = sender.send(answer);
        });
    }
}

fn read_frame(reader: &mut impl Read) -> std::io::Result<Value> {
    let mut header = [0; 4];
    reader.read_exact(&mut header)?;
    let size = u32::from_be_bytes(header) as usize;
    if size == 0 || size > MAX_FRAME {
        return Err(std::io::Error::other("the host sent a bad frame"));
    }
    let mut body = vec![0; size];
    reader.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}
