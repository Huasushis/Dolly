//! The control socket of a worker.
//!
//! Requests have the shape modules use: `{"id":1,"op":"pause","p":{...}}`.
//! Every changing request carries `epoch`, which must name this very run of
//! the worker, and `op`, an identifier under which the result is stored. A
//! request that arrives late, for an earlier run, is refused; one that is
//! repeated gets the stored result.

use crate::client::{read_frame, same_user, write_frame};
use dolly_wire::frame::Decoder;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixListener;
use tokio::sync::{Semaphore, mpsc, oneshot};

/// A refused control request.
#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    pub code: &'static str,
    pub message: String,
}

pub fn refuse<T>(code: &'static str, message: impl Into<String>) -> Result<T, Refusal> {
    Err(Refusal { code, message: message.into() })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Changing<T> {
    pub op: String,
    pub epoch: String,
    pub args: T,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Modules {
    /// All modules if absent.
    #[serde(default)]
    pub modules: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OneModule {
    pub module: String,
    /// The process the caller means. Prevents ending its successor.
    #[serde(rename = "gen")]
    pub generation: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refill {
    pub members: Vec<String>,
    pub budget: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Configure {
    pub base: u64,
    pub template: Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Log {
    pub module: String,
    pub lines: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct None {}

/// One request on its way to the worker's main loop.
pub struct Request {
    pub op: String,
    pub parameters: Value,
    pub reply: oneshot::Sender<Result<Value, Refusal>>,
}

/// Accepts connections until the listener is dropped with the task.
pub async fn listen(listener: UnixListener, requests: mpsc::Sender<Request>) {
    let slots = Arc::new(Semaphore::new(16));
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
        if !same_user(&stream) {
            continue;
        }
        let requests = requests.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let mut decoder = Decoder::new();
            let idle = Duration::from_secs(30);
            while let Ok(Ok(Some(frame))) =
                tokio::time::timeout(idle, read_frame(&mut stream, &mut decoder)).await
            {
                let id = frame["id"].clone();
                let result = match (&frame["op"], &frame["p"]) {
                    (Value::String(op), p @ Value::Object(_)) => {
                        let (reply, answer) = oneshot::channel();
                        let request = Request { op: op.clone(), parameters: p.clone(), reply };
                        match requests.send(request).await {
                            Ok(()) => answer
                                .await
                                .unwrap_or_else(|_| refuse("STOPPING", "the worker is stopping")),
                            Err(_) => refuse("STOPPING", "the worker is stopping"),
                        }
                    }
                    _ => refuse("BAD_FIELDS", "a request has \"id\", \"op\" and \"p\""),
                };
                let answer = match result {
                    Ok(value) => json!({"id": id, "ok": value}),
                    Err(r) => json!({"id": id, "error": {"code": r.code, "message": r.message}}),
                };
                let write = write_frame(&mut stream, &answer);
                if !matches!(tokio::time::timeout(Duration::from_secs(5), write).await, Ok(Ok(())))
                {
                    return;
                }
            }
        });
    }
}

pub fn parse<T: for<'de> Deserialize<'de>>(parameters: Value) -> Result<T, Refusal> {
    serde_json::from_value(parameters).or_else(|e| refuse("BAD_FIELDS", e.to_string()))
}
