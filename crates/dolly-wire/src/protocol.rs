//! Requests and responses, protocol version 1.
//!
//! A request is `{"id":7,"op":"get","p":{}}`. The answer is either
//! `{"id":7,"ok":{...}}` or `{"id":7,"error":{"code":"VERSION","retry":false}}`.
//! Both carry `clock`, the control counter described under [`Wait`].

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use dolly_json::MAX_INTEGER;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub const MAJOR: u64 = 1;
pub const MINOR: u64 = 0;

/// Optional feature: the host may send `ready` and `stopping` notices without
/// being asked. A module that does not list it never receives one.
pub const EVENTS: &str = "events/1";

/// Optional feature: operators may ask the module for actions that its package
/// declares. `get` then contains `action`.
pub const ACTIONS: &str = "actions/1";

/// Optional feature: attachments, contents that are too large for a message.
/// Also the name of the format in which messages refer to them.
pub const BYTES: &str = "bytes/1";

/// Read the latest value from each connected output, without consuming a message.
pub const CURRENT: &str = "current/1";

/// Opaque identifiers scoped to a single reader, not names in the graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub module: String,
    pub output: String,
}

/// Features this host can negotiate.
pub const FEATURES: &[&str] = &[EVENTS, ACTIONS, BYTES, CURRENT];

/// Bytes in each chunk of an attachment except the last.
pub const CHUNK: u64 = 65_536;
/// Largest attachment, in bytes.
pub const MAX_ATTACHMENT: u64 = 1 << 30;
/// Attachments that one module may hold.
pub const MAX_HELD: usize = 256;

/// Requests one connection may have unanswered. At most one may be `apply`.
pub const MAX_IN_FLIGHT: usize = 8;
/// Longest `timeoutMs` of a `wait`.
pub const MAX_WAIT_MS: u64 = 60_000;
/// Longest `afterMs` of a `wake`: one day.
pub const MAX_WAKE_MS: u64 = 86_400_000;

/// Additional sends permitted by `get` only while consuming a message in
/// the same step. Any listed input can be paired with any listed output.
#[derive(Debug, Clone, Serialize, Default, PartialEq, Eq)]
pub struct ReplyPorts {
    #[serde(rename = "in")]
    pub inputs: Vec<String>,
    #[serde(rename = "out")]
    pub outputs: Vec<String>,
}

macro_rules! error_codes {
    ($($(#[$doc:meta])* $name:ident = $text:literal, retry $retry:literal;)*) => {
        /// Why a request was refused. Nothing was changed in any of these cases.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum ErrorCode { $($(#[$doc])* $name,)* }

        impl ErrorCode {
            pub const ALL: &[ErrorCode] = &[$(ErrorCode::$name,)*];

            /// The code used in a response.
            pub fn as_str(self) -> &'static str {
                match self { $(ErrorCode::$name => $text,)* }
            }

            /// Whether the identical request can succeed later.
            pub fn retry(self) -> bool {
                match self { $(ErrorCode::$name => $retry,)* }
            }
        }
    };
}

error_codes! {
    /// An output or loop has no room for this step, the connections are
    /// changing, or there is no room for more attachments.
    WouldBlock = "WOULD_BLOCK", retry true;
    /// Too many unanswered requests, or the host cannot store data right now.
    Busy = "BUSY", retry true;
    /// `n` is neither the current version nor the next one.
    Version = "VERSION", retry false;
    /// `n` was already used for a different command.
    Conflict = "CONFLICT", retry false;
    /// `take` does not name the first waiting message of a subscription.
    NotHead = "NOT_HEAD", retry false;
    /// This process has been replaced by a newer one.
    Fenced = "FENCED", retry false;
    /// The connections between modules have another version.
    WrongRev = "WRONG_REV", retry false;
    /// The output exists but is not connected to anything.
    NoRoute = "NO_ROUTE", retry false;
    /// The port or attachment is not for this module, or it has stored too many
    /// attachments without using them.
    Denied = "DENIED", retry false;
    /// A field is absent, unknown or has the wrong type or value.
    BadShape = "BAD_SHAPE", retry false;
    /// State or message exceeds its size limit.
    TooLarge = "TOO_LARGE", retry false;
    /// The operation does not exist in the negotiated version.
    Unsupported = "UNSUPPORTED", retry false;
}

/// A refused request. `message` is for people; programs use the code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    pub code: ErrorCode,
    pub message: String,
}

impl Rejection {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Rejection { code, message: message.into() }
    }
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for Rejection {}

/// The outer part of a request, checked before the operation is looked at.
#[derive(Debug, Clone, PartialEq)]
pub struct Envelope {
    pub id: u64,
    pub op: String,
    pub parameters: Value,
}

impl Envelope {
    /// `Err(None)` means there is no usable id to answer to: close the connection.
    pub fn from_value(value: Value) -> Result<Envelope, Option<(u64, Rejection)>> {
        let Value::Object(mut fields) = value else { return Err(None) };
        let id = match fields.remove("id").as_ref().and_then(Value::as_u64) {
            Some(id) if (1..=MAX_INTEGER as u64).contains(&id) => id,
            _ => return Err(None),
        };
        let shape = |m: &str| Some((id, Rejection::new(ErrorCode::BadShape, m)));
        let Some(Value::String(op)) = fields.remove("op") else {
            return Err(shape("\"op\" must be a string"));
        };
        let parameters = match fields.remove("p") {
            Some(p @ Value::Object(_)) => p,
            _ => return Err(shape("\"p\" must be an object")),
        };
        if let Some(extra) = fields.keys().next() {
            return Err(shape(&format!("unknown field {extra:?}")));
        }
        Ok(Envelope { id, op, parameters })
    }
}

/// First request on every connection. `inputs` and `outputs` list, for each
/// declared port, the formats the module reads or may send.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub major: u64,
    pub minor: u64,
    pub features: Vec<String>,
    #[serde(rename = "in")]
    pub inputs: BTreeMap<String, Vec<String>>,
    #[serde(rename = "out")]
    pub outputs: BTreeMap<String, Vec<String>>,
}

impl Hello {
    /// Formats per port, if every list is free of repetitions and empty names.
    pub fn formats(
        list: &BTreeMap<String, Vec<String>>,
    ) -> Option<BTreeMap<String, BTreeSet<String>>> {
        list.iter()
            .map(|(port, formats)| {
                let set: BTreeSet<String> = formats.iter().cloned().collect();
                (set.len() == formats.len() && !set.contains("")).then(|| (port.clone(), set))
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Empty {}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Peek {
    #[serde(rename = "in")]
    pub input: String,
}

/// One atomic change of the module's own data: replace the state, optionally
/// remove one waiting message, optionally queue one message for sending.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Apply {
    #[serde(rename = "gen")]
    pub generation: u64,
    pub rev: u64,
    /// The version this command creates: current version + 1, or the current
    /// version to repeat the last command after a lost answer.
    pub n: u64,
    pub state: Value,
    #[serde(default, deserialize_with = "not_null")]
    pub take: Option<String>,
    #[serde(default, deserialize_with = "not_null")]
    pub send: Option<Send>,
    /// Local outputs to update, with null for withdrawal. Other outputs keep their value.
    #[serde(default, deserialize_with = "not_null")]
    pub current: Option<BTreeMap<String, Value>>,
    /// All attachments the module wants to be able to read after this step.
    /// Unchanged if absent.
    #[serde(default, deserialize_with = "not_null")]
    pub hold: Option<Vec<String>>,
}

/// Announces an attachment of `size` bytes. The answer contains its handle.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Begin {
    pub size: u64,
}

/// Stores the next chunk. The attachment is complete with its last byte.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Put {
    pub attachment: String,
    pub offset: u64,
    /// Base64 with padding.
    #[serde(deserialize_with = "base64")]
    pub data: Vec<u8>,
}

/// Reads up to `length` bytes of an attachment.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Read {
    pub attachment: String,
    pub offset: u64,
    pub length: u64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Send {
    pub out: String,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    #[serde(rename = "ref")]
    pub reference: String,
}

/// What the host can still confirm about a message sent by this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageStatus {
    Queued,
    Published,
    /// The host no longer knows whether the message was published.
    Expired,
    /// Not a message this module sent.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Wake {
    /// `null` cancels. The field itself is required.
    #[serde(deserialize_with = "required_option")]
    pub after_ms: Option<u64>,
}

/// Returns as soon as the control counter differs from `seen`. The counter
/// moves whenever something visible through `get` changes, so read, then wait
/// with the counter you were given, and no change can be missed.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Wait {
    pub seen: u64,
    pub timeout_ms: u64,
}

fn base64<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
    let text = String::deserialize(d)?;
    STANDARD.decode(text).map_err(|e| serde::de::Error::custom(format!("data: {e}")))
}

/// Contents of an attachment, the way a request or an answer carries them.
pub fn to_base64(data: &[u8]) -> String {
    STANDARD.encode(data)
}

fn not_null<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

fn required_option<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    Option::deserialize(d)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Hello(Hello),
    Get,
    Peek(Peek),
    Current(Peek),
    Apply(Apply),
    Status(Status),
    Notify,
    Wake(Wake),
    Wait(Wait),
    Begin(Begin),
    Put(Put),
    Read(Read),
    Bye,
}

impl Request {
    pub fn parse(op: &str, parameters: Value) -> Result<Request, Rejection> {
        fn read<T: for<'de> Deserialize<'de>>(p: Value) -> Result<T, Rejection> {
            serde_json::from_value(p)
                .map_err(|e| Rejection::new(ErrorCode::BadShape, e.to_string()))
        }
        let empty = |p, request| read::<Empty>(p).map(|_| request);
        Ok(match op {
            "hello" => Request::Hello(read(parameters)?),
            "get" => empty(parameters, Request::Get)?,
            "peek" => Request::Peek(read(parameters)?),
            "current" => Request::Current(read(parameters)?),
            "apply" => {
                let a: Apply = read(parameters)?;
                let exact = 1..=MAX_INTEGER as u64;
                if ![a.generation, a.rev, a.n].iter().all(|x| exact.contains(x)) {
                    return Err(Rejection::new(ErrorCode::BadShape, "gen, rev and n start at 1"));
                }
                if a.hold.as_ref().is_some_and(|h| h.len() > MAX_HELD) {
                    let limit = format!("a module can hold {MAX_HELD} attachments");
                    return Err(Rejection::new(ErrorCode::TooLarge, limit));
                }
                Request::Apply(a)
            }
            "status" => Request::Status(read(parameters)?),
            "notify" => empty(parameters, Request::Notify)?,
            "wake" => {
                let w: Wake = read(parameters)?;
                if w.after_ms.is_some_and(|ms| ms > MAX_WAKE_MS) {
                    let limit = format!("afterMs is limited to {MAX_WAKE_MS}");
                    return Err(Rejection::new(ErrorCode::BadShape, limit));
                }
                Request::Wake(w)
            }
            "wait" => {
                let w: Wait = read(parameters)?;
                if w.timeout_ms > MAX_WAIT_MS {
                    let limit = format!("timeoutMs is limited to {MAX_WAIT_MS}");
                    return Err(Rejection::new(ErrorCode::BadShape, limit));
                }
                Request::Wait(w)
            }
            "begin" => Request::Begin(read(parameters)?),
            "put" => Request::Put(read(parameters)?),
            "read" => {
                let r: Read = read(parameters)?;
                if !(1..=CHUNK).contains(&r.length) {
                    let limit = format!("length must be in 1..={CHUNK}");
                    return Err(Rejection::new(ErrorCode::BadShape, limit));
                }
                Request::Read(r)
            }
            "bye" => empty(parameters, Request::Bye)?,
            other => {
                let message = format!("unknown operation {other:?}");
                return Err(Rejection::new(ErrorCode::Unsupported, message));
            }
        })
    }
}

/// Builds the answer to request `id`. `clock` is added to either outcome.
pub fn response(id: u64, outcome: Result<Map<String, Value>, Rejection>, clock: u64) -> Value {
    match outcome {
        Ok(mut fields) => {
            fields.insert("clock".into(), clock.into());
            json!({"id": id, "ok": fields})
        }
        Err(r) => json!({"id": id, "error": {
            "code": r.code.as_str(), "retry": r.code.retry(), "message": r.message, "clock": clock,
        }}),
    }
}
