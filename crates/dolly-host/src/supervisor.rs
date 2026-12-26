//! Keeps the process of one module running.

use crate::engine::{Handle, Seat, View};
use crate::forward::Reach;
use crate::grants::Prepared;
use crate::logs::ModuleLog;
use crate::process::{self, Launch, Method, Remains, Running};
use crate::resources::{MEASURE_EVERY, Usage, usage};
use crate::session::{self, End, Peer};
use dolly_config::manifest::Start;
use dolly_config::{Installed, ResolvedModule};
use dolly_wire::start::{Connected, StartConfig};
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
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
    /// There is no process, and there will be none until the worker says so.
    #[serde(skip)]
    pub suspended: bool,
    /// The supervisor received the operator's command for the intended generation.
    #[serde(skip)]
    pub(crate) directive_received: bool,
}

impl ModuleStatus {
    pub fn new(on_demand: bool) -> ModuleStatus {
        ModuleStatus {
            phase: if on_demand { Phase::Asleep } else { Phase::Starting },
            generation: 0,
            pid: None,
            failures: 0,
            last_error: None,
            suspended: false,
            directive_received: false,
        }
    }
}

/// Everything that a change of the configuration can change about a module.
/// Applies from the next process on.
pub struct Assignment {
    pub package: Installed,
    pub module: ResolvedModule,
    pub cfg: u64,
    /// Version of the connections.
    pub rev: u64,
    pub connected: Connected,
    pub given: Prepared,
}

impl Assignment {
    pub fn is_on_demand(&self) -> bool {
        self.package.manifest.run.start == Start::OnDemand
    }
}

pub enum Directive {
    /// End the current process, if any, and start a new one.
    Restart(u64),
    /// End the current process and keep the module stopped.
    Quarantine(u64),
    Assign(Box<Assignment>),
    /// End the current process and do not start another one.
    Suspend,
    /// The opposite of `Suspend`. A quarantined or finished module stays that
    /// way unless `revive` is set.
    Continue {
        revive: bool,
    },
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
    /// Ends a suspension, if there is one or one was asked for.
    pub fn resume(&self, revive: bool) {
        // Not only by the supervisor, later. Otherwise the next change could
        // take what is left of this suspension for its own.
        self.status.lock().expect("no panic while held").suspended = false;
        let _ = self.directives.send(Directive::Continue { revive });
    }

    /// What the current processes of the module use.
    pub fn usage(&self) -> Usage {
        let pid = self.status.lock().expect("no panic while held").pid;
        pid.map(|p| usage(p as i32)).unwrap_or_default()
    }

    /// Whether this module will do nothing until something else happens.
    pub fn is_quiet(&self) -> bool {
        match self.status.lock().expect("no panic while held").phase {
            Phase::Finished | Phase::Quarantined | Phase::Stopped => true,
            Phase::Asleep => !has_work(&self.seat.view.borrow()),
            Phase::Ready => self.seat.is_waiting(),
            Phase::Starting | Phase::Backoff => false,
        }
    }
}

/// Whether an on-demand module without a process needs one.
fn has_work(view: &View) -> bool {
    !view.ready.is_empty() || view.action.is_some()
}

pub struct Supervisor {
    pub engine: Handle,
    pub seat: Arc<Seat>,
    pub name: String,
    pub mid: String,
    pub assigned: Assignment,
    pub run: String,
    pub method: Method,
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
    Suspend,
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

    pub async fn run(mut self) {
        let mut failures: VecDeque<Instant> = VecDeque::new();
        while !self.is_over() {
            if self.assigned.is_on_demand() && !self.wait_for_input().await {
                continue;
            }
            let exit = self.run_once().await;
            let left = process::end_orphans().await;
            if !left.is_empty() {
                self.log.host(&format!("processes {left:?} could not be ended"));
            }
            match exit {
                Exit::Finished if self.assigned.is_on_demand() => {}
                Exit::Finished => {
                    self.log.host("finished");
                    self.idle_until_restart(Phase::Finished).await;
                    failures.clear();
                }
                Exit::Asked(Intent::Quarantine) => {
                    self.isolate().await;
                    failures.clear();
                }
                Exit::Asked(Intent::Restart) => failures.clear(),
                Exit::Asked(Intent::Suspend) => {
                    self.enter(Phase::Starting, |s| s.pid = None);
                    self.suspend().await;
                }
                Exit::Asked(Intent::Stop) => break,
                Exit::Failed(reason) => {
                    let reason = self.log.without_secrets(&reason);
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
                        self.idle_until_restart(Phase::Quarantined).await;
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

    /// Whether the worker stops, or has removed this module and dropped its end
    /// of the channel.
    fn is_over(&self) -> bool {
        *self.stop.borrow() || self.directives.is_closed()
    }

    /// The next stop or directive. Assignments are stored on the way.
    /// Nothing is lost if this is dropped before it returns.
    async fn asked(&mut self) -> Intent {
        loop {
            tokio::select! {
                _ = self.stop.wait_for(|s| *s) => return Intent::Stop,
                directive = self.directives.recv() => match directive {
                    None => return Intent::Stop,
                    Some(directive) => match directive {
                    Directive::Restart(generation) | Directive::Quarantine(generation) => {
                        // A crash can replace the process between accepting a
                        // command and reading it here.
                        if generation == self.seat.view.borrow().generation {
                            self.status.lock().expect("no panic while held").directive_received = true;
                            return if matches!(directive, Directive::Restart(_)) {
                                Intent::Restart
                            } else {
                                Intent::Quarantine
                            };
                        }
                    }
                    Directive::Suspend => return Intent::Suspend,
                    Directive::Assign(new) => self.assigned = *new,
                    Directive::Continue { .. } => {}
                    }
                }
            }
        }
    }

    /// Waits without a process until the worker has changed what it wants to
    /// change, or has given up. Returns whether the module should be revived.
    async fn suspend(&mut self) -> bool {
        self.set_suspended(true);
        let revive = loop {
            tokio::select! {
                _ = self.stop.wait_for(|s| *s) => break false,
                directive = self.directives.recv() => match directive {
                    Some(Directive::Assign(new)) => self.assigned = *new,
                    Some(Directive::Continue { revive }) => break revive,
                    // The worker accepts no such request while it changes something.
                    Some(_) => {}
                    None => break false,
                }
            }
        };
        self.set_suspended(false);
        revive
    }

    fn set_suspended(&self, suspended: bool) {
        self.status.lock().expect("no panic while held").suspended = suspended;
        self.engine.progress.notify_waiters();
    }

    /// Returns `true` when there is something to do.
    async fn wait_for_input(&mut self) -> bool {
        self.enter(Phase::Asleep, |s| s.pid = None);
        let mut view = self.seat.view.subscribe();
        let asked = tokio::select! {
            r = view.wait_for(has_work) => return r.is_ok(),
            asked = self.asked() => asked,
        };
        self.follow(asked).await;
        false
    }

    /// Reacts to a directive while there is no process.
    async fn follow(&mut self, asked: Intent) {
        match asked {
            Intent::Quarantine => self.isolate().await,
            Intent::Suspend => drop(self.suspend().await),
            Intent::Restart | Intent::Stop => {}
        }
    }

    async fn isolate(&mut self) {
        self.log.host("quarantined by an operator");
        self.idle_until_restart(Phase::Quarantined).await;
    }

    async fn idle_until_restart(&mut self, phase: Phase) {
        self.enter(phase, |s| s.pid = None);
        loop {
            match self.asked().await {
                Intent::Quarantine => self.enter(Phase::Quarantined, |_| {}),
                Intent::Suspend if self.suspend().await => break,
                Intent::Suspend if !self.is_over() => {}
                Intent::Suspend | Intent::Restart | Intent::Stop => break,
            }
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
        self.follow(asked).await;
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
        self.seat.update(|v| v.stopping = false);
        self.enter(Phase::Starting, |s| s.generation = generation);
        let config = StartConfig {
            format: 1,
            module: self.name.clone(),
            mid: self.mid.clone(),
            package: self.assigned.module.package.clone(),
            release: self.assigned.module.release.clone(),
            state_format: self.assigned.module.state_format,
            cfg: self.assigned.cfg,
            start: if self.assigned.is_on_demand() { "on-demand" } else { "resident" }.into(),
            connected: self.assigned.connected.clone(),
            run: self.run.clone(),
            values: self.assigned.module.values.clone(),
            actions: self.assigned.package.manifest.actions.keys().cloned().collect(),
            services: BTreeMap::new(),
            folders: BTreeMap::new(),
            secrets: BTreeMap::new(),
            listeners: BTreeMap::new(),
        };
        let launch = Launch {
            method: &self.method,
            package: &self.assigned.package,
            config,
            grants: &self.assigned.given.grants,
            listeners: &self.assigned.given.listeners,
            reach: &self.assigned.given.reach,
            data: &self.data,
            cache: &self.cache,
        };
        let mut running = match process::spawn(launch).await {
            Ok(running) => running,
            Err(e) => return Exit::Failed(e.to_string()),
        };
        self.log.hide(&running.secrets);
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
                rev: self.assigned.rev,
                ports: self.assigned.package.manifest.ports.clone(),
                has_actions: !self.assigned.package.manifest.actions.is_empty(),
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
                    self.seat.update(|v| v.stopping = true);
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
