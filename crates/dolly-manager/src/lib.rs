//! The manager: starts, watches and changes many instances.
//!
//! It stores what each instance should be doing and brings that about. It has
//! no part in exchanging messages. If it ends, all instances keep running, and
//! the next manager finds them again.
//!
//! An instance counts as running only if its worker answers with the right
//! identity, and as stopped only if nobody holds its directory lock. Anything
//! else is **unresolved**: the manager then neither starts nor ends anything.
//!
//! Every run of a worker has an identity, its *epoch*. The manager stores it
//! before it creates the process, and the process asks for confirmation before
//! it touches any data. A start that comes too late is therefore harmless.

mod registry;
mod services;
mod settings;

pub use registry::{Event, Record};

use dolly_config::{Deployment, Library, Template};
use dolly_host::client::{self, CallError};
use dolly_host::control::{self, Refusal, parse, refuse};
use dolly_host::instance::{self, Instance};
use dolly_host::{HostError, Result, new_id};
use registry::{Registry, StoredPlan};
use rustix::fs::{FlockOperation, Mode, OFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use services::Services;
use settings::{Settings, StartWith};
use std::collections::BTreeMap;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio::task::JoinSet;

/// How often every instance is looked at without a reason.
const INTERVAL: Duration = Duration::from_millis(1000);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const WORKER_TIMEOUT: Duration = Duration::from_secs(20);
/// A process that does not answer for this long is unresolved.
const START_TIMEOUT: Duration = Duration::from_secs(60);

/// Socket of the manager that uses this directory for its data.
pub fn socket(home: &Path) -> PathBuf {
    home.join("manager/manager.sock")
}

/// What was seen when an instance was last looked at.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum Observed {
    Stopped,
    Starting {
        epoch: String,
    },
    /// The worker does not answer any more, but its processes still exist.
    Ending {
        epoch: String,
    },
    Running {
        epoch: String,
        pid: u64,
        ready: bool,
        stopping: bool,
        cfg: u64,
        rev: u64,
        managed: bool,
    },
    Unresolved {
        reason: String,
    },
}

/// The last known run of an instance, while its processes exist.
struct Run {
    epoch: String,
    /// When it was started, or answered for the last time.
    since: Instant,
    answered: bool,
    /// Absent if systemd takes care of it.
    process: Option<tokio::process::Child>,
}

/// How workers are started.
pub enum Starter {
    Systemd(Services),
    /// As children of the manager, which keep running if it ends. The kernel
    /// ends the modules with their worker, because each of them is confined to
    /// a process namespace of its own.
    Processes,
}

struct Manager {
    home: PathBuf,
    /// Program to start workers with: this one.
    program: PathBuf,
    registry: Mutex<Registry>,
    observed: Mutex<BTreeMap<String, (Observed, Instant)>>,
    runs: Mutex<BTreeMap<String, Run>>,
    starter: Starter,
    /// Workers run modules with all rights of the user.
    unconfined: bool,
    /// One operation at a time for each instance.
    turns: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Look at all instances now.
    look: Notify,
    _lock: OwnedFd,
}

type Answer = std::result::Result<Value, Refusal>;

fn storage<T>(result: registry::Result<T>) -> std::result::Result<T, Refusal> {
    result.or_else(|e| refuse("FAILED", format!("the manager cannot store data: {e}")))
}

fn host<T>(result: Result<T>) -> std::result::Result<T, Refusal> {
    result.or_else(|e| refuse("REFUSED", e.0))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Named {
    instance: String,
}

/// A request that changes something.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Changing {
    /// Identifies this operation. Repeating it returns the stored result.
    op: String,
    instance: String,
    /// If given, nothing may have changed since this version of the intent.
    #[serde(default)]
    seq: Option<u64>,
    #[serde(default = "empty")]
    args: Value,
}

fn empty() -> Value {
    json!({})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArguments {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    template: Value,
    #[serde(default)]
    deployment: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Register {
    root: PathBuf,
    #[serde(default)]
    deployment: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Deploy {
    deployment: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyPlan {
    plan: String,
    /// The caller has seen that the connections change.
    #[serde(default)]
    connections: bool,
    /// Seconds in which messages on connections that go away have to be
    /// consumed.
    #[serde(default)]
    within: Option<u64>,
    /// Lose such messages instead of waiting.
    #[serde(default)]
    discard: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MakePlan {
    instance: String,
    template: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Events {
    after: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OperationId {
    op: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Log {
    instance: String,
    module: String,
    lines: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    iid: String,
    epoch: String,
}

/// Runs a manager until `shutdown` completes. Instances are not stopped.
/// `ready` gets a sentence about how instances are started.
pub async fn run(
    home: &Path,
    unconfined: bool,
    shutdown: impl Future<Output = ()>,
    ready: impl FnOnce(&str),
) -> Result<()> {
    let settings = Settings::read(home)?;
    let directory = home.join("manager");
    let cannot = |e: std::io::Error| HostError(format!("{}: {e}", directory.display()));
    for path in [&directory, &directory.join("instances"), &directory.join("deployments")] {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path).map_err(cannot)?;
    }
    let flags = OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC;
    let lock = rustix::fs::open(&directory, flags, Mode::empty()).map_err(|e| cannot(e.into()))?;
    rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive)
        .map_err(|_| HostError(format!("another manager uses {}", home.display())))?;
    let (starter, how) = match settings.start_with {
        StartWith::Processes => (Starter::Processes, "as processes".to_string()),
        with => match Services::find().await {
            Ok(services) => (Starter::Systemd(services), "as services of systemd".into()),
            Err(e) if with == StartWith::Auto => {
                (Starter::Processes, format!("as processes, because {e}"))
            }
            Err(e) => return Err(e),
        },
    };
    let registry = Registry::open(&directory.join("registry.db"), &settings)
        .map_err(|e| HostError(format!("cannot open the registry: {e}")))?;
    let manager = Arc::new(Manager {
        home: home.to_path_buf(),
        program: std::env::current_exe().map_err(cannot)?,
        registry: Mutex::new(registry),
        observed: Mutex::default(),
        runs: Mutex::default(),
        starter,
        unconfined,
        turns: Mutex::default(),
        look: Notify::new(),
        _lock: lock,
    });
    let inherited = client::inherited_listener().map_err(cannot)?;
    let own = inherited.is_none();
    let listener = match inherited {
        Some(listener) => listener,
        None => client::listen(&socket(home)).map_err(cannot)?,
    };
    let handler = manager.clone();
    let listening = tokio::spawn(control::listen(listener, move |op, p| {
        let manager = handler.clone();
        async move { manager.handle(&op, p).await }
    }));
    ready(&how);
    let watching = async {
        loop {
            manager.look_at_all().await;
            let _ = tokio::time::timeout(INTERVAL, manager.look.notified()).await;
        }
    };
    tokio::select! { () = watching => {}, () = shutdown => {} }
    listening.abort();
    if own {
        let _ = std::fs::remove_file(socket(home));
    }
    Ok(())
}

impl Manager {
    fn registry(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.registry.lock().expect("no panic while held")
    }

    fn turn(&self, instance: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut turns = self.turns.lock().expect("no panic while held");
        turns.entry(instance.to_string()).or_default().clone()
    }

    fn find(&self, instance: &str) -> std::result::Result<Record, Refusal> {
        match storage(self.registry().find(instance))? {
            Some(record) => Ok(record),
            None => refuse("NOT_FOUND", format!("there is no instance {instance:?}")),
        }
    }

    // ----- watching -----

    async fn look_at_all(self: &Arc<Self>) {
        let Ok(records) = self.registry().list() else { return };
        let mut looking = JoinSet::new();
        for record in records {
            let manager = self.clone();
            looking.spawn(async move {
                let turn = manager.turn(&record.iid);
                // Whoever has the turn looks again when it is done.
                let Ok(_turn) = turn.try_lock() else { return };
                manager.look_at(&record.iid).await;
            });
        }
        while looking.join_next().await.is_some() {}
    }

    /// Observes one instance and takes the next step towards the intent. The
    /// caller has the turn.
    async fn look_at(self: &Arc<Self>, iid: &str) {
        for _ in 0..3 {
            let Ok(Some(record)) = self.registry().find(iid) else { return };
            let seen = self.observe(&record).await;
            self.note(&record, seen.clone());
            match self.act(&record, seen).await {
                Ok(true) => {}
                Ok(false) => return,
                Err(e) => {
                    let _ = self.registry().event(&record.name, "error", &e.message.into());
                    return;
                }
            }
        }
    }

    fn note(&self, record: &Record, seen: Observed) {
        let mut observed = self.observed.lock().expect("no panic while held");
        let before = observed.insert(record.iid.clone(), (seen.clone(), Instant::now()));
        if let Observed::Unresolved { reason } = &seen
            && before.is_none_or(|(b, _)| b != seen)
        {
            let _ = self.registry().event(&record.name, "unresolved", &reason.as_str().into());
        }
    }

    async fn observe(&self, record: &Record) -> Observed {
        let unresolved = |reason: String| Observed::Unresolved { reason };
        let nonce = new_id("n");
        let socket = client::worker_socket(&record.root);
        let probe = client::call(&socket, "probe", json!({"nonce": nonce}), PROBE_TIMEOUT).await;
        if let Ok(answer) = probe {
            if answer["nonce"] != nonce.as_str() || answer["iid"] != record.iid.as_str() {
                return unresolved("another instance answers at this place".into());
            }
            let number = |k: &str| answer[k].as_u64().unwrap_or_default();
            let epoch = answer["epoch"].as_str().unwrap_or_default().to_string();
            let mut runs = self.runs.lock().expect("no panic while held");
            if let Some(run) = runs.get_mut(&record.iid) {
                run.since = Instant::now();
                run.answered = true;
            }
            return Observed::Running {
                managed: record.epoch.as_ref() == Some(&epoch),
                epoch,
                pid: number("pid"),
                ready: answer["ready"] == true,
                stopping: answer["stopping"] == true,
                cfg: number("cfg"),
                rev: number("rev"),
            };
        }
        if let Some(seen) = self.observe_processes(record) {
            return seen;
        }
        match instance::is_free(&record.root) {
            Ok(true) => match instance::read_identity(&record.root) {
                Ok(identity) if identity.iid == record.iid => Observed::Stopped,
                Ok(_) => unresolved("the directory contains another instance".into()),
                Err(e) => unresolved(e.0),
            },
            Ok(false) => unresolved("the directory is in use, but nobody answers".into()),
            Err(e) => unresolved(e.0),
        }
    }

    /// What can be said of an instance that does not answer, if some of its
    /// processes exist.
    fn observe_processes(&self, record: &Record) -> Option<Observed> {
        let in_service = match &self.starter {
            Starter::Systemd(services) => services.has_processes(&record.iid),
            Starter::Processes => false,
        };
        let mut runs = self.runs.lock().expect("no panic while held");
        let child = runs.get_mut(&record.iid).and_then(|run| run.process.as_mut());
        let is_child = child.is_some_and(|p| matches!(p.try_wait(), Ok(None)));
        if !in_service && !is_child {
            runs.remove(&record.iid);
            return None;
        }
        // Unknown to this manager: an earlier one started it a moment ago.
        let run = runs.entry(record.iid.clone()).or_insert_with(|| Run {
            epoch: record.epoch.clone().unwrap_or_default(),
            since: Instant::now(),
            answered: false,
            process: None,
        });
        let epoch = run.epoch.clone();
        Some(match (run.since.elapsed() < START_TIMEOUT, run.answered) {
            (true, false) => Observed::Starting { epoch },
            (true, true) => Observed::Ending { epoch },
            (false, _) => {
                Observed::Unresolved { reason: "its processes exist, but do not answer".into() }
            }
        })
    }

    /// Returns whether the instance should be looked at again at once.
    async fn act(
        self: &Arc<Self>,
        record: &Record,
        seen: Observed,
    ) -> std::result::Result<bool, Refusal> {
        match seen {
            Observed::Running { epoch, managed: true, stopping: false, .. }
                if !record.up || record.ending.as_ref() == Some(&epoch) =>
            {
                let p = json!({"op": format!("stop-{epoch}"), "epoch": epoch, "args": {}});
                let socket = client::worker_socket(&record.root);
                let _ = client::call(&socket, "stop", p, WORKER_TIMEOUT).await;
                Ok(false)
            }
            Observed::Stopped if record.epoch.is_some() => {
                storage(self.registry().ended(record))?;
                Ok(true)
            }
            Observed::Stopped if record.up && record.blocked.is_none() => {
                let wait = Registry::next_start(record).saturating_sub(registry::uptime_ms());
                if wait > 0 {
                    let manager = self.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(wait)).await;
                        manager.look.notify_one();
                    });
                    return Ok(false);
                }
                self.launch(record).await?;
                Ok(false)
            }
            _ => Ok(false),
        }
    }

    /// Puts the deployment where the worker reads it, at the start and whenever
    /// its configuration changes.
    fn write_deployment(&self, record: &Record) -> std::result::Result<PathBuf, Refusal> {
        let file = self.home.join("manager/deployments").join(format!("{}.json", record.iid));
        let text = match &record.deployment {
            Value::Null => serde_json::to_string(&Deployment::default()).expect("serializes"),
            deployment => deployment.to_string(),
        };
        let new = file.with_extension("new");
        std::fs::write(&new, text)
            .and_then(|()| std::fs::rename(&new, &file))
            .or_else(|e| refuse("FAILED", format!("{}: {e}", file.display())))?;
        Ok(file)
    }

    async fn launch(self: &Arc<Self>, record: &Record) -> std::result::Result<(), Refusal> {
        if let Starter::Systemd(services) = &self.starter
            && !host(services.is_free(&record.iid).await)?
        {
            return refuse("NOT_NOW", "systemd still knows the last run");
        }
        let epoch = new_id("e");
        storage(self.registry().reserve(record, &epoch))?;
        let mut command = std::process::Command::new(&self.program);
        command.arg("--home").arg(&self.home).arg("run").arg(&record.root);
        command.args(["--quiet", "--epoch", &epoch]).arg("--manager").arg(socket(&self.home));
        command.arg("--deploy").arg(self.write_deployment(record)?);
        if self.unconfined {
            command.arg("--unconfined");
        }
        let log = record.root.join("state/logs/worker.log");
        let open = |truncate: bool| {
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .append(!truncate)
                .truncate(truncate)
                .mode(0o600)
                .open(&log)
        };
        let large = std::fs::metadata(&log).is_ok_and(|m| m.len() > 1 << 20);
        let failed = |e: std::io::Error| Refusal { code: "FAILED", message: e.to_string() };
        let output = open(large).map_err(failed)?;
        let process = match &self.starter {
            Starter::Systemd(services) => {
                command.arg("--delegated");
                host(services.start(&record.iid, &command, &log).await)?;
                None
            }
            Starter::Processes => {
                let errors = output.try_clone().map_err(failed)?;
                command.stdin(Stdio::null()).stdout(output).stderr(errors);
                // Its own process group: Ctrl+C for the manager does not reach it.
                command.process_group(0);
                let mut command = tokio::process::Command::from(command);
                Some(command.kill_on_drop(false).spawn().map_err(failed)?)
            }
        };
        let run = Run { epoch: epoch.clone(), since: Instant::now(), answered: false, process };
        self.runs.lock().expect("no panic while held").insert(record.iid.clone(), run);
        self.note(record, Observed::Starting { epoch });
        // Look again soon, to see it become ready or fail.
        let manager = self.clone();
        tokio::spawn(async move {
            for _ in 0..20 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                manager.look.notify_one();
            }
        });
        Ok(())
    }

    // ----- requests -----

    async fn handle(self: &Arc<Self>, op: &str, p: Value) -> Answer {
        match op {
            "ping" => Ok(json!({"pid": std::process::id(), "control": 1})),
            "list" => {
                parse::<NoArguments>(p)?;
                let records = storage(self.registry().list())?;
                Ok(
                    json!({"instances": records.iter().map(|r| self.describe(r)).collect::<Vec<_>>()}),
                )
            }
            "status" => {
                let record = self.find(&parse::<Named>(p)?.instance)?;
                // A fresh look, unless a long operation has the turn.
                let turn = self.turn(&record.iid);
                if let Ok(_turn) = tokio::time::timeout(PROBE_TIMEOUT, turn.lock()).await {
                    self.look_at(&record.iid).await;
                }
                let record = self.find(&record.iid)?;
                let mut status = self.describe(&record);
                let socket = client::worker_socket(&record.root);
                let worker = client::call(&socket, "status", json!({}), PROBE_TIMEOUT).await;
                status["worker"] = worker.unwrap_or_default();
                Ok(status)
            }
            "events" => {
                let q: Events = parse(p)?;
                let events = storage(self.registry().events(q.after, 1000))?;
                Ok(json!({"events": events}))
            }
            "log" => {
                let q: Log = parse(p)?;
                let record = self.find(&q.instance)?;
                let p = json!({"module": q.module, "lines": q.lines});
                self.ask_worker(&record, "log", p).await
            }
            "operation" => self.operation(&parse::<OperationId>(p)?.op).await,
            "claim" => {
                let c: Claim = parse(p)?;
                let record = self.find(&c.iid)?;
                if record.up && record.epoch.as_ref() == Some(&c.epoch) {
                    return Ok(json!({}));
                }
                refuse("OLD_RUN", "this run was cancelled or replaced")
            }
            "plan" => self.plan(parse(p)?).await,
            "create" | "register" | "forget" | "deploy" | "start" | "stop" | "restart"
            | "apply" | "pause" | "resume" | "refill" | "restart-module" | "quarantine-module" => {
                self.change(op, p).await
            }
            _ => refuse("UNSUPPORTED", format!("unknown operation {op:?}")),
        }
    }

    fn describe(&self, record: &Record) -> Value {
        let observed = self.observed.lock().expect("no panic while held");
        let seen = observed.get(&record.iid);
        json!({
            "name": record.name, "iid": record.iid, "root": record.root, "seq": record.seq,
            "wanted": if record.up { "running" } else { "stopped" },
            "blocked": record.blocked, "deployment": record.deployment,
            "observed": seen.map(|(o, _)| o),
            "observedMsAgo": seen.map(|(_, at)| at.elapsed().as_millis() as u64),
        })
    }

    /// Calls the worker of a running instance.
    async fn ask_worker(&self, record: &Record, op: &str, p: Value) -> Answer {
        self.ask_worker_for(record, op, p, WORKER_TIMEOUT).await
    }

    async fn ask_worker_for(
        &self,
        record: &Record,
        op: &str,
        p: Value,
        patience: Duration,
    ) -> Answer {
        let socket = client::worker_socket(&record.root);
        client::call(&socket, op, p, patience).await.or_else(|e| match e {
            CallError::Refused { code, message } => {
                refuse("REFUSED", format!("the instance answered {code}: {message}"))
            }
            CallError::Unreachable(_) => {
                refuse("NOT_RUNNING", format!("instance {} is not running", record.name))
            }
            CallError::Unknown(m) => refuse("UNKNOWN", m),
        })
    }

    /// The stored result, or what can be found out about it now.
    async fn operation(&self, id: &str) -> Answer {
        let Some(stored) = storage(self.registry().operation(id))? else {
            return refuse("NOT_FOUND", "this operation was not accepted, or long ago");
        };
        let mut state = stored.state.clone();
        let mut result = stored.result.clone();
        let instance = stored.request["instance"].as_str().unwrap_or_default();
        let record = storage(self.registry().find(instance))?;
        if state == "unknown"
            && let Some(record) = &record
        {
            let found = self.ask_worker(record, "operation", json!({"op": id})).await;
            if let Ok(found) = found
                && found["found"] == true
            {
                state = "applied".into();
                result = found["result"].clone();
                storage(self.registry().conclude(id, &state, &result))?;
            }
        }
        let command = stored.request["cmd"].as_str().unwrap_or_default();
        if let (true, Some(record)) = (matches!(command, "start" | "stop" | "restart"), &record) {
            // Whether the intent has come true can only be seen.
            let observed = self.observed.lock().expect("no panic while held");
            let seen = observed.get(&record.iid).map(|(o, _)| o.clone());
            state = match seen {
                _ if result["seq"] != record.seq => "superseded",
                _ if record.blocked.is_some() => "blocked",
                Some(Observed::Stopped) if !record.up => "applied",
                Some(Observed::Running { ready: true, managed: true, epoch, .. })
                    if record.up && record.ending != Some(epoch.clone()) =>
                {
                    "applied"
                }
                _ => "applying",
            }
            .into();
        }
        Ok(json!({"op": id, "state": state, "result": result, "request": stored.request}))
    }

    async fn change(self: &Arc<Self>, command: &str, p: Value) -> Answer {
        let asked: Changing = parse(p)?;
        if asked.op.is_empty() || asked.op.len() > 100 {
            return refuse("BAD_FIELDS", "\"op\" must have 1 to 100 characters");
        }
        let request = json!({"cmd": command, "instance": asked.instance, "args": asked.args});
        let known = storage(self.registry().operation(&asked.op))?;
        if let Some(known) = known {
            if known.request != request {
                return refuse("OP_CONFLICT", "this operation id was used for another request");
            }
            return self.operation(&asked.op).await;
        }
        let is_new = matches!(command, "create" | "register");
        let key = if is_new { asked.instance.clone() } else { self.find(&asked.instance)?.iid };
        let turn = self.turn(&key);
        let _turn = turn.lock().await;
        let record = if is_new { None } else { Some(self.find(&key)?) };
        if let (Some(seq), Some(record)) = (asked.seq, &record)
            && seq != record.seq
        {
            return refuse("STALE", format!("the instance is at seq {}, not {seq}", record.seq));
        }
        storage(self.registry().accept(&asked.op, &request))?;
        let outcome = match (&record, command) {
            (None, "create") => self.create(&asked.instance, parse(asked.args)?),
            (None, _) => self.register(&asked.instance, parse(asked.args)?),
            (Some(record), _) => self.change_one(record, command, &asked.op, asked.args).await,
        };
        let (state, result) = match &outcome {
            Ok(result) => ("applied", result.clone()),
            Err(r) if r.code == "UNKNOWN" => ("unknown", Value::Null),
            Err(r) => ("rejected", json!({"code": r.code, "message": r.message})),
        };
        storage(self.registry().conclude(&asked.op, state, &result))?;
        if let (Some(record), "start" | "stop" | "restart") = (&record, command) {
            self.look_at(&record.iid).await;
        }
        outcome?;
        self.operation(&asked.op).await
    }

    async fn change_one(&self, record: &Record, command: &str, id: &str, args: Value) -> Answer {
        match command {
            "start" | "stop" | "restart" => {
                parse::<NoArguments>(args)?;
                let seq = storage(self.registry().intend(
                    &record.iid,
                    command != "stop",
                    command == "restart",
                ))?;
                storage(self.registry().event(&record.name, command, &id.into()))?;
                Ok(json!({"seq": seq}))
            }
            "forget" => {
                parse::<NoArguments>(args)?;
                if record.up || self.observe(record).await != Observed::Stopped {
                    return refuse("NEEDS_STOP", "stop the instance first");
                }
                storage(self.registry().remove(record))?;
                Ok(json!({"root": record.root}))
            }
            "deploy" => {
                let d: Deploy = parse(args)?;
                self.check_deployment(&d.deployment)?;
                storage(self.registry().set_deployment(&record.iid, &d.deployment))?;
                Ok(json!({"effective": "at the next start"}))
            }
            "apply" => self.apply(record, id, parse(args)?).await,
            _ => {
                let Observed::Running { epoch, .. } = self.observe(record).await else {
                    return refuse("NOT_RUNNING", format!("{} is not running", record.name));
                };
                let p = json!({"op": id, "epoch": epoch, "args": args});
                self.ask_worker(record, command, p).await
            }
        }
    }

    fn library(&self) -> std::result::Result<Library, Refusal> {
        host(Library::open(&self.home.join("packages")).map_err(Into::into))
    }

    fn check_deployment(&self, deployment: &Value) -> std::result::Result<(), Refusal> {
        if !deployment.is_null() {
            parse::<Deployment>(deployment.clone())?;
        }
        Ok(())
    }

    fn create(&self, name: &str, args: Create) -> Answer {
        self.check_name(name)?;
        self.check_deployment(&args.deployment)?;
        let template: Template = parse(args.template)?;
        let root = self.home.join("manager/instances").join(name);
        let created = host(instance::init(&root, &template, &self.library()?))?;
        let iid = created["iid"].as_str().expect("set by init");
        storage(self.registry().add(iid, name, &root, &args.deployment))?;
        Ok(json!({"iid": iid, "root": root}))
    }

    fn register(&self, name: &str, args: Register) -> Answer {
        self.check_name(name)?;
        self.check_deployment(&args.deployment)?;
        let root = args
            .root
            .canonicalize()
            .or_else(|e| refuse("REFUSED", format!("{}: {e}", args.root.display())))?;
        let identity = host(instance::read_identity(&root))?;
        if storage(self.registry().find(&identity.iid))?.is_some() {
            return refuse("REFUSED", "this instance is already registered");
        }
        storage(self.registry().add(&identity.iid, name, &root, &args.deployment))?;
        Ok(json!({"iid": identity.iid, "root": root}))
    }

    fn check_name(&self, name: &str) -> std::result::Result<(), Refusal> {
        // Must also be usable as a directory name, and not look like an iid.
        let plain = name.len() <= 63
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            && name.starts_with(|c: char| c.is_ascii_alphanumeric());
        if !plain {
            let text =
                "a name has 1 to 63 letters, digits, '-' or '_' and starts with a letter or digit";
            return refuse("BAD_FIELDS", text);
        }
        if storage(self.registry().find(name))?.is_some() {
            return refuse("REFUSED", format!("the name {name:?} is in use"));
        }
        Ok(())
    }

    async fn plan(&self, asked: MakePlan) -> Answer {
        let record = self.find(&asked.instance)?;
        let turn = self.turn(&record.iid);
        let _turn = turn.lock().await;
        let template: Template = parse(asked.template.clone())?;
        let proposal = match self.observe(&record).await {
            Observed::Running { cfg, .. } => {
                let p = json!({"base": cfg, "template": asked.template});
                self.ask_worker(&record, "plan", p).await?
            }
            Observed::Stopped => {
                let library = self.library()?;
                let opened = host(Instance::open(&record.root))?;
                let store = host(opened.store())?;
                let proposal = host(instance::propose(&store, &template, &library))?;
                serde_json::to_value(&proposal).expect("serializes")
            }
            other => return refuse("NOT_NOW", format!("the instance is {other:?}")),
        };
        let id = new_id("p");
        let base = proposal["base"].as_u64().unwrap_or_default();
        let plan = StoredPlan { iid: record.iid.clone(), base, template: asked.template };
        storage(self.registry().add_plan(&id, &plan))?;
        Ok(json!({"plan": id, "seq": record.seq, "proposal": proposal}))
    }

    async fn apply(&self, record: &Record, id: &str, asked: ApplyPlan) -> Answer {
        let plan = match storage(self.registry().plan(&asked.plan))? {
            Some(plan) if plan.iid == record.iid => plan,
            _ => return refuse("NOT_FOUND", "there is no such plan, or it has expired"),
        };
        match self.observe(record).await {
            Observed::Running { epoch, .. } => {
                self.write_deployment(record)?;
                let args = json!({
                    "base": plan.base, "template": plan.template, "discard": asked.discard,
                    "connections": asked.connections, "within": asked.within,
                });
                let p = json!({"op": id, "epoch": epoch, "args": args});
                // Longer than the worker takes at most, so that the answer is
                // known in all but unusual cases.
                let patience = Duration::from_secs(asked.within.unwrap_or(10).min(600) + 30);
                self.ask_worker_for(record, "configure", p, patience).await
            }
            Observed::Stopped => {
                let library = self.library()?;
                let template: Template = parse(plan.template)?;
                let opened = host(Instance::open(&record.root))?;
                host(instance::apply(
                    &opened,
                    &template,
                    &library,
                    instance::Consent {
                        base: plan.base,
                        connections: asked.connections,
                        discard: asked.discard,
                    },
                    None,
                ))
            }
            other => refuse("NOT_NOW", format!("the instance is {other:?}")),
        }
    }
}
