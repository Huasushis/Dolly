//! Keeps the process of one module running.

use crate::engine::{Handle, Seat};
use crate::forward::Reach;
use crate::logs::ModuleLog;
use crate::process::{self, Launch, Method, Remains, Running};
use crate::resources::{MEASURE_EVERY, Usage, usage};
use crate::session::{self, End, Peer};
use dolly_config::deploy::Grants;
use dolly_config::manifest::Start;
use dolly_config::{Installed, ResolvedModule};
use dolly_wire::start::{Connected, StartConfig};
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio::time::{sleep, timeout};

/// A module that fails this often within [`FAILURE_WINDOW`] is not restarted.
const MAX_FAILURES: usize = 3;
const FAILURE_WINDOW: Duration = Duration::from_secs(60);
const FIRST_BACKOFF: Duration = Duration::from_millis(250);
const LONGEST_BACKOFF: Duration = Duration::from_secs(8);
/// Time to finish after being told to stop, before the process is ended.
pub const STOP_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    Starting,
    /// Connected and introduced.
    Ready,
    /// An on-demand module without work. No process exists.
    Asleep,
    /// Waiting before the next attempt after a failure.
    Backoff,
    /// Failed too often, or isolated by an operator. Needs `restart-module`.
    Quarantined,
    /// Ended by itself with `bye`.
    Finished,
    Stopped,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModuleStatus {
    pub phase: Phase,
    pub generation: u64,
    pub pid: Option<u32>,
    /// Failures within the current window.
    pub failures: usize,
    pub last_error: Option<String>,
}

#[derive(Debug)]
pub enum Directive {
    /// End the current process, if any, and start a new one.
    Restart,
    /// End the current process and keep the module stopped.
    Quarantine,
    /// Use other parameters from the next process on.
    Configure(Box<ResolvedModule>, u64),
}

/// What the rest of the worker sees of a supervisor.
pub struct Supervised {
    pub status: Arc<Mutex<ModuleStatus>>,
    pub directives: mpsc::UnboundedSender<Directive>,
    pub log: Arc<ModuleLog>,
    pub on_demand: bool,
    pub seat: Arc<Seat>,
    /// Connections to each service, by role.
    pub reach: Services,
}

pub type Services = BTreeMap<String, Arc<Mutex<Reach>>>;

impl Supervised {
    /// What the current processes of the module use.
    pub fn usage(&self) -> Usage {
        let pid = self.status.lock().expect("no panic while held").pid;
        pid.map(|p| usage(p as i32)).unwrap_or_default()
    }

    /// Whether this module will do nothing until something else happens.
    pub fn is_quiet(&self) -> bool {
        match self.status.lock().expect("no panic while held").phase {
            Phase::Finished | Phase::Quarantined | Phase::Stopped => true,
            Phase::Asleep => self.seat.view.borrow().ready.is_empty(),
            Phase::Ready => self.seat.is_waiting(),
            Phase::Starting | Phase::Backoff => false,
        }
    }
}

pub struct Supervisor {
    pub engine: Handle,
    pub name: String,
    pub mid: String,
    pub package: Installed,
    pub module: ResolvedModule,
    pub cfg: u64,
    pub run: String,
    pub method: Method,
    pub grants: Grants,
    pub listeners: BTreeMap<String, Arc<TcpListener>>,
    pub reach: Services,
    pub connected: Connected,
    pub data: PathBuf,
    pub cache: PathBuf,
    pub log: Arc<ModuleLog>,
    pub status: Arc<Mutex<ModuleStatus>>,
    pub directives: mpsc::UnboundedReceiver<Directive>,
    pub stop: watch::Receiver<bool>,
    /// Processes that were killed and had not ended. As long as there are any,
    /// no new process may use the data of this module.
    pub remains: Vec<Remains>,
}

/// How one process ended.
enum Exit {
    Finished,
    Failed(String),
    /// Because of a directive or because the worker stops.
    Asked(Intent),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Intent {
    Restart,
    Quarantine,
    Stop,
}

impl Supervisor {
    fn enter(&self, phase: Phase, change: impl FnOnce(&mut ModuleStatus)) {
        let mut status = self.status.lock().expect("no panic while held");
        status.phase = phase;
        change(&mut status);
        drop(status);
        self.engine.progress.notify_waiters();
    }

    fn on_demand(&self) -> bool {
        self.package.manifest.run.start == Start::OnDemand
    }

    pub async fn run(mut self) {
        let mut failures: VecDeque<Instant> = VecDeque::new();
        while !*self.stop.borrow() {
            if self.on_demand() && !self.wait_for_input().await {
                continue;
            }
            let exit = self.run_once().await;
            let left = process::end_orphans().await;
            if !left.is_empty() {
                self.log.host(&format!("processes {left:?} could not be ended"));
            }
            match exit {
                Exit::Finished if self.on_demand() => {}
                Exit::Finished => {
                    self.log.host("finished");
                    self.enter(Phase::Finished, |s| s.pid = None);
                    self.idle_until_restart().await;
                    failures.clear();
                }
                Exit::Asked(Intent::Quarantine) => {
                    self.isolate().await;
                    failures.clear();
                }
                Exit::Asked(Intent::Restart) => failures.clear(),
                Exit::Asked(Intent::Stop) => break,
                Exit::Failed(reason) => {
                    self.log.host(&format!("failed: {reason}"));
                    let now = Instant::now();
                    failures.retain(|t| now.duration_since(*t) < FAILURE_WINDOW);
                    failures.push_back(now);
                    let count = failures.len();
                    let note = move |s: &mut ModuleStatus| {
                        s.pid = None;
                        s.failures = count;
                        s.last_error = Some(reason);
                    };
                    if count >= MAX_FAILURES {
                        self.enter(Phase::Quarantined, note);
                        self.log.host(&format!("quarantined after {count} failures"));
                        self.idle_until_restart().await;
                        failures.clear();
                    } else {
                        self.enter(Phase::Backoff, note);
                        if self.back_off(count).await {
                            failures.clear();
                        }
                    }
                }
            }
        }
        self.enter(Phase::Stopped, |s| s.pid = None);
    }

    /// The next stop or directive. Changed parameters are stored on the way.
    /// Nothing is lost if this is dropped before it returns.
    async fn asked(&mut self) -> Intent {
        loop {
            tokio::select! {
                _ = self.stop.wait_for(|s| *s) => return Intent::Stop,
                Some(directive) = self.directives.recv() => match directive {
                    Directive::Restart => return Intent::Restart,
                    Directive::Quarantine => return Intent::Quarantine,
                    Directive::Configure(module, cfg) => {
                        self.module = *module;
                        self.cfg = cfg;
                    }
                }
            }
        }
    }

    /// Returns `true` when an input has a waiting message.
    async fn wait_for_input(&mut self) -> bool {
        self.enter(Phase::Asleep, |s| s.pid = None);
        let mut view = self.engine.seat(&self.name).view.subscribe();
        let asked = tokio::select! {
            r = view.wait_for(|v| !v.ready.is_empty()) => return r.is_ok(),
            asked = self.asked() => asked,
        };
        if asked == Intent::Quarantine {
            self.isolate().await;
        }
        false
    }

    async fn isolate(&mut self) {
        self.log.host("quarantined by an operator");
        self.enter(Phase::Quarantined, |s| s.pid = None);
        self.idle_until_restart().await;
    }

    async fn idle_until_restart(&mut self) {
        while self.asked().await == Intent::Quarantine {
            self.enter(Phase::Quarantined, |_| ());
        }
        self.status.lock().expect("no panic while held").failures = 0;
    }

    /// Waits longer after each failure. The variation keeps modules that
    /// failed together from coming back at the same moment. Returns whether
    /// an operator intervened.
    async fn back_off(&mut self, count: usize) -> bool {
        let base = FIRST_BACKOFF.saturating_mul(1 << (count - 1).min(5)).min(LONGEST_BACKOFF);
        let mut random = [0u8; 1];
        let _ = getrandom::fill(&mut random);
        let pause = base.mul_f64(0.9 + 0.2 * f64::from(random[0]) / 255.0);
        let asked = tokio::select! {
            () = sleep(pause) => return false,
            asked = self.asked() => asked,
        };
        if asked == Intent::Quarantine {
            self.isolate().await;
        }
        true
    }

    async fn run_once(&mut self) -> Exit {
        self.remains.retain(|r| !r.is_gone());
        if !self.remains.is_empty() {
            return Exit::Failed("processes of this module could not be ended".into());
        }
        let name = self.name.clone();
        // First, so that nobody sees the new generation with the old phase.
        self.enter(Phase::Starting, |s| s.pid = None);
        // Persisted before the process exists, so that no two processes can
        // ever hold the same generation.
        let generation = match self.engine.call(move |e| e.start_generation(&name)).await {
            Ok(Ok(generation)) => generation,
            Ok(Err(e)) => return Exit::Failed(e.to_string()),
            Err(_) => return Exit::Asked(Intent::Stop),
        };
        self.engine.seat(&self.name).update(|v| v.stopping = false);
        self.enter(Phase::Starting, |s| s.generation = generation);
        let config = StartConfig {
            format: 1,
            module: self.name.clone(),
            mid: self.mid.clone(),
            package: self.module.package.clone(),
            release: self.module.release.clone(),
            state_format: self.module.state_format,
            cfg: self.cfg,
            start: if self.on_demand() { "on-demand" } else { "resident" }.into(),
            connected: self.connected.clone(),
            run: self.run.clone(),
            values: self.module.values.clone(),
            services: BTreeMap::new(),
            folders: BTreeMap::new(),
            secrets: BTreeMap::new(),
            listeners: BTreeMap::new(),
        };
        let launch = Launch {
            method: &self.method,
            package: &self.package,
            config,
            grants: &self.grants,
            listeners: &self.listeners,
            reach: &self.reach,
            data: &self.data,
            cache: &self.cache,
        };
        let mut running = match process::spawn(launch).await {
            Ok(running) => running,
            Err(e) => return Exit::Failed(e.to_string()),
        };
        let pid = running.child.id().unwrap_or_default();
        self.log.host(&format!("generation {generation} started as process {pid}"));
        self.enter(Phase::Starting, |s| s.pid = Some(pid));
        let exit = self.accompany(&mut running, generation).await;
        // Everything is gone, or killed here if anything above returned early.
        let verdict = running.watch.verdict();
        self.remains = running.end().await;
        match (exit, verdict) {
            (Exit::Failed(_), Some(limit)) => Exit::Failed(limit),
            (exit, _) => exit,
        }
    }

    /// Serves the connection and watches the process until both have ended.
    async fn accompany(&mut self, running: &mut Running, generation: u64) -> Exit {
        let child = &mut running.child;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Exit::Failed("the process has no pipes".into());
        };
        let log = self.log.clone();
        let following = tokio::spawn(async move { log.follow(stderr).await });

        let (cut, cut_off) = watch::channel(false);
        let events = Arc::new(Mutex::new(false));
        let session = {
            let (events, status) = (events.clone(), self.status.clone());
            let (host, engine) = (self.engine.clone(), self.engine.clone());
            let peer = Peer {
                module: self.name.clone(),
                generation,
                ports: self.package.manifest.ports.clone(),
            };
            tokio::spawn(async move {
                let greeted = move |negotiated: bool| {
                    *events.lock().expect("no panic while held") = negotiated;
                    let mut s = status.lock().expect("no panic while held");
                    s.phase = Phase::Ready;
                    s.last_error = None;
                    drop(s);
                    engine.progress.notify_waiters();
                };
                session::serve(host, peer, stdout, stdin, cut_off, greeted).await
            })
        };
        tokio::pin!(session);

        let mut intent: Option<Intent> = None;
        let mut end: Option<End> = None;
        let mut status: Option<ExitStatus> = None;
        // When this passes, the process is ended by force.
        let deadline = sleep(Duration::from_secs(u32::MAX.into()));
        tokio::pin!(deadline);
        let mut terminated = false;
        let mut measure = tokio::time::interval(MEASURE_EVERY);
        measure.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        while end.is_none() || status.is_none() {
            let mut asked = None;
            tokio::select! {
                e = &mut session, if end.is_none() => {
                    let e = e.unwrap_or_else(|e| End::Failed(e.to_string()));
                    // `bye` allows an orderly exit, a broken connection does not.
                    let grace = match e {
                        End::Bye => STOP_GRACE,
                        End::Closed => Duration::from_secs(1),
                        End::Failed(_) | End::Stopped => Duration::ZERO,
                    };
                    terminated = !matches!(e, End::Bye);
                    deadline.as_mut().reset(tokio::time::Instant::now() + grace);
                    end = Some(e);
                }
                s = running.child.wait(), if status.is_none() => {
                    status = s.ok();
                    if status.is_none() {
                        return Exit::Failed("the process cannot be observed".into());
                    }
                    // Something else may still hold the pipe open.
                    deadline.as_mut().reset(tokio::time::Instant::now() + Duration::from_millis(500));
                }
                _ = &mut deadline => {
                    if status.is_some() {
                        let _ = cut.send(true);
                        deadline.as_mut().reset(tokio::time::Instant::now() + STOP_GRACE);
                    } else if terminated {
                        let _ = running.child.start_kill();
                        let _ = cut.send(true);
                        deadline.as_mut().reset(tokio::time::Instant::now() + STOP_GRACE);
                    } else {
                        terminated = true;
                        let _ = cut.send(true);
                        running.terminate();
                        deadline.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(1));
                    }
                }
                _ = measure.tick(), if running.watch.is_needed() && end.is_none() => {
                    if let Some(limit) = running.watch.exceeded() {
                        return Exit::Failed(limit);
                    }
                }
                a = self.asked(), if intent.is_none() => asked = Some(a),
            }
            if let Some(asked) = asked {
                intent = Some(asked);
                if end.is_none() && status.is_none() {
                    self.engine.seat(&self.name).update(|v| v.stopping = true);
                    // A module that cannot be told is asked with a signal.
                    let told = *events.lock().expect("no panic while held");
                    let grace = if told { STOP_GRACE } else { Duration::ZERO };
                    deadline.as_mut().reset(tokio::time::Instant::now() + grace);
                }
            }
        }
        let _ = timeout(Duration::from_millis(500), following).await;
        let status = status.expect("the loop waits for it");
        match (intent, end.expect("the loop waits for it")) {
            (Some(intent), _) => Exit::Asked(intent),
            (None, End::Bye) if status.success() => Exit::Finished,
            (None, End::Bye) => Exit::Failed(format!("ended with {status}")),
            (None, End::Closed | End::Stopped) => {
                Exit::Failed(format!("ended without saying goodbye, {status}"))
            }
            (None, End::Failed(reason)) => Exit::Failed(reason),
        }
    }
}
