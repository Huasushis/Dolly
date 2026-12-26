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

mod changes;
mod measures;
pub mod operations;
mod registry;
mod requests;
mod services;
mod settings;
mod web;

pub use registry::{Event, Record};

use changes::Changes;
use dolly_config::Deployment;
use dolly_host::client;
use dolly_host::control::{self, Refusal, refuse};
use dolly_host::instance;
use dolly_host::{HostError, Result, new_id};
use operations::{Operator, Right};
use registry::Registry;
use rustix::fs::{FlockOperation, Mode, OFlags};
use serde::Serialize;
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
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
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
        /// Modules that somebody should look at.
        attention: Vec<String>,
    },
    Unresolved {
        reason: String,
    },
}

impl Observed {
    /// For somebody who has to wait or look for the reason.
    fn describe(&self) -> String {
        match self {
            Observed::Stopped => "the instance is stopped".into(),
            Observed::Starting { .. } => "the instance is starting".into(),
            Observed::Ending { .. } => "the instance is ending".into(),
            Observed::Running { .. } => "the instance is running".into(),
            Observed::Unresolved { reason } => format!("the instance is unresolved: {reason}"),
        }
    }
}

struct Seen {
    state: Observed,
    /// When it became so, in seconds since 1970. Changes of details, such as
    /// the configuration, do not count.
    since: u64,
    looked: Instant,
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
    observed: Mutex<BTreeMap<String, Seen>>,
    runs: Mutex<BTreeMap<String, Run>>,
    starter: Starter,
    /// Workers run modules with all rights of the user.
    unconfined: bool,
    /// One operation at a time for each instance.
    turns: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Look at all instances now.
    look: Notify,
    changes: Changes,
    /// The web console, or the reason why there is none.
    web: std::result::Result<web::Web, String>,
    _lock: OwnedFd,
}

type Answer = std::result::Result<Value, Refusal>;

fn storage<T>(result: registry::Result<T>) -> std::result::Result<T, Refusal> {
    result.or_else(|e| refuse("FAILED", format!("the manager cannot store data: {e}")))
}

fn host<T>(result: Result<T>) -> std::result::Result<T, Refusal> {
    result.or_else(|e| refuse("REFUSED", e.0))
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
    let web = match &settings.web {
        None => Err(format!(
            "the web console is off; to switch it on, add \"web\": {{}} to {} and restart the \
             manager",
            home.join("manager.json").display()
        )),
        // Without the console, the instances still need somebody.
        Some(settings) => web::Web::open(settings).await.map_err(|e| {
            eprintln!("dolly: {e}");
            e.0
        }),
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
        changes: Changes::new(),
        web,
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
        async move {
            // The socket belongs to the user, and so does whoever connects.
            let owner = Operator { name: "local".into(), right: Right::Own };
            manager.handle(&owner, &op, p).await
        }
    }));
    let serving = tokio::spawn(web::serve(manager.clone()));
    ready(&how);
    let watching = async {
        loop {
            manager.look_at_all().await;
            let _ = tokio::time::timeout(INTERVAL, manager.look.notified()).await;
        }
    };
    tokio::select! { () = watching => {}, () = shutdown => {} }
    listening.abort();
    serving.abort();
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
        self.observe_and_act(iid).await;
        if let Ok(Some(record)) = self.registry().find(iid) {
            let mut now = self.describe(&record);
            now.as_object_mut().expect("an object").remove("observedMsAgo");
            self.changes.note(iid, now);
        }
    }

    async fn observe_and_act(self: &Arc<Self>, iid: &str) {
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

    fn note(&self, record: &Record, state: Observed) {
        let mut observed = self.observed.lock().expect("no panic while held");
        let before = observed.get(&record.iid);
        let is_same =
            |s: &&Seen| std::mem::discriminant(&s.state) == std::mem::discriminant(&state);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let since = before.filter(is_same).map_or(now, |s| s.since);
        if let Observed::Unresolved { reason } = &state
            && before.is_none_or(|s| s.state != state)
        {
            let _ = self.registry().event(&record.name, "unresolved", &reason.as_str().into());
        }
        observed.insert(record.iid.clone(), Seen { state, since, looked: Instant::now() });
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
                attention: serde_json::from_value(answer["attention"].clone()).unwrap_or_default(),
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
}
