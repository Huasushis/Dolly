//! The control socket of a worker.
//!
//! Requests have the shape modules use: `{"id":1,"op":"pause","p":{...}}`.
//! Every changing request carries `epoch`, which must name this very run of
//! the worker, and `op`, an identifier under which the result is stored. A
//! request that arrives late, for an earlier run, is refused; one that is
//! repeated gets the stored result.

use crate::client::{read_frame, same_user, write_frame};
use dolly_config::Deployment;
use dolly_wire::frame::Decoder;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixListener;
use tokio::sync::Semaphore;

/// A refused control request.
#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    pub code: &'static str,
    pub message: String,
}

/// Every reason for a refusal by a worker or the manager.
pub const CODES: &[(&str, &str)] = &[
    ("BAD_FIELDS", "A field is absent, unknown or has a wrong value"),
    ("FORBIDDEN", "This session or connection may not do that"),
    ("UNSUPPORTED", "There is no such operation"),
    ("NOT_FOUND", "There is no such instance, module, plan, version or operation"),
    (
        "REFUSED",
        "The request makes sense, but something about it is not permitted; see the message",
    ),
    ("STALE", "Something has changed since the state that the request is based on"),
    ("OP_CONFLICT", "The identifier was used for a different request before"),
    ("OLD_RUN", "The request is about a process that has been replaced"),
    ("NOT_RUNNING", "The instance is not running"),
    ("NEEDS_STOP", "The instance has to be stopped first"),
    ("NEEDS_CONFIRMATION", "The change adds or removes connections, and nobody has confirmed that"),
    ("NOT_DRAINED", "Messages on connections that go away were not consumed in time"),
    ("NOT_NOW", "Something else is going on; try again a little later"),
    ("STOPPING", "The instance is stopping"),
    ("STALE_CURSOR", "The changes since then are not known any more; read everything again"),
    ("FAILED", "Something went wrong, for example with the storage"),
    ("UNKNOWN", "The instance did not answer in time; look up the operation before repeating it"),
];

pub fn refuse<T>(code: &'static str, message: impl Into<String>) -> Result<T, Refusal> {
    debug_assert!(CODES.iter().any(|(known, _)| *known == code), "{code} is not in the table");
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
pub struct Plan {
    pub base: u64,
    pub template: Value,
    /// Contents of a deployment file. The one in use if absent.
    #[serde(default)]
    pub deployment: Option<Deployment>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Configure {
    /// Exact package versions reviewed by the manager, when a plan was used.
    #[serde(default)]
    pub packages: Option<BTreeMap<String, crate::instance::PackageVersion>>,
    pub base: u64,
    pub template: Value,
    /// Contents of a deployment file. The one in use if absent.
    #[serde(default)]
    pub deployment: Option<Deployment>,
    /// The caller has seen that the connections change.
    #[serde(default)]
    pub connections: bool,
    /// Seconds in which messages on connections that go away have to be
    /// consumed.
    #[serde(default)]
    pub within: Option<u64>,
    /// Lose such messages instead of waiting.
    #[serde(default)]
    pub discard: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    pub module: String,
    pub action: String,
    #[serde(default)]
    pub values: BTreeMap<String, Value>,
    /// Give up if the module did not get the request in this many seconds.
    #[serde(default)]
    pub within: Option<u64>,
}

/// Selects one entry by its number, or the latest ones.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Numbered {
    #[serde(default)]
    pub number: Option<u64>,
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

/// Accepts connections until the task is dropped. `handle` gets the operation
/// and its parameters; requests of different connections run at the same time.
pub async fn listen<F, A>(listener: UnixListener, handle: F)
where
    F: Fn(String, Value) -> A + Clone + Send + 'static,
    A: Future<Output = Result<Value, Refusal>> + Send + 'static,
{
    let slots = Arc::new(Semaphore::new(32));
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
        if !same_user(&stream) {
            continue;
        }
        let handle = handle.clone();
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
                        handle(op.clone(), p.clone()).await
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
