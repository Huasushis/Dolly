//! Runs a module package against written test cases.
//!
//! The module runs exactly as in an instance: as its own process, with the
//! real storage and scheduling. Only the other end is replaced: a module named
//! `tester`, played by this code, is connected to every port.
//!
//! The format of a case is documented in `docs/testing-modules.md`.

use crate::engine::{self, Handle};
use crate::grants;
use crate::logs::ModuleLog;
use crate::process::{self, Method};
use crate::supervisor::{Assignment, Directive, ModuleStatus, Phase, Supervised, Supervisor};
use crate::{HostError, Result, fail, instance, new_id};
use dolly_config::deploy::Listener;
use dolly_config::manifest::{self, Start};
use dolly_config::{Deployment, Installed, Library, Template};
use dolly_graph::{Feedback, Graph, Hub, Ports};
use dolly_store::{ATTACHMENT, CHUNK, Change, Commit, Limits, Store};
use dolly_wire::start::ServiceAddress;
use dolly_wire::{ErrorCode, Message};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout_at};

/// One test case, the contents of `tests/NAME.json`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Case {
    pub format: u64,
    /// What the case shows, for people.
    #[serde(default)]
    pub summary: String,
    /// Parameters, as in a template.
    #[serde(default)]
    pub set: BTreeMap<String, Value>,
    /// Ports that nothing is connected to.
    #[serde(default)]
    pub unconnected: BTreeSet<String>,
    /// Stand-ins for services: what each connection receives and answers.
    #[serde(default)]
    pub services: BTreeMap<String, Vec<ServiceExchange>>,
    /// Contents of the folders the module is given: role, file name, text.
    #[serde(default)]
    pub folders: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default)]
    pub secrets: BTreeMap<String, String>,
    /// Limit for every single step.
    #[serde(default = "default_timeout")]
    pub timeout_ms: u64,
    pub steps: Vec<Step>,
}

fn default_timeout() -> u64 {
    5000
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceExchange {
    pub receive: String,
    pub send: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Step {
    /// Sends a message to an input of the module.
    Send(Sent),
    /// Takes the next message from an output and compares it.
    Expect(Expected),
    /// Waits until the module's saved state has this value.
    ExpectState(ExpectedState),
    /// Waits until the module has nothing left to do.
    ExpectIdle(Empty),
    /// Like `expectIdle`, and no message may be waiting at an output.
    ExpectNothing(Output),
    /// Asks the module to carry out one of its actions, and waits until it has.
    Action(Asked),
    /// Connects to a listener of the module, sends a text and compares the
    /// beginning of the answer.
    Connect(Connect),
    /// Waits until a file in a folder of the module has this text.
    ExpectFile(ExpectedFile),
    /// Ends the process and lets a new one continue.
    Restart(Restart),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Empty {}

/// The contents of an attachment, in UTF-8.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Contents {
    Text(String),
    /// The text again and again, for long contents.
    Repeated {
        text: String,
        times: usize,
    },
}

impl Contents {
    fn bytes(&self) -> std::result::Result<Vec<u8>, String> {
        let (text, times) = match self {
            Contents::Text(text) => (text, 1),
            Contents::Repeated { text, times } => (text, *times),
        };
        // Check the expanded length before allocating, as the store checks
        // the size only after the case has already built the attachment.
        if text.len().saturating_mul(times) as u64 > dolly_store::MAX_ATTACHMENT {
            return Err("an attachment in the test case is too large".into());
        }
        Ok(text.as_bytes().repeat(times))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Asked {
    pub name: String,
    #[serde(default)]
    pub values: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Sent {
    #[serde(rename = "in")]
    pub input: String,
    /// Entries that are attachments.
    #[serde(default)]
    pub attachments: BTreeMap<String, Contents>,
    /// `data`, `type` and `alt` of the message.
    #[serde(flatten)]
    pub message: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Expected {
    #[serde(rename = "out")]
    pub output: String,
    #[serde(default)]
    pub attachments: BTreeMap<String, Contents>,
    #[serde(flatten)]
    pub message: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum ExpectedState {
    Value {
        #[serde(default)]
        at: String,
        is: Value,
    },
    Missing {
        at: String,
        missing: bool,
    },
}

impl ExpectedState {
    fn check(&self) -> Result<()> {
        let at = match self {
            Self::Value { at, .. } if at.is_empty() => return Ok(()),
            Self::Value { at, .. } | Self::Missing { at, missing: true } => at,
            Self::Missing { .. } => return fail("missing must be true"),
        };
        let valid =
            at.starts_with('/') && at.split('~').skip(1).all(|part| part.starts_with(['0', '1']));
        if !valid {
            return fail(format!("{at:?} is not a JSON Pointer"));
        }
        Ok(())
    }

    fn matches(&self, state: &Value) -> bool {
        match self {
            Self::Value { at, is } => state.pointer(at) == Some(is),
            Self::Missing { at, .. } => state.pointer(at).is_none(),
        }
    }

    fn difference(&self, state: &Value) -> String {
        let (at, expected) = match self {
            Self::Value { at, is } => (at, is.to_string()),
            Self::Missing { at, .. } => (at, "missing".into()),
        };
        let found = state.pointer(at).map_or_else(|| "missing".into(), Value::to_string);
        format!("expected state at {at:?} to be {expected}\n     but got {found}")
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    #[serde(rename = "out")]
    pub output: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Connect {
    pub listener: String,
    pub send: String,
    pub receive: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedFile {
    pub folder: String,
    pub name: String,
    pub is: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Restart {
    /// Kill the process at once instead of asking it to stop.
    #[serde(default)]
    pub kill: bool,
}

/// Why a case failed.
#[derive(Debug, Clone)]
pub struct Failure {
    /// Counted from 1. `None` if no particular step is to blame.
    pub step: Option<usize>,
    pub message: String,
    /// What the module wrote to its diagnostic output.
    pub log: Vec<String>,
}

pub struct Outcome {
    pub failure: Option<Failure>,
    pub log: Vec<String>,
}

const MODULE: &str = "module";
const TESTER: &str = "tester";

struct Tester {
    engine: Handle,
    module: Supervised,
    generation: u64,
    version: u64,
    /// Failures caused by the case itself.
    kills: usize,
    actions: BTreeMap<String, manifest::Action>,
    listeners: BTreeMap<String, std::net::SocketAddr>,
    folders: BTreeMap<String, std::path::PathBuf>,
}

/// Folder contents are flat. A single component also lets us check for a
/// symbolic link on the final open without following any intermediate links.
fn check_file_name(name: &str) -> Result<()> {
    let path = Path::new(name);
    if path.file_name() != Some(path.as_os_str()) || name.contains('\0') {
        return fail(format!("{name:?} must be a single file name"));
    }
    Ok(())
}

impl Case {
    fn check(&self, manifest: &manifest::Manifest, unconfined: bool) -> Result<()> {
        if self.format != 1 {
            return fail(format!("format {} is not supported, expected 1", self.format));
        }
        if self.steps.is_empty() {
            return fail("a test case needs at least one step");
        }
        if manifest.network && !unconfined {
            return fail("a module test cannot grant unrestricted network access");
        }
        for (role, files) in &self.folders {
            if !manifest.folders.contains_key(role) || !dolly_graph::is_name(role) {
                return fail(format!("the package has no folder role {role:?}"));
            }
            for name in files.keys() {
                check_file_name(name)?;
            }
        }
        for role in self.secrets.keys() {
            if !manifest.secrets.contains_key(role) || !dolly_graph::is_name(role) {
                return fail(format!("the package has no secret role {role:?}"));
            }
        }
        for step in &self.steps {
            match step {
                Step::ExpectFile(f) => {
                    if !self.folders.contains_key(&f.folder) {
                        return fail(format!("the case has no folder {:?}", f.folder));
                    }
                    check_file_name(&f.name)?;
                }
                Step::ExpectState(e) => e.check()?,
                Step::ExpectNothing(Output { output }) | Step::Expect(Expected { output, .. })
                    if !manifest.ports.outputs.contains(output) =>
                {
                    return fail(format!("the module has no output {output:?}"));
                }
                Step::Send(s) if !manifest.ports.inputs.contains(&s.input) => {
                    return fail(format!("the module has no input {:?}", s.input));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Check the opened file itself, since the module can replace it while it runs.
fn file_matches(path: &Path, expected: &str) -> std::io::Result<bool> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("expected a regular file"));
    }
    let mut contents = Vec::new();
    file.take(expected.len() as u64 + 1).read_to_end(&mut contents)?;
    Ok(contents == expected.as_bytes())
}

/// Runs one case with a fresh, temporary instance.
pub async fn run(
    package: &Installed,
    case: &Case,
    echo: bool,
    unconfined: bool,
) -> Result<Outcome> {
    case.check(&package.manifest, unconfined)?;
    let library = Library::in_place(&[&package.directory])?;
    let template: Template = serde_json::from_value(json!({
        "format": 1, "label": "test",
        "modules": {MODULE: {"package": package.manifest.name, "label": MODULE, "set": case.set}},
    }))
    .expect("has the right form");
    let plan = template.compile(&library, 1, &BTreeMap::new())?;
    let graph = connect(&package.manifest.ports, &case.unconnected)?;

    let directory = tempfile::Builder::new()
        .prefix("dolly-test-")
        .tempdir()
        .map_err(|e| HostError(format!("cannot create a temporary directory: {e}")))?;
    let place = |name: &str| -> Result<_> {
        let path = directory.path().join(name);
        std::fs::create_dir(&path).map_err(|e| HostError(format!("{}: {e}", path.display())))?;
        Ok(path)
    };
    let (data, cache, logs) = (place("data")?, place("cache")?, place("logs")?);
    let mid = new_id("m");
    let identities = BTreeMap::from([(MODULE.into(), mid.clone()), (TESTER.into(), new_id("m"))]);
    let database = directory.path().join("local.db");
    let store = Store::create(&database, &graph, &Limits::default(), &identities, &Value::Null)?;

    let mut services = BTreeMap::new();
    let mut stand_ins = Vec::new();
    for (role, need) in &package.manifest.services {
        match case.services.get(role) {
            Some(exchanges) => {
                let (address, task) = stand_in(&need.protocol, exchanges.clone()).await?;
                services.insert(role.clone(), address);
                stand_ins.push(task);
            }
            None if need.required => {
                return fail(format!("the case has no stand-in for the required service {role:?}"));
            }
            None => {}
        }
    }
    if let Some(role) = case.services.keys().find(|r| !services.contains_key(*r)) {
        return fail(format!("the package has no service role {role:?}"));
    }
    let mut deployment = Deployment::default();
    let write = |path: &Path, text: &str| {
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .and_then(|mut file| file.write_all(text.as_bytes()))
            .map_err(|e| HostError(format!("{}: {e}", path.display())))
    };
    let given = deployment.folders.entry(MODULE.into()).or_default();
    for (role, files) in &case.folders {
        let folder = place(&format!("folder-{role}"))?.canonicalize().expect("just created");
        for (name, text) in files {
            write(&folder.join(name), text)?;
        }
        given.insert(role.clone(), folder);
    }
    let folders = given.clone();
    let given = deployment.secrets.entry(MODULE.into()).or_default();
    for (role, text) in &case.secrets {
        let path = directory.path().canonicalize().expect("exists").join(format!("secret-{role}"));
        write(&path, text)?;
        given.insert(role.clone(), path);
    }
    let any = Listener { host: std::net::Ipv4Addr::LOCALHOST.into(), port: 0 };
    let listeners = package.manifest.listeners.keys().map(|role| (role.clone(), any.clone()));
    deployment.listeners.insert(MODULE.into(), listeners.collect());
    if unconfined && package.manifest.network {
        deployment.network.insert(MODULE.into());
    }
    // The stand-ins were made above; the rest is checked as in an instance.
    let mut without_services = package.clone();
    without_services.manifest.services.clear();
    let mut grants = deployment.bind(&plan, &Library::of(without_services))?;
    grants.get_mut(MODULE).expect("one module").services = services;
    let mut prepared = grants::prepare(grants, &[], None, &BTreeMap::new())?;
    let given = prepared.remove(MODULE).expect("one module");
    let addresses = given.listeners.iter();
    let listeners = addresses.map(|(r, l)| (r.clone(), l.local_addr().expect("is bound")));
    let listeners = listeners.collect();
    let method = Method {
        confine: if unconfined { None } else { Some(crate::confine::check()?) },
        groups: None,
    };
    let reach = given.reach.clone();

    let on_demand = package.manifest.run.start == Start::OnDemand;
    let status = Arc::new(Mutex::new(ModuleStatus::new(on_demand)));
    let log = Arc::new(ModuleLog::new(&logs, MODULE, echo));
    let (directives, inbox) = mpsc::unbounded_channel();
    let (stop, stopped) = watch::channel(false);
    let assigned = Assignment {
        package: package.clone(),
        module: plan.modules[MODULE].clone(),
        cfg: 1,
        rev: 1,
        connected: instance::connected(&graph, MODULE),
        given,
    };
    let (engine, finished) = engine::start(store, None)?;
    let generation = engine.call(|e| e.start_generation(TESTER)).await??;
    let seat = engine.seat(MODULE);
    let supervisor = Supervisor {
        engine: engine.clone(),
        seat: seat.clone(),
        name: MODULE.into(),
        mid,
        assigned,
        run: new_id("e"),
        method,
        remains: Vec::new(),
        data,
        cache,
        log: log.clone(),
        status: status.clone(),
        directives: inbox,
        stop: stopped,
    };
    let supervising = tokio::spawn(supervisor.run());
    let module = Supervised { status, directives, log: log.clone(), on_demand, seat, reach };
    let mut tester = Tester {
        engine: engine.clone(),
        module,
        generation,
        version: 0,
        kills: 0,
        actions: package.manifest.actions.clone(),
        listeners,
        folders,
    };

    // An assertion about the initial state can otherwise succeed before
    // the module has even introduced itself.
    let mut failure = None;
    if !on_demand {
        let ready =
            || matches!(tester.status().phase, Phase::Ready | Phase::Finished).then_some(());
        let deadline = Instant::now() + crate::session::HELLO_TIMEOUT;
        if let Err(reason) =
            tester.until(deadline, || "the module did not become ready".into(), ready).await
        {
            failure = Some((None, reason));
        }
    }
    for (i, step) in case.steps.iter().enumerate() {
        if failure.is_some() {
            break;
        }
        let deadline = Instant::now() + Duration::from_millis(case.timeout_ms);
        if let Err(message) = tester.perform(step, deadline).await {
            failure = Some((Some(i + 1), message));
            break;
        }
    }
    let _ = stop.send(true);
    let supervised = supervising.await;
    let left = process::end_orphans().await;
    engine.stop();
    let saved = finished.await;
    stand_ins.iter().for_each(tokio::task::JoinHandle::abort);
    supervised.map_err(|e| HostError(format!("the supervisor failed: {e}")))?;
    saved.map_err(|e| HostError(format!("the writer stopped: {e}")))??.audit()?;

    let end = tester.status();
    if failure.is_none() && end.failures > tester.kills {
        let reason = end.last_error.unwrap_or_else(|| "see the log".into());
        failure = Some((None, format!("every step passed, but the process failed once: {reason}")));
    }
    if failure.is_none() && !left.is_empty() {
        failure = Some((None, format!("processes {left:?} started by the module did not end")));
    }
    let log = log.recent(100);
    let failure = failure.map(|(step, message)| Failure { step, message, log: log.clone() });
    Ok(Outcome { failure, log })
}

/// Joins every port of the module with a port of the same name of the tester.
fn connect(ports: &Ports, unconnected: &BTreeSet<String>) -> Result<Graph> {
    let known = |p: &&String| ports.inputs.contains(p) || ports.outputs.contains(p);
    if let Some(port) = unconnected.iter().find(|p| !known(p)) {
        return fail(format!("the module has no port {port:?}"));
    }
    let mut hubs = BTreeMap::new();
    let used = |list: &[String]| -> Vec<String> {
        list.iter().filter(|p| !unconnected.contains(*p)).cloned().collect()
    };
    let (inputs, outputs) = (used(&ports.inputs), used(&ports.outputs));
    for (kind, list, from, to) in
        [("in", &inputs, TESTER, MODULE), ("out", &outputs, MODULE, TESTER)]
    {
        for (i, port) in list.iter().enumerate() {
            let hub = Hub {
                from: vec![format!("{from}.{port}")],
                to: vec![format!("{to}.{port}")],
                capacity: 16,
            };
            hubs.insert(format!("{kind}{i}"), hub);
        }
    }
    let both = !inputs.is_empty() && !outputs.is_empty();
    let members = vec![MODULE.to_string(), TESTER.to_string()];
    Ok(Graph {
        rev: 1,
        ports: BTreeMap::from([
            (MODULE.into(), ports.clone()),
            (TESTER.into(), Ports { inputs: ports.outputs.clone(), outputs: ports.inputs.clone() }),
        ]),
        hubs,
        feedback: if both {
            vec![Feedback { members, policy: dolly_graph::LoopPolicy::Budget(1_000_000) }]
        } else {
            Vec::new()
        },
    })
}

/// Listens on this machine and follows the script on every connection.
async fn stand_in(
    protocol: &str,
    exchanges: Vec<ServiceExchange>,
) -> Result<(ServiceAddress, tokio::task::JoinHandle<()>)> {
    let cannot = |e: std::io::Error| HostError(format!("cannot start a stand-in service: {e}"));
    let listener = TcpListener::bind("127.0.0.1:0").await.map_err(cannot)?;
    let address = ServiceAddress {
        host: Some("127.0.0.1".into()),
        port: Some(listener.local_addr().map_err(cannot)?.port()),
        path: None,
        protocol: protocol.to_string(),
        timeout_ms: 2000,
    };
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let exchanges = exchanges.clone();
            tokio::spawn(async move {
                for exchange in exchanges {
                    let mut received = vec![0; exchange.receive.len()];
                    if stream.read_exact(&mut received).await.is_err()
                        || received != exchange.receive.as_bytes()
                        || stream.write_all(exchange.send.as_bytes()).await.is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    Ok((address, task))
}

/// `handles` names the entries that are attachments.
fn message(
    fields: &serde_json::Map<String, Value>,
    handles: &BTreeMap<String, String>,
) -> std::result::Result<Message, String> {
    let mut fields = fields.clone();
    for (key, handle) in handles {
        for (part, value) in [("data", handle.as_str()), ("type", ATTACHMENT)] {
            let part = fields.entry(part).or_insert_with(|| json!({}));
            part.as_object_mut().ok_or("expected an object")?.insert(key.clone(), value.into());
        }
    }
    Message::from_value(Value::Object(fields)).map_err(|e| e.to_string())
}

/// The entries of a message that are attachments, with their handles.
fn attachments(message: &Message) -> BTreeMap<String, String> {
    let all = message.data().iter().filter(|(k, _)| message.format_of(k) == Some(ATTACHMENT));
    all.map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect()
}

/// Says how contents differ, without showing all of them.
fn compare_contents(key: &str, expected: &[u8], actual: &[u8]) -> std::result::Result<(), String> {
    if expected == actual {
        return Ok(());
    }
    let same = expected.iter().zip(actual).take_while(|(a, b)| a == b).count();
    let show = |bytes: &[u8]| {
        let part = &bytes[same..bytes.len().min(same + 40)];
        format!("{:?} ({} bytes in all)", String::from_utf8_lossy(part), bytes.len())
    };
    let (expected, actual) = (show(expected), show(actual));
    Err(format!(
        "attachment {key:?}: from byte {same}\n     expected {expected}\n     but got {actual}"
    ))
}

/// Data, the format of every entry, and descriptions.
fn complete(message: &Message) -> Value {
    let all = message.formats().into_iter().map(String::from).chain(["text".into()]).collect();
    let mut fields = message.view(&all).to_fields();
    fields.remove("missing");
    Value::Object(fields)
}

impl Tester {
    fn status(&self) -> ModuleStatus {
        self.module.status.lock().expect("no panic while held").clone()
    }

    /// Waits until `look` returns a value. Fails when the module cannot
    /// continue, or at the deadline with the text of `waiting`.
    async fn until<T>(
        &self,
        deadline: Instant,
        waiting: impl Fn() -> String,
        mut look: impl FnMut() -> Option<T>,
    ) -> std::result::Result<T, String> {
        let mut views = [TESTER, MODULE].map(|m| self.engine.seat(m).view.subscribe());
        loop {
            let progress = self.engine.progress.notified();
            tokio::pin!(progress);
            progress.as_mut().enable();
            views.iter_mut().for_each(|v| drop(v.borrow_and_update()));
            if let Some(found) = look() {
                return Ok(found);
            }
            let status = self.status();
            if status.phase == Phase::Quarantined {
                let reason = status.last_error.unwrap_or_default();
                return Err(format!("the module failed repeatedly: {reason}"));
            }
            let [tester, module] = &mut views;
            let change = async {
                tokio::select! {
                    _ = tester.changed() => {}
                    _ = module.changed() => {}
                    () = progress => {}
                }
            };
            if timeout_at(deadline, change).await.is_err() {
                return Err(waiting());
            }
        }
    }

    async fn commit(
        &mut self,
        deadline: Instant,
        take: Option<String>,
        send: Option<(String, Message)>,
    ) -> std::result::Result<(), String> {
        loop {
            let commit = Commit {
                generation: self.generation,
                version: self.version + 1,
                state: Value::Null,
                take: take.clone(),
                send: send.clone(),
                ..Commit::default()
            };
            match self.engine.commit(TESTER, commit).await {
                Ok(_) => {
                    self.version += 1;
                    return Ok(());
                }
                Err(r) if r.code == ErrorCode::WouldBlock => {
                    let port = &send.as_ref().expect("only sending can block").0;
                    let seat = self.engine.seat(TESTER);
                    let look = || seat.view.borrow().writable.contains(port).then_some(());
                    let full =
                        || format!("input {port:?} is full, the module does not take messages");
                    self.until(deadline, full, look).await?;
                }
                Err(r) => return Err(r.to_string()),
            }
        }
    }

    /// Stores an attachment to be sent to the module.
    async fn store(&self, contents: Vec<u8>) -> std::result::Result<String, String> {
        let generation = self.generation;
        let store = move |s: &mut Store| {
            let handle = s.begin_attachment(TESTER, generation, contents.len() as u64)?;
            for (i, chunk) in contents.chunks(CHUNK as usize).enumerate() {
                s.put_chunk(TESTER, generation, &handle, i as u64 * CHUNK, chunk)?;
            }
            Ok(handle)
        };
        self.engine.attachment(TESTER, store).await.map_err(|r| r.to_string())
    }

    /// Reads an attachment of the first message from an output.
    async fn read(&self, output: &str, handle: &str) -> std::result::Result<Vec<u8>, String> {
        let (generation, inputs, handle) =
            (self.generation, vec![output.to_string()], handle.to_string());
        let read = move |s: &mut Store| {
            let mut all = Vec::new();
            loop {
                let at = all.len() as u64;
                let (part, size) =
                    s.read_attachment(TESTER, generation, &inputs, &handle, at, CHUNK)?;
                all.extend(part);
                if all.len() as u64 >= size {
                    return Ok(all);
                }
            }
        };
        self.engine.attachment(TESTER, read).await.map_err(|r| r.to_string())
    }

    async fn perform(&mut self, step: &Step, deadline: Instant) -> std::result::Result<(), String> {
        match step {
            Step::Send(s) => {
                let mut handles = BTreeMap::new();
                for (key, contents) in &s.attachments {
                    handles.insert(key.clone(), self.store(contents.bytes()?).await?);
                }
                let port = (s.input.clone(), message(&s.message, &handles)?);
                self.commit(deadline, None, Some(port)).await
            }
            Step::Expect(e) => {
                // Handles are not known in advance, only contents.
                let same = |keys: &mut dyn Iterator<Item = &String>| {
                    keys.map(|k| (k.clone(), "(attachment)".to_string())).collect()
                };
                let expected = complete(&message(&e.message, &same(&mut e.attachments.keys()))?);
                let seat = self.engine.seat(TESTER);
                let look = || seat.view.borrow().heads.get(&e.output).cloned();
                let none = || format!("no message arrived from {:?}", e.output);
                let head = self.until(deadline, none, look).await?;
                let handles = attachments(&head.message);
                let mut contents = BTreeMap::new();
                for (key, handle) in &handles {
                    contents.insert(key, self.read(&e.output, handle).await?);
                }
                self.commit(deadline, Some(head.token.clone()), None).await?;
                let Value::Object(fields) = head.message.to_value() else { unreachable!() };
                let actual = complete(&message(&fields, &same(&mut handles.keys()))?);
                if actual != expected {
                    return Err(format!("expected {expected}\n     but got {actual}"));
                }
                e.attachments
                    .iter()
                    .try_for_each(|(key, c)| compare_contents(key, &c.bytes()?, &contents[key]))
            }
            Step::ExpectState(e) => {
                let seat = self.engine.seat(MODULE);
                let state = || -> Value {
                    serde_json::from_str(&seat.view.borrow().state).expect("stored by the host")
                };
                let other = || e.difference(&state());
                self.until(deadline, other, || e.matches(&state()).then_some(())).await
            }
            Step::ExpectIdle(_) => self.idle(deadline).await,
            Step::ExpectNothing(o) => {
                self.idle(deadline).await?;
                match self.engine.seat(TESTER).view.borrow().heads.get(&o.output) {
                    None => Ok(()),
                    Some(head) => Err(format!("unexpected message {}", complete(&head.message))),
                }
            }
            Step::Action(a) => {
                let Some(action) = self.actions.get(&a.name) else {
                    return Err(format!("the package has no action {:?}", a.name));
                };
                let change = Change::Request {
                    module: MODULE.into(),
                    action: a.name.clone(),
                    values: json!(action.complete(&a.values).map_err(|e| e.to_string())?),
                    within: None,
                };
                let request = self.engine.call(move |e| e.control(None, &change, json!({}))).await;
                let request = request.map_err(|_| "the writer thread has stopped")?;
                request.map_err(|e| e.to_string())?;
                let seat = self.engine.seat(MODULE);
                let waits = || format!("the module did not carry out {:?}", a.name);
                let look = || seat.view.borrow().action.is_none().then_some(());
                self.until(deadline, waits, look).await
            }
            Step::Connect(c) => {
                let Some(address) = self.listeners.get(&c.listener) else {
                    return Err(format!("the module has no listener {:?}", c.listener));
                };
                let mut received = vec![0; c.receive.len()];
                let talk = async {
                    let mut stream = tokio::net::TcpStream::connect(address).await?;
                    stream.write_all(c.send.as_bytes()).await?;
                    stream.read_exact(&mut received).await
                };
                match timeout_at(deadline, talk).await {
                    Ok(Ok(_)) if received == c.receive.as_bytes() => Ok(()),
                    Ok(Ok(_)) => Err(format!(
                        "expected {:?}, received {:?}",
                        c.receive,
                        String::from_utf8_lossy(&received)
                    )),
                    Ok(Err(e)) => Err(format!("the connection failed: {e}")),
                    Err(_) => Err("no complete answer in time".into()),
                }
            }
            Step::ExpectFile(f) => {
                let Some(folder) = self.folders.get(&f.folder) else {
                    return Err(format!("the case has no folder {:?}", f.folder));
                };
                let path = folder.join(&f.name);
                loop {
                    let reason = match file_matches(&path, &f.is) {
                        Ok(true) => return Ok(()),
                        Ok(false) => "contents differ",
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "file missing",
                        Err(e) => return Err(format!("{}: {e}", f.name)),
                    };
                    if Instant::now() >= deadline {
                        return Err(format!("{}: {reason}", f.name));
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
            Step::Restart(r) => {
                let ready = || self.status().phase == Phase::Ready;
                let none = || "the module is not running".to_string();
                self.until(deadline, none, || ready().then_some(())).await?;
                let before = self.status();
                if r.kill {
                    let pid = before
                        .pid
                        .and_then(|p| rustix::process::Pid::from_raw(p as i32))
                        .ok_or("the module has no process")?;
                    rustix::process::kill_process(pid, rustix::process::Signal::KILL)
                        .map_err(|e| format!("cannot stop the module: {e}"))?;
                    self.kills += 1;
                } else {
                    let generation = self.module.seat.view.borrow().generation;
                    self.module
                        .directives
                        .send(Directive::Restart(generation))
                        .map_err(|_| "the supervisor stopped")?;
                }
                let again = || {
                    let s = self.status();
                    let running = s.phase == Phase::Ready && s.generation > before.generation;
                    (running || s.phase == Phase::Asleep).then_some(())
                };
                self.until(deadline, || "no new process became ready".into(), again).await
            }
        }
    }

    async fn idle(&self, deadline: Instant) -> std::result::Result<(), String> {
        let busy = || "the module still has work or a pending timer".to_string();
        loop {
            let quiet = || self.module.is_quiet().then(|| self.module.seat.view.borrow().clock);
            let clock = self.until(deadline, busy, quiet).await?;
            let engine = self.engine.call(|e| e.is_quiet()).await.unwrap_or(false);
            if engine && quiet() == Some(clock) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(busy());
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

/// Reads all cases of a package, sorted by name.
pub fn cases(package: &Path) -> Result<Vec<(String, Case)>> {
    let directory = package.join("tests");
    let entries = std::fs::read_dir(&directory)
        .map_err(|e| HostError(format!("{}: {e}", directory.display())))?;
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| HostError(format!("{}: {e}", directory.display())))?;
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "json") {
            let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            found.push((name, dolly_config::read(&path)?));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> manifest::Manifest {
        serde_json::from_str(include_str!("../../../conformance/sdk/python/dolly-package.json"))
            .unwrap()
    }

    fn case(steps: Value) -> Case {
        serde_json::from_value(json!({"format": 1, "steps": steps})).unwrap()
    }

    #[test]
    fn repeated_contents_are_bounded_before_allocation() {
        let large = Contents::Repeated { text: "ab".into(), times: usize::MAX };
        assert!(large.bytes().is_err());
        let small = Contents::Repeated { text: "é".into(), times: 2 };
        assert_eq!(small.bytes().unwrap(), "éé".as_bytes());
    }

    #[test]
    fn a_case_needs_steps_and_known_ports() {
        let package = manifest();
        assert!(case(json!([])).check(&package, false).is_err());
        for step in [
            json!({"expectNothing":{"out":"absent"}}),
            json!({"expect":{"out":"absent","data":{"n":1}}}),
            json!({"send":{"in":"absent","data":{"n":1}}}),
        ] {
            assert!(case(json!([step])).check(&package, false).is_err());
        }
        case(json!([{"expectNothing":{"out":"echoed"}}])).check(&package, false).unwrap();
    }

    #[test]
    fn a_network_requirement_is_not_permission() {
        let mut package = manifest();
        package.network = true;
        let check = case(json!([{"expectIdle":{}}]));
        assert!(check.check(&package, false).is_err());
        check.check(&package, true).unwrap();
    }

    #[test]
    fn missing_and_null_are_distinct() {
        let null: ExpectedState = serde_json::from_value(json!({"at":"/a","is":null})).unwrap();
        let missing: ExpectedState =
            serde_json::from_value(json!({"at":"/a","missing":true})).unwrap();
        null.check().unwrap();
        missing.check().unwrap();
        assert!(missing.matches(&json!({})));
        assert!(!missing.matches(&json!({"a":null})));
        assert!(!null.matches(&json!({})));
        assert!(null.matches(&json!({"a":null})));
        for value in [
            json!({"at":"bad","missing":true}),
            json!({"at":"/~x","missing":true}),
            json!({"at":"/a","missing":false}),
            json!({"missing":true}),
            json!({"at":"/a","is":null,"missing":true}),
        ] {
            if let Ok(test) = serde_json::from_value::<ExpectedState>(value) {
                assert!(test.check().is_err());
            }
        }
    }

    #[test]
    fn a_case_uses_only_declared_roles_and_simple_file_names() {
        let package = manifest();
        let mut test = case(json!([{"expectIdle":{}}]));
        test.secrets.insert("unknown".into(), "test".into());
        assert!(test.check(&package, false).is_err());
        test.secrets.clear();
        test.folders.insert("unknown".into(), BTreeMap::new());
        assert!(test.check(&package, false).is_err());
        test.folders.clear();
        for name in ["", ".", "..", "/absolute", "dir/name", "../file", "file/", "a\0b"] {
            test.folders.insert("shared".into(), BTreeMap::from([(name.into(), "x".into())]));
            assert!(test.check(&package, false).is_err(), "{name:?}");
            let mut read = case(json!([{"expectFile":{"folder":"shared","name":name,"is":"x"}}]));
            read.folders.insert("shared".into(), BTreeMap::new());
            assert!(read.check(&package, false).is_err(), "{name:?}");
        }
        check_file_name("a file.txt").unwrap();
    }

    #[test]
    fn expected_files_are_regular_files_not_links() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("file");
        let link = folder.path().join("link");
        std::fs::write(&file, "abc").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(file_matches(&file, "abc").unwrap());
        assert!(!file_matches(&file, "ab").unwrap());
        assert!(file_matches(&link, "abc").is_err());
        assert!(file_matches(folder.path(), "").is_err());
    }
}
