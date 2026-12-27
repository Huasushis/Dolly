//! Write a Dolly module in Rust.
//!
//! ```no_run
//! use dolly_module::{Module, Result, json};
//!
//! fn main() -> Result<()> {
//!     let mut module = Module::new(&[("x", &["json"])], &[("y", &["json"])])?;
//!     let factor = module.config().values["factor"].as_i64().unwrap_or(1);
//!
//!     module.on_message("x", Some("y"), move |step| {
//!         let count = step.state.as_u64().unwrap_or(0) + 1; // how many so far
//!         step.state = count.into();
//!         let value = step.message().data["value"].as_i64().ok_or("no value")?;
//!         step.send("y", json!({"value": value * factor}))
//!     });
//!
//!     module.run()
//! }
//! ```
//!
//! A handler works on one *step*. When it returns `Ok`, three things are saved
//! together or not at all: the new state, the removal of the message it was
//! called for, and the message it sent. If it returns an error the process
//! ends, nothing was saved, and the handler is called again after the restart.
//! Handlers never overlap.
//!
//! Do not write to standard output: it carries the protocol. Use `eprintln!`,
//! which goes to the module's log.
//!
//! The full guide is `docs/module-guide.md` in the Dolly repository.

mod connection;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
pub use connection::{Connection, Pending};
pub use serde_json::{Value, json};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    /// The host refused a request. Nothing was changed.
    Refused { op: String, code: String, message: String, retry: bool },
    /// The connection to the host ended.
    Disconnected(String),
    /// Anything else, such as an error from a handler.
    Other(Box<dyn std::error::Error + Send + Sync>),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Refused { op, code, message, .. } => write!(f, "{op}: {code}: {message}"),
            Error::Disconnected(reason) => write!(f, "disconnected: {reason}"),
            Error::Other(e) => e.fmt(f),
        }
    }
}

// `Error` does not implement `std::error::Error` itself. That makes `?` work
// on any other error inside a handler.
impl<E: Into<Box<dyn std::error::Error + Send + Sync>>> From<E> for Error {
    fn from(e: E) -> Self {
        Error::Other(e.into())
    }
}

/// What the host tells the module at the start.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    /// Name of this module in its instance.
    pub module: String,
    /// Identity of this installed copy. A cloned instance gets another one.
    pub mid: String,
    pub package: String,
    pub release: String,
    /// `resident` or `on-demand`.
    pub start: String,
    /// Which of the module's ports are connected to anything.
    pub connected: Connected,
    /// Identity of this run of the host.
    pub run: String,
    /// Parameters, by field name.
    pub values: BTreeMap<String, Value>,
    /// Addresses of bound services, by role.
    pub services: BTreeMap<String, Service>,
    /// Paths of the folders this module was given, by role.
    #[serde(default)]
    pub folders: BTreeMap<String, std::path::PathBuf>,
    #[serde(default)]
    actions: Vec<String>,
    /// Descriptors, taken by `Module::new`.
    #[serde(default)]
    secrets: BTreeMap<String, i32>,
    #[serde(default)]
    listeners: BTreeMap<String, Listening>,
}

#[derive(Debug, Clone, Deserialize)]
struct Listening {
    fd: i32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Connected {
    #[serde(rename = "in")]
    pub inputs: Vec<String>,
    #[serde(rename = "out")]
    pub outputs: Vec<String>,
}

/// Where to reach a service: either `host` and `port`, or `path` of a Unix
/// domain socket.
#[derive(Debug, Clone, Deserialize)]
pub struct Service {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub path: Option<String>,
    pub protocol: String,
    pub timeout_ms: u64,
}

/// Names chosen by the host for one reader only. Not graph names.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct MessageSource {
    pub module: String,
    pub output: String,
}

/// A value read from one output, unchanged by reading it.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Current {
    pub source: MessageSource,
    pub version: String,
    pub value: Value,
}

#[derive(Deserialize)]
struct Values {
    version: u64,
    values: Vec<Current>,
}

/// The first waiting message of an input.
#[derive(Debug, Clone, Deserialize)]
pub struct Message {
    #[serde(default)]
    pub source: Option<MessageSource>,
    #[serde(skip)]
    pub port: String,
    /// Identifies the message. The same after a restart, so it can serve as a
    /// key that keeps an external effect from happening twice.
    #[serde(rename = "ref")]
    pub reference: String,
    /// Entries in a format this input accepts.
    pub data: BTreeMap<String, Value>,
    /// Format of every entry in `data`.
    #[serde(rename = "type")]
    pub formats: BTreeMap<String, String>,
    /// Plain-text descriptions the sender added.
    pub alt: BTreeMap<String, String>,
    /// Entries that exist but have a format this input does not accept.
    pub missing: Vec<String>,
}

/// Format of the entries of a message that are attachments.
pub const BYTES: &str = "bytes/1";
const CHUNK: usize = 65_536;

/// Contents that are too large for a message, such as an image.
///
/// The value itself is only the *handle*, a name for the contents, and turns
/// into it in `json!`. It can be sent in a message or kept in the state. The
/// contents can be read while the message that brought the attachment is
/// waiting, and as long as the module holds it, see [`Step::hold`].
#[derive(Clone)]
pub struct Attachment {
    handle: String,
    connection: Connection,
}

impl Attachment {
    pub fn handle(&self) -> &str {
        &self.handle
    }

    /// All contents.
    pub fn read(&self) -> Result<Vec<u8>> {
        let mut all = Vec::new();
        loop {
            let (part, size) = self.read_part(all.len() as u64, CHUNK)?;
            let done = part.is_empty() || (all.len() + part.len()) as u64 >= size;
            all.extend(part);
            if done {
                return Ok(all);
            }
        }
    }

    /// Up to `length` bytes, at most 64 KiB, and the size of the whole.
    pub fn read_part(&self, offset: u64, length: usize) -> Result<(Vec<u8>, u64)> {
        let length = length.clamp(1, CHUNK);
        let part = json!({"attachment": self.handle, "offset": offset, "length": length});
        let answer = self.connection.request("read", part)?;
        let data = STANDARD.decode(answer["data"].as_str().ok_or("the host sent no data")?)?;
        Ok((data, answer["size"].as_u64().ok_or("the host sent no size")?))
    }
}

impl serde::Serialize for Attachment {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.handle)
    }
}

/// What an operator asked the module to do.
#[derive(Debug, Clone, Deserialize)]
pub struct Action {
    pub name: String,
    pub values: BTreeMap<String, Value>,
    token: Value,
}

type Handler = Box<dyn FnMut(&mut Step) -> Result<()>>;
type OneTime = Box<dyn FnOnce(&mut Step) -> Result<()> + Send>;

struct Timer {
    at: Instant,
    what: Timed,
}

enum Timed {
    /// Index of a handler registered with `every`, and its period.
    Repeated(usize, Duration),
    Once(OneTime),
}

/// Work that arrives from outside the message loop. Can be sent to threads.
#[derive(Clone)]
pub struct Remote {
    connection: Connection,
    soon: Arc<Mutex<VecDeque<OneTime>>>,
    later: Arc<Mutex<Vec<Timer>>>,
    background: Arc<AtomicUsize>,
}

impl Remote {
    /// Calls the handler as one of the next steps.
    pub fn call_soon(&self, handler: impl FnOnce(&mut Step) -> Result<()> + Send + 'static) {
        self.soon.lock().expect("no panic while held").push_back(Box::new(handler));
        self.connection.wake();
    }

    /// Calls the handler once, later. Forgotten when the process ends: to
    /// survive a restart, keep the time in the state and use `on_start`.
    pub fn call_later(
        &self,
        delay: Duration,
        handler: impl FnOnce(&mut Step) -> Result<()> + Send + 'static,
    ) {
        let timer = Timer { at: Instant::now() + delay, what: Timed::Once(Box::new(handler)) };
        self.later.lock().expect("no panic while held").push(timer);
        self.connection.wake();
    }

    /// Runs `work` on a new thread while the module continues, then calls
    /// `then` with its result. Unfinished work is lost when the process ends:
    /// record what has to be repeated in the state before, and start it again
    /// in `on_start`. If `work` panics the process ends.
    pub fn in_background<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
        then: impl FnOnce(&mut Step, T) -> Result<()> + Send + 'static,
    ) {
        self.background.fetch_add(1, Ordering::SeqCst);
        let remote = self.clone();
        std::thread::spawn(move || {
            let work = std::panic::AssertUnwindSafe(work);
            let result = std::panic::catch_unwind(work);
            let handler = |step: &mut Step| match result {
                Ok(value) => then(step, value),
                Err(_) => Err("work in the background panicked".into()),
            };
            remote.soon.lock().expect("no panic while held").push_back(Box::new(handler));
            remote.background.fetch_sub(1, Ordering::SeqCst);
            remote.connection.wake();
        });
    }

    /// Stores contents that are too large for a message, up to 1 GiB. Send the
    /// result or [`Step::hold`] it: otherwise it is deleted when this process
    /// ends.
    pub fn store_attachment(&self, contents: &[u8]) -> Result<Attachment> {
        let begun = self.patiently("begin", &json!({"size": contents.len()}))?;
        let handle = begun["attachment"].as_str().ok_or("the host sent no handle")?;
        for (i, chunk) in contents.chunks(CHUNK).enumerate() {
            let data = STANDARD.encode(chunk);
            let put = json!({"attachment": handle, "offset": i * CHUNK, "data": data});
            self.patiently("put", &put)?;
        }
        Ok(self.attachment(handle))
    }

    /// Waits while there is no room, unless the module is told to stop.
    fn patiently(&self, op: &str, parameters: &Value) -> Result<Value> {
        let mut pause = Duration::from_millis(10);
        loop {
            match self.connection.request(op, parameters.clone()) {
                Err(Error::Refused { retry: true, .. }) if !self.connection.is_stopping() => {
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_secs(1));
                }
                other => return other,
            }
        }
    }

    /// The attachment with this handle, for example from the state.
    pub fn attachment(&self, handle: &str) -> Attachment {
        Attachment { handle: handle.to_string(), connection: self.connection.clone() }
    }

    /// Ends `Module::run` after the current step.
    pub fn stop(&self) {
        self.connection.stop();
    }
}

/// What a handler sees and decides. Saved as a whole when it returns `Ok`.
pub struct Step {
    /// The saved state of this module: any JSON value, `null` at first.
    pub state: Value,
    message: Option<Message>,
    action: Option<Action>,
    held: BTreeSet<String>,
    outputs: Arc<Vec<String>>,
    remote: Remote,
    kept: bool,
    sent: Option<(String, Value)>,
    changes: BTreeMap<String, Value>,
    snapshots: BTreeMap<String, Vec<Current>>,
}

impl Step {
    /// Read the current values at an input, once per input per step.
    pub fn current(&mut self, port: &str) -> Result<&[Current]> {
        if !self.snapshots.contains_key(port) {
            let reply = self.remote.connection.request("current", json!({"in":port}))?;
            let result: Values = serde_json::from_value(reply)?;
            self.snapshots.insert(port.to_owned(), result.values);
        }
        Ok(&self.snapshots[port])
    }

    /// Commit the output's new value with the step. Null withdraws it.
    pub fn set_current(&mut self, port: &str, value: Value) -> Result<()> {
        if !self.outputs.iter().any(|p| p == port) {
            return Err(format!("{port:?} is not an output of this module").into());
        }
        self.changes.insert(port.to_owned(), value);
        Ok(())
    }

    pub fn source(&self) -> Option<&MessageSource> {
        self.message.as_ref().and_then(|m| m.source.as_ref())
    }

    /// The message this step is about.
    ///
    /// # Panics
    /// In handlers that are not called for a message.
    pub fn message(&self) -> &Message {
        self.message.as_ref().expect("this step has no message")
    }

    /// An entry of the message that is an attachment.
    pub fn attachment(&self, key: &str) -> Result<Attachment> {
        let message = self.message();
        match message.data.get(key).and_then(Value::as_str) {
            Some(handle) if message.formats[key] == BYTES => Ok(self.remote.attachment(handle)),
            _ => Err(format!("the message has no attachment {key:?}").into()),
        }
    }

    /// What an operator asked for.
    ///
    /// # Panics
    /// In handlers that are not called for an action.
    pub fn action(&self) -> &Action {
        self.action.as_ref().expect("this step has no action")
    }

    /// The handles of the attachments this module holds.
    pub fn held(&self) -> impl Iterator<Item = &str> {
        self.held.iter().map(String::as_str)
    }

    /// Keeps an attachment readable for this module from this step on, also
    /// after a restart, until [`release`](Self::release).
    pub fn hold(&mut self, attachment: &Attachment) {
        self.held.insert(attachment.handle.clone());
    }

    /// Ends [`hold`](Self::hold). Contents that nobody needs any more are
    /// deleted.
    pub fn release(&mut self, handle: &str) {
        self.held.remove(handle);
    }

    /// Reads the state as a type of your own. `null` becomes its default.
    pub fn read_state<T: DeserializeOwned + Default>(&self) -> Result<T> {
        if self.state.is_null() {
            return Ok(T::default());
        }
        Ok(T::deserialize(&self.state)?)
    }

    pub fn write_state(&mut self, state: &impl serde::Serialize) -> Result<()> {
        self.state = serde_json::to_value(state)?;
        Ok(())
    }

    /// Sends a message when the step is saved. At most one per step. Nothing
    /// is sent if the output is not connected.
    pub fn send(&mut self, port: &str, data: Value) -> Result<()> {
        self.send_message(port, json!({"data": data}))
    }

    /// Like [`send`](Self::send), with the optional parts of a message:
    /// `type` names the format of entries that are neither plain text nor
    /// plain JSON, such as [`BYTES`] for an [`Attachment`]. `alt` describes entries for readers that do not know their
    /// format.
    pub fn send_message(&mut self, port: &str, message: Value) -> Result<()> {
        if self.sent.is_some() {
            return Err("a step can send one message; keep the rest in the state".into());
        }
        if !self.outputs.iter().any(|p| p == port) {
            return Err(format!("{port:?} is not an output of this module").into());
        }
        self.sent = Some((port.to_string(), message));
        Ok(())
    }

    /// Leaves the message waiting. The handler is called for it again after
    /// something else changed.
    pub fn keep(&mut self) {
        self.kept = true;
    }

    /// For starting background work and timers from a handler.
    pub fn remote(&self) -> &Remote {
        &self.remote
    }
}

/// A handler that is called because of a message or because an output has room.
struct Source {
    watch: Option<(String, u64)>,
    port: Option<String>,
    action: Option<String>,
    sends: Option<String>,
    handler: Handler,
    /// Control counter at which the handler had nothing to do.
    tried: Option<u64>,
}

#[derive(Deserialize)]
struct Now {
    #[serde(default)]
    current: BTreeMap<String, u64>,
    v: u64,
    state: Value,
    clock: u64,
    ready: Vec<String>,
    writable: Vec<String>,
    #[serde(default)]
    reply: Option<Connected>,
    #[serde(default)]
    action: Option<Action>,
    #[serde(default)]
    held: BTreeSet<String>,
}

impl Now {
    fn can_send(&self, output: &str, take_input: Option<&str>) -> bool {
        self.writable.iter().any(|p| p == output)
            || self.reply.as_ref().is_some_and(|ports| {
                take_input.is_some_and(|input| ports.inputs.iter().any(|p| p == input))
                    && ports.outputs.iter().any(|p| p == output)
            })
    }
}

/// Replaces a descriptor the host passed on by one that programs started later
/// do not get, and closes the original.
fn take(number: i32) -> Result<std::os::fd::OwnedFd> {
    use std::os::fd::{FromRawFd, OwnedFd};
    // SAFETY: the host opened it for this use, and it is taken only once.
    let original = unsafe { OwnedFd::from_raw_fd(number) };
    Ok(original.try_clone()?)
}

/// Connects handlers to the host and runs them one at a time.
pub struct Module {
    config: Config,
    secrets: BTreeMap<String, String>,
    listeners: BTreeMap<String, std::net::TcpListener>,
    inputs: BTreeMap<String, Vec<String>>,
    outputs: BTreeMap<String, Vec<String>>,
    output_names: Arc<Vec<String>>,
    remote: Remote,
    sources: Vec<Source>,
    next_source: usize,
    starting: Vec<Handler>,
    ending: Vec<Handler>,
    repeated: Vec<Handler>,
    alarm_at: Option<Instant>,
    waiting: Option<Pending>,
    generation: u64,
    rev: u64,
}

/// Port names with the formats read or sent there. The two built-in formats
/// are `text` for strings and `json` for everything else.
pub type PortFormats<'a> = &'a [(&'a str, &'a [&'a str])];

impl Module {
    /// Reads the startup configuration and uses standard input and output for
    /// the protocol. List the ports from the package manifest.
    pub fn new(inputs: PortFormats, outputs: PortFormats) -> Result<Module> {
        let number: i32 = std::env::var("DOLLY_CONFIG_FD")
            .map_err(|_| "this program is a Dolly module; start it with: dolly module test")?
            .parse()?;
        let config = std::fs::read(format!("/proc/self/fd/{number}"))?;
        let config: Config = serde_json::from_slice(&config)?;
        let mut secrets = BTreeMap::new();
        for (role, number) in &config.secrets {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut std::fs::File::from(take(*number)?), &mut text)?;
            let text = text.strip_suffix('\n').unwrap_or(&text);
            secrets.insert(role.clone(), text.strip_suffix('\r').unwrap_or(text).to_string());
        }
        let mut listeners = BTreeMap::new();
        for (role, given) in &config.listeners {
            listeners.insert(role.clone(), take(given.fd)?.into());
        }
        let connection = Connection::new(std::io::stdin(), std::io::stdout());
        let module = Module::with(config, connection, inputs, outputs)?;
        Ok(Module { secrets, listeners, ..module })
    }

    /// Uses another configuration and connection, for tests.
    pub fn with(
        config: Config,
        connection: Connection,
        inputs: PortFormats,
        outputs: PortFormats,
    ) -> Result<Module> {
        let table = |ports: PortFormats| -> BTreeMap<String, Vec<String>> {
            let formats = |f: &[&str]| f.iter().map(|s| s.to_string()).collect();
            ports.iter().map(|(port, f)| (port.to_string(), formats(f))).collect()
        };
        let outputs = table(outputs);
        Ok(Module {
            config,
            secrets: BTreeMap::new(),
            listeners: BTreeMap::new(),
            inputs: table(inputs),
            output_names: Arc::new(outputs.keys().cloned().collect()),
            outputs,
            remote: Remote {
                connection,
                soon: Arc::default(),
                later: Arc::default(),
                background: Arc::default(),
            },
            sources: Vec::new(),
            next_source: 0,
            starting: Vec::new(),
            ending: Vec::new(),
            repeated: Vec::new(),
            alarm_at: None,
            waiting: None,
            generation: 0,
            rev: 0,
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// A password, key or similar this module was given, without a final line
    /// break. Not part of `config`, so that printing that does not reveal it.
    pub fn secret(&self, role: &str) -> Option<&str> {
        self.secrets.get(role).map(String::as_str)
    }

    /// Takes the socket that already accepts connections for this role.
    pub fn listener(&mut self, role: &str) -> Option<std::net::TcpListener> {
        self.listeners.remove(role)
    }

    /// For starting work from other threads.
    pub fn remote(&self) -> &Remote {
        &self.remote
    }

    /// Whether an input or output is connected to anything in this instance.
    pub fn is_connected(&self, port: &str) -> bool {
        let ends = &self.config.connected;
        ends.inputs.iter().chain(&ends.outputs).any(|p| p == port)
    }

    /// Calls the handler for the first waiting message of an input. If the
    /// handler sends to an output, name it in `sends`. It is then only called
    /// while the output has room, including room available only if this step
    /// consumes the message. Calling [`Step::keep`] gives up that option.
    ///
    /// # Panics
    /// If a port was not listed in [`new`](Self::new).
    pub fn on_message(
        &mut self,
        port: &str,
        sends: Option<&str>,
        handler: impl FnMut(&mut Step) -> Result<()> + 'static,
    ) {
        assert!(self.inputs.contains_key(port), "{port:?} is not an input of this module");
        self.register(Some(port), sends, None, Box::new(handler));
    }

    /// Calls the handler while an output has room. If it does not send
    /// anything it is called again after something changed.
    ///
    /// # Panics
    /// If the port was not listed in [`new`](Self::new).
    pub fn on_writable(
        &mut self,
        port: &str,
        handler: impl FnMut(&mut Step) -> Result<()> + 'static,
    ) {
        self.register(None, Some(port), None, Box::new(handler));
    }

    /// Calls the handler when an operator asks for this action. Every action
    /// in the package manifest needs one. What was asked is in
    /// [`Step::action`], and is done when the step is saved. `sends` as for
    /// [`on_message`](Self::on_message).
    ///
    /// # Panics
    /// If the output was not listed in [`new`](Self::new).
    pub fn on_action(
        &mut self,
        name: &str,
        sends: Option<&str>,
        handler: impl FnMut(&mut Step) -> Result<()> + 'static,
    ) {
        self.register(None, sends, Some(name), Box::new(handler));
    }

    fn register(
        &mut self,
        port: Option<&str>,
        sends: Option<&str>,
        action: Option<&str>,
        handler: Handler,
    ) {
        if let Some(output) = sends {
            assert!(
                self.outputs.contains_key(output),
                "{output:?} is not an output of this module"
            );
        }
        let [port, sends, action] = [port, sends, action].map(|name| name.map(String::from));
        self.sources.push(Source { port, action, sends, handler, tried: None, watch: None });
    }

    /// Read the first non-empty set and subsequent changes, including withdrawals.
    pub fn on_change(
        &mut self,
        port: &str,
        sends: Option<&str>,
        handler: impl FnMut(&mut Step) -> Result<()> + 'static,
    ) {
        assert!(self.inputs.contains_key(port), "{port:?} is not an input of this module");
        self.register(None, sends, None, Box::new(handler));
        self.sources.last_mut().expect("just registered").watch = Some((port.to_string(), 0));
    }

    /// Calls the handler once per process, before any other.
    pub fn on_start(&mut self, handler: impl FnMut(&mut Step) -> Result<()> + 'static) {
        self.starting.push(Box::new(handler));
    }

    /// Calls the handler before an orderly end. Not called after a crash.
    pub fn on_stop(&mut self, handler: impl FnMut(&mut Step) -> Result<()> + 'static) {
        self.ending.push(Box::new(handler));
    }

    /// Calls the handler repeatedly. Calls that are overdue are not made up for.
    pub fn every(
        &mut self,
        period: Duration,
        handler: impl FnMut(&mut Step) -> Result<()> + 'static,
    ) {
        self.repeated.push(Box::new(handler));
        let what = Timed::Repeated(self.repeated.len() - 1, period);
        let timer = Timer { at: Instant::now() + period, what };
        self.remote.later.lock().expect("no panic while held").push(timer);
    }

    fn request(&self, op: &str, parameters: Value) -> Result<Value> {
        self.remote.connection.request(op, parameters)
    }

    fn get(&self) -> Result<Now> {
        Ok(serde_json::from_value(self.request("get", json!({}))?)?)
    }

    /// Runs until the host stops the module.
    pub fn run(mut self) -> Result<()> {
        let able = |name: &String| self.sources.iter().any(|s| s.action.as_ref() == Some(name));
        if let Some(name) = self.config.actions.iter().find(|name| !able(name)) {
            return Err(format!("no handler for the action {name:?}, see Module::on_action").into());
        }
        let features = ["events/1", "actions/1", BYTES, "current/1"];
        let hello = json!({"major": 1, "minor": 0, "features": features,
                           "in": self.inputs, "out": self.outputs});
        let answer = self.request("hello", hello)?;
        if self.sources.iter().any(|s| s.watch.is_some())
            && !answer["features"].as_array().is_some_and(|v| v.iter().any(|f| f == "current/1"))
        {
            return Err("This host does not support current/1".into());
        }
        self.generation = answer["gen"].as_u64().ok_or("the host sent no generation")?;
        self.rev = answer["rev"].as_u64().ok_or("the host sent no rev")?;
        for mut handler in std::mem::take(&mut self.starting) {
            let now = self.get()?;
            self.step(now, &mut handler, None)?;
        }
        // An on-demand module ends after this time without work.
        let linger = (self.config.start == "on-demand").then_some(Duration::from_secs(5));
        let mut idle_since = Instant::now();
        while !self.remote.connection.is_stopping() {
            let changes = self.remote.connection.changes();
            let now = self.get()?;
            let clock = now.clock;
            if self.run_one(now)? {
                idle_since = Instant::now();
                continue;
            }
            let timers = !self.remote.later.lock().expect("no panic while held").is_empty();
            let busy = timers || self.remote.background.load(Ordering::SeqCst) > 0;
            let limit = linger.filter(|_| !busy).map(|l| idle_since + l);
            if limit.is_some_and(|l| Instant::now() >= l) {
                break;
            }
            self.sleep(clock, changes, limit)?;
        }
        for mut handler in std::mem::take(&mut self.ending) {
            let now = self.get()?;
            self.step(now, &mut handler, None)?;
        }
        self.request("bye", json!({}))?;
        Ok(())
    }

    /// Performs at most one step. Every cause gets its turn.
    fn run_one(&mut self, now: Now) -> Result<bool> {
        let causes = self.sources.len() + 2;
        let mut now = Some(now);
        for offset in 0..causes {
            let i = (self.next_source + offset) % causes;
            let done = if i < self.sources.len() {
                self.try_source(i, &mut now)?
            } else if i == self.sources.len() {
                let next = self.remote.soon.lock().expect("no panic while held").pop_front();
                self.once(next, &mut now)?
            } else {
                self.run_timer(&mut now)?
            };
            if done {
                self.next_source = i + 1;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn once(&mut self, next: Option<OneTime>, now: &mut Option<Now>) -> Result<bool> {
        let Some(handler) = next else { return Ok(false) };
        let mut handler = Some(handler);
        let mut call = |step: &mut Step| handler.take().expect("called once")(step);
        self.step(now.take().expect("one step per round"), &mut call, None)?;
        Ok(true)
    }

    fn try_source(&mut self, i: usize, now: &mut Option<Now>) -> Result<bool> {
        let source = &self.sources[i];
        let current = now.as_ref().expect("one step per round");
        if source.tried == Some(current.clock) {
            return Ok(false);
        }
        if let Some(output) = &source.sends
            && !current.can_send(output, source.port.as_deref())
            && ((source.port.is_none() && source.action.is_none() && source.watch.is_none())
                || self.config.connected.outputs.contains(output))
        {
            return Ok(false);
        }
        let head = match &source.port {
            None if source.watch.is_some() => {
                let (port, seen) = source.watch.as_ref().expect("checked above");
                if current.current.get(port).copied().unwrap_or(0) == *seen {
                    return Ok(false);
                }
                let values: Values =
                    serde_json::from_value(self.request("current", json!({"in":port}))?)?;
                if values.version == *seen {
                    return Ok(false);
                }
                let name = port.clone();
                self.sources[i].watch = Some((name.clone(), values.version));
                Some(Cause::Change(name, values.values))
            }
            None => match (&source.action, &current.action) {
                (None, _) => None,
                (Some(name), Some(asked)) if asked.name == *name => Some(Cause::Action),
                (Some(_), _) => return Ok(false),
            },
            Some(port) if !current.ready.contains(port) => return Ok(false),
            Some(port) => {
                let mut head = self.request("peek", json!({"in": port}))?;
                if head["empty"] == true {
                    return Ok(false);
                }
                // The first message or the room available for sending may have changed.
                if head["clock"] != current.clock
                    && let Some(output) = &source.sends
                    && self.config.connected.outputs.contains(output)
                {
                    let latest = self.get()?;
                    if !latest.can_send(output, Some(port)) {
                        // End this round so no other handler runs on the stale view.
                        return Ok(true);
                    }
                    *now = Some(latest);
                }
                let token = head["token"].take();
                let mut message: Message = serde_json::from_value(head)?;
                message.port.clone_from(port);
                Some(Cause::Message(message, token))
            }
        };
        let now = now.take().expect("one step per round");
        let clock = now.clock;
        // Taken out for the call, so that the handler may use the module.
        let unused: Handler = Box::new(|_| Ok(()));
        let mut handler = std::mem::replace(&mut self.sources[i].handler, unused);
        let effect = self.step(now, &mut handler, head)?;
        self.sources[i].handler = handler;
        if !effect.moved && self.sources[i].watch.is_none() {
            // Do not call again until something other than this step changed.
            self.sources[i].tried = Some(clock + u64::from(effect.saved));
        }
        Ok(true)
    }

    fn run_timer(&mut self, now: &mut Option<Now>) -> Result<bool> {
        let mut timers = self.remote.later.lock().expect("no panic while held");
        timers.sort_by_key(|t| std::cmp::Reverse(t.at));
        if timers.last().is_none_or(|t| t.at > Instant::now()) {
            return Ok(false);
        }
        let timer = timers.pop().expect("not empty");
        match timer.what {
            Timed::Once(handler) => {
                drop(timers);
                self.once(Some(handler), now)
            }
            Timed::Repeated(i, period) => {
                timers
                    .push(Timer { at: Instant::now() + period, what: Timed::Repeated(i, period) });
                drop(timers);
                let unused: Handler = Box::new(|_| Ok(()));
                let mut handler = std::mem::replace(&mut self.repeated[i], unused);
                self.step(now.take().expect("one step per round"), &mut handler, None)?;
                self.repeated[i] = handler;
                Ok(true)
            }
        }
    }

    fn step(
        &mut self,
        now: Now,
        handler: &mut dyn FnMut(&mut Step) -> Result<()>,
        cause: Option<Cause>,
    ) -> Result<Effect> {
        let mut snapshots = BTreeMap::new();
        let (message, action, token) = match cause {
            None => (None, None, None),
            Some(Cause::Change(name, values)) => {
                snapshots.insert(name, values);
                (None, None, None)
            }
            Some(Cause::Message(message, token)) => (Some(message), None, Some(token)),
            Some(Cause::Action) => {
                let token = now.action.as_ref().map(|a| a.token.clone());
                (None, now.action, token)
            }
        };
        let mut step = Step {
            snapshots,
            changes: BTreeMap::new(),
            state: now.state.clone(),
            message,
            action,
            held: now.held.clone(),
            outputs: self.output_names.clone(),
            remote: self.remote.clone(),
            kept: false,
            sent: None,
        };
        handler(&mut step)?;
        let changed = step.state != now.state;
        let mut command =
            json!({"gen": self.generation, "rev": self.rev, "n": now.v + 1, "state": step.state});
        let mut moved = false;
        if let Some(token) = token.filter(|_| !step.kept) {
            command["take"] = token;
            moved = true;
        }
        if let Some((out, value)) =
            step.sent.filter(|(out, _)| self.config.connected.outputs.contains(out))
        {
            command["send"] = json!({"out": out, "value": value});
            moved = true;
        }
        let holds = step.held != now.held;
        if holds {
            command["hold"] = json!(step.held);
        }
        if !step.changes.is_empty() {
            command["current"] = json!(step.changes);
        }
        let saved = changed || moved || holds || !step.changes.is_empty();
        if saved {
            let take_input = step.message.as_ref().filter(|_| !step.kept).map(|m| m.port.as_str());
            self.save(&command, take_input)?;
        }
        Ok(Effect { moved, saved })
    }

    /// Repeats the identical command until it is stored. Gives up when the
    /// module is told to stop: the step then never happened.
    fn save(&mut self, command: &Value, take_input: Option<&str>) -> Result<()> {
        let mut last_retry = None;
        let mut pause = Duration::from_millis(10);
        loop {
            let code = match self.request("apply", command.clone()) {
                Ok(_) => return Ok(()),
                Err(Error::Refused { retry: true, code, .. }) => code,
                Err(e) => return Err(e),
            };
            if self.remote.connection.is_stopping() {
                return Ok(());
            }
            if code == "WOULD_BLOCK" {
                let output = command["send"]["out"].as_str().ok_or("blocked step has no send")?;
                // A change elsewhere may wake us while this send still has no room.
                let clock = loop {
                    if self.remote.connection.is_stopping() {
                        return Ok(());
                    }
                    let changes = self.remote.connection.changes();
                    let now = self.get()?;
                    if now.can_send(output, take_input) {
                        break now.clock;
                    }
                    self.wait_for_change(now.clock, changes, None, false)?;
                };
                // Space can return within one batch without a clock change.
                // Retry once immediately, then back off on the same view.
                if last_retry != Some(clock) {
                    last_retry = Some(clock);
                    pause = Duration::from_millis(10);
                    continue;
                }
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_secs(1));
        }
    }

    fn sleep(&mut self, clock: u64, changes: u64, limit: Option<Instant>) -> Result<()> {
        let first = self.remote.later.lock().expect("no panic while held");
        let mut wanted = first.iter().map(|t| t.at).min();
        drop(first);
        if wanted.is_none() && self.remote.background.load(Ordering::SeqCst) > 0 {
            // A pending alarm tells the host that this module is not idle.
            wanted =
                Some(self.alarm_at.unwrap_or_else(|| Instant::now() + Duration::from_secs(3600)));
        }
        if wanted != self.alarm_at {
            let after = wanted.map(|t| {
                let left = t.saturating_duration_since(Instant::now());
                (left.as_millis() as u64 + 1).min(86_400_000)
            });
            self.request("wake", json!({"afterMs": after}))?;
            self.alarm_at = wanted;
        }
        self.wait_for_change(clock, changes, limit, true)?;
        if wanted.is_some_and(|t| Instant::now() >= t) {
            self.alarm_at = None;
        }
        Ok(())
    }

    /// Returns when the host's counter differs from `clock`, when something
    /// happened in this process since `changes`, or at `limit`.
    fn wait_for_change(
        &mut self,
        clock: u64,
        changes: u64,
        limit: Option<Instant>,
        allow_local: bool,
    ) -> Result<()> {
        let mut changes = changes;
        if self.waiting.is_none() {
            let wait = json!({"seen": clock, "timeoutMs": 60_000});
            self.waiting = Some(self.remote.connection.submit("wait", wait)?);
        }
        loop {
            if let Some(answer) = self.waiting.as_ref().expect("set above").poll() {
                self.waiting = None;
                return answer.map(|_| ());
            }
            let mut soon = !self.remote.soon.lock().expect("no panic while held").is_empty();
            // Another thread may have added a timer that is due earlier.
            let timers = self.remote.later.lock().expect("no panic while held");
            soon |= timers.iter().map(|t| t.at).min().is_some_and(|t| Some(t) != self.alarm_at);
            drop(timers);
            let late = limit.is_some_and(|l| Instant::now() >= l);
            if (allow_local && soon) || late || self.remote.connection.is_stopping() {
                return Ok(());
            }
            self.remote.connection.wait_for_change(changes, limit);
            changes = self.remote.connection.changes();
        }
    }
}

/// What a step is about.
enum Cause {
    Change(String, Vec<Current>),
    /// With the token that consumes it.
    Message(Message, Value),
    /// The first action in the answer to `get`.
    Action,
}

struct Effect {
    /// A message was consumed or sent.
    moved: bool,
    saved: bool,
}
