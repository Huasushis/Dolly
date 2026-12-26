//! The worker: runs one instance from start to stop.

use crate::client;
use crate::confine;
use crate::control::{self, Changing, Configure, Log, Modules, OneModule, Refill, Refusal, refuse};
use crate::engine::{self, Counters, Handle, Observer};
use crate::grants;
use crate::instance::{self, Configuration, Instance, Proposal};
use crate::logs::ModuleLog;
use crate::process::{self, Method};
use crate::resources::Groups;
use crate::supervisor::{Directive, ModuleStatus, Phase, STOP_GRACE, Supervised, Supervisor};
use crate::{Result, fail, new_id};
use dolly_config::manifest::Start;
use dolly_config::{Deployment, Library, Template};
use dolly_graph::{Graph, Hub};
use dolly_store::{Change, Operation, Store, StoreError};
use dolly_wire::start::Connected;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;

#[derive(Default)]
pub struct Options {
    pub deployment: Deployment,
    /// Stop as soon as every module only waits and no message can move.
    pub until_idle: bool,
    /// Stop with an error if `until_idle` is not reached in this time.
    pub deadline: Option<Duration>,
    /// Copy diagnostic output of the modules to standard error.
    pub echo_logs: bool,
    /// Identity of this run, chosen by a manager. Random if absent.
    pub epoch: Option<String>,
    /// Run modules with all rights of the user, instead of refusing to run
    /// where they cannot be confined.
    pub unconfined: bool,
    /// This process was given a control group that it may divide.
    pub delegated: bool,
    pub observer: Option<Observer>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub iid: String,
    pub epoch: String,
    pub cfg: u64,
    pub reason: StopReason,
    pub modules: BTreeMap<String, ModuleReport>,
    pub counters: Counters,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum StopReason {
    /// By signal or by request.
    Requested,
    Idle,
    DeadlineExceeded,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModuleReport {
    pub mid: String,
    #[serde(rename = "gen")]
    pub generation: u64,
    pub v: u64,
    pub state: Value,
    /// Last phase before the stop began.
    pub phase: Phase,
    /// Received messages that the module has not consumed.
    pub unread: u64,
    pub error: Option<String>,
}

impl Report {
    /// Whether every module worked normally and nothing was left over.
    pub fn is_clean(&self) -> bool {
        self.reason != StopReason::DeadlineExceeded
            && self.modules.values().all(|m| m.phase != Phase::Quarantined)
            && (self.reason != StopReason::Idle || self.modules.values().all(|m| m.unread == 0))
    }
}

/// One control request on its way to the main loop.
struct ControlRequest {
    op: String,
    parameters: Value,
    reply: oneshot::Sender<std::result::Result<Value, Refusal>>,
}

struct Worker {
    instance: Instance,
    library: Library,
    engine: Handle,
    supervised: BTreeMap<String, Supervised>,
    epoch: String,
    stop: watch::Sender<bool>,
    configuration: Configuration,
    cfg: u64,
    /// Final results are waited for by whoever asked for the stop.
    stopping: Option<StopReason>,
}

/// Runs an instance until `shutdown` completes, a stop is requested through
/// the control socket, or the options say so. `ready` is called once every
/// module that starts with the instance has connected or was given up.
///
/// Call this on a current-thread runtime: module processes are tied to the
/// thread that starts them.
pub async fn run(
    instance: Instance,
    library: Library,
    options: Options,
    shutdown: impl Future<Output = ()>,
    ready: impl FnOnce(&str),
) -> Result<Report> {
    let store = instance.store()?;
    let configuration = Configuration::read(&store)?;
    let mids = configuration.members.values().map(|m| m.mid.clone()).collect();
    let mut left = process::left_over(&mids);
    // Modules of a host that was just killed need a moment to disappear.
    for _ in 0..60 {
        if left.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        left = process::left_over(&mids);
    }
    if !left.is_empty() {
        return fail(format!(
            "processes {left:?} of an earlier run still exist and may use the data of this \
             instance; end them first"
        ));
    }
    let plan = check_plan(&configuration, &store, &library)?;
    let bindings = options.deployment.bind(&plan, &library)?;
    let method = Method {
        confine: if options.unconfined { None } else { Some(confine::check()?) },
        groups: if options.delegated { Groups::take()? } else { None },
    };
    let protected = [instance.root.as_path(), library.root()];
    let mut prepared = grants::prepare(bindings, &protected, method.groups.as_ref())?;
    // Everything that can be refused was checked. From here on data changes.
    let listener = client::listen(&client::worker_socket(&instance.root))
        .map_err(|e| crate::HostError(format!("cannot open the control socket: {e}")))?;
    let cfg = store.cfg();
    let epoch = options.epoch.clone().unwrap_or_else(|| new_id("e"));
    let (engine, mut finished) = engine::start(store, options.observer)?;

    let (stop, stopped) = watch::channel(false);
    let mut tasks = JoinSet::new();
    let mut supervised = BTreeMap::new();
    let logs = instance.root.join("state/logs");
    for (name, module) in &configuration.modules {
        let package = library.find(&module.package, Some(&module.release))?.clone();
        let mid = configuration.members[name].mid.clone();
        let on_demand = package.manifest.run.start == Start::OnDemand;
        let phase = if on_demand { Phase::Asleep } else { Phase::Starting };
        let status = Arc::new(Mutex::new(ModuleStatus {
            phase,
            generation: 0,
            pid: None,
            failures: 0,
            last_error: None,
        }));
        let log = Arc::new(ModuleLog::new(&logs, name, options.echo_logs));
        let cache = instance.root.join("state/cache").join(&mid);
        std::fs::create_dir_all(&cache)
            .map_err(|e| crate::HostError(format!("{}: {e}", cache.display())))?;
        let (directives, inbox) = mpsc::unbounded_channel();
        let given = prepared.remove(name).expect("one for each module");
        let reach = given.reach.clone();
        let supervisor = Supervisor {
            engine: engine.clone(),
            name: name.clone(),
            data: instance::data_directory(&instance.root, &mid),
            mid,
            package,
            module: module.clone(),
            cfg,
            run: epoch.clone(),
            method: method.clone(),
            grants: given.grants,
            listeners: given.listeners,
            reach: given.reach,
            remains: Vec::new(),
            connected: connected(&plan.graph, name),
            cache,
            log: log.clone(),
            status: status.clone(),
            directives: inbox,
            stop: stopped.clone(),
        };
        tasks.spawn(supervisor.run());
        let seat = engine.seat(name).clone();
        supervised
            .insert(name.clone(), Supervised { status, directives, log, on_demand, seat, reach });
    }

    let (requests, mut inbox) = mpsc::channel::<ControlRequest>(16);
    let listening = tokio::spawn(control::listen(listener, move |op, parameters| {
        let requests = requests.clone();
        async move {
            let (reply, answer) = oneshot::channel();
            let gone = || refuse("STOPPING", "the worker is stopping");
            match requests.send(ControlRequest { op, parameters, reply }).await {
                Ok(()) => answer.await.unwrap_or_else(|_| gone()),
                Err(_) => gone(),
            }
        }
    }));
    let mut worker = Worker {
        instance,
        library,
        engine: engine.clone(),
        supervised,
        epoch: epoch.clone(),
        stop,
        configuration,
        cfg,
        stopping: None,
    };

    let mut ready = Some(ready);
    let deadline =
        tokio::time::sleep(options.deadline.unwrap_or(Duration::from_secs(u32::MAX.into())));
    tokio::pin!(deadline);
    tokio::pin!(shutdown);
    let failure = loop {
        // Registered before looking, so that nothing in between is missed.
        let progress = engine.progress.notified();
        tokio::pin!(progress);
        progress.as_mut().enable();
        if ready.is_some() && worker.has_started() {
            (ready.take().expect("checked"))(&epoch);
        }
        if options.until_idle && worker.is_idle().await {
            worker.stopping = Some(StopReason::Idle);
        }
        if worker.stopping.is_some() {
            break None;
        }
        tokio::select! {
            result = &mut finished => break Some(result),
            _ = &mut shutdown => worker.stopping = Some(StopReason::Requested),
            _ = &mut deadline => worker.stopping = Some(StopReason::DeadlineExceeded),
            Some(request) = inbox.recv() => worker.answer(request).await,
            _ = &mut progress => {}
        }
    };
    if let Some(result) = failure {
        // Without the writer nothing can be saved any more, so end at once.
        tasks.shutdown().await;
        process::end_orphans().await;
        return match result {
            Ok(Err(e)) => Err(e.into()),
            _ => fail("the writer thread ended unexpectedly"),
        };
    }

    // Stop: no new exchanges, let modules commit what they have, end them,
    // then close the store. Queued messages stay for the next run.
    let reason = worker.stopping.expect("the loop ended because of it");
    let phases: BTreeMap<String, ModuleStatus> =
        worker.supervised.iter().map(|(n, s)| (n.clone(), status_of(s))).collect();
    engine.call(|e| e.hold()).await?;
    let _ = worker.stop.send(true);
    let ending = async {
        loop {
            tokio::select! {
                done = tasks.join_next() => if done.is_none() { break },
                Some(request) = inbox.recv() => worker.answer(request).await,
            }
        }
    };
    if tokio::time::timeout(STOP_GRACE * 3, ending).await.is_err() {
        tasks.shutdown().await;
    }
    listening.abort();
    let _ = std::fs::remove_file(client::worker_socket(&worker.instance.root));
    let left = process::end_orphans().await;
    if !left.is_empty() {
        return fail(format!("processes {left:?} started by modules could not be ended"));
    }
    let counters = engine.call(|e| e.counters().clone()).await?;
    engine.stop();
    let store =
        finished.await.map_err(|_| crate::HostError("the writer thread panicked".into()))??;
    store.audit()?;
    worker.report(&store, reason, phases, counters)
}

/// Recomputes the plan from the stored template and requires the same result.
fn check_plan(
    configuration: &Configuration,
    store: &Store,
    library: &Library,
) -> Result<dolly_config::Plan> {
    let plan =
        configuration.template.compile(library, store.graph().rev, &configuration.modules)?;
    if plan.graph != *store.graph() || plan.modules != configuration.modules {
        return fail(
            "the installed packages no longer produce the stored configuration; \
             use `dolly apply` to change it",
        );
    }
    let mut verified: Vec<(&str, &str)> = Vec::new();
    for module in plan.modules.values() {
        let key = (module.package.as_str(), module.release.as_str());
        if !verified.contains(&key) {
            library.verify(library.find(key.0, Some(key.1))?)?;
            verified.push(key);
        }
    }
    Ok(plan)
}

/// The ports of a module that appear in at least one hub.
pub(crate) fn connected(graph: &Graph, module: &str) -> Connected {
    let ports = &graph.ports[module];
    let used = |port: &&String, side: fn(&Hub) -> &Vec<String>| {
        let address = format!("{module}.{port}");
        graph.hubs.values().any(|h| side(h).contains(&address))
    };
    Connected {
        inputs: ports.inputs.iter().filter(|p| used(p, |h| &h.to)).cloned().collect(),
        outputs: ports.outputs.iter().filter(|p| used(p, |h| &h.from)).cloned().collect(),
    }
}

fn status_of(s: &Supervised) -> ModuleStatus {
    s.status.lock().expect("no panic while held").clone()
}

impl Worker {
    fn has_started(&self) -> bool {
        self.supervised.values().all(|s| {
            s.on_demand
                || matches!(status_of(s).phase, Phase::Ready | Phase::Finished | Phase::Quarantined)
        })
    }

    /// Whether nothing will happen without an outside event. The modules are
    /// looked at twice, because the engine may act while the first look is
    /// going on.
    async fn is_idle(&self) -> bool {
        let look = || -> Option<Vec<u64>> {
            let clock = |s: &Supervised| s.is_quiet().then(|| s.seat.view.borrow().clock);
            self.supervised.values().map(clock).collect()
        };
        let Some(before) = look() else { return false };
        let quiet = self.engine.call(|e| e.is_quiet()).await.unwrap_or(false);
        quiet && look() == Some(before)
    }

    fn report(
        &self,
        store: &Store,
        reason: StopReason,
        phases: BTreeMap<String, ModuleStatus>,
        counters: Counters,
    ) -> Result<Report> {
        let levels = store.levels()?;
        let mut modules = BTreeMap::new();
        for (name, status) in phases {
            let s = store.snapshot(&name)?;
            let own = format!("/{name}.");
            let unread =
                levels.inputs.iter().filter(|(k, _)| k.contains(&own)).map(|(_, l)| l.items).sum();
            let report = ModuleReport {
                mid: self.configuration.members[&name].mid.clone(),
                generation: s.generation,
                v: s.version,
                state: serde_json::from_str(&s.state).unwrap_or_default(),
                phase: status.phase,
                unread,
                error: status.last_error,
            };
            modules.insert(name, report);
        }
        Ok(Report {
            iid: self.instance.identity.iid.clone(),
            epoch: self.epoch.clone(),
            cfg: store.cfg(),
            reason,
            modules,
            counters,
        })
    }

    async fn answer(&mut self, request: ControlRequest) {
        let result = self.handle(&request.op, request.parameters).await;
        let _ = request.reply.send(result);
    }

    async fn handle(&mut self, op: &str, p: Value) -> std::result::Result<Value, Refusal> {
        match op {
            "probe" => Ok(json!({
                "nonce": p["nonce"], "iid": self.instance.identity.iid, "epoch": self.epoch,
                "pid": std::process::id(), "cfg": self.cfg, "rev": self.engine.rev, "control": 1,
                "ready": self.has_started(), "stopping": self.stopping.is_some(),
            })),
            "status" => {
                control::parse::<control::None>(p)?;
                self.status().await
            }
            "operation" => {
                let Some(id) = p["op"].as_str().map(String::from) else {
                    return refuse("BAD_FIELDS", "\"op\" must be a string");
                };
                let found = self.on_store(move |e| e.store().operation(&id)).await?;
                Ok(json!({"found": found.is_some(), "result": found.map(|(_, r)| r)}))
            }
            "plan" => {
                let proposal = self.propose(control::parse(p)?).await?;
                Ok(serde_json::to_value(&proposal).expect("serializes"))
            }
            "log" => {
                let q: Log = control::parse(p)?;
                let Some(s) = self.supervised.get(&q.module) else {
                    return refuse("NOT_FOUND", format!("there is no module {:?}", q.module));
                };
                Ok(json!({"lines": s.log.recent(q.lines)}))
            }
            "pause" | "resume" | "refill" | "configure" | "restart-module"
            | "quarantine-module" | "stop" => self.change(op, p).await,
            _ => refuse("UNSUPPORTED", format!("unknown operation {op:?}")),
        }
    }

    async fn on_store<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut engine::Engine) -> std::result::Result<T, StoreError> + Send + 'static,
    ) -> std::result::Result<T, Refusal> {
        match self.engine.call(f).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(StoreError::Refused(m))) => refuse("REFUSED", m),
            Ok(Err(e)) => refuse("FAILED", e.to_string()),
            Err(_) => refuse("STOPPING", "the writer thread has stopped"),
        }
    }

    async fn status(&self) -> std::result::Result<Value, Refusal> {
        let (levels, counters) = self
            .on_store(|e| {
                let counters = e.counters().clone();
                e.store().levels().map(|l| (l, counters))
            })
            .await?;
        let mut modules = serde_json::Map::new();
        for (name, s) in &self.supervised {
            let status = status_of(s);
            let view = s.seat.view.borrow().clone();
            let entry = json!({
                "phase": status.phase, "gen": view.generation, "pid": status.pid, "v": view.version,
                "failures": status.failures, "error": status.last_error,
                "ready": view.ready, "writable": view.writable,
                "waiting": s.seat.is_waiting(), "usage": s.usage(),
                "services": s.reach.iter().map(|(role, r)| {
                    (role.clone(), json!(*r.lock().expect("no panic while held")))
                }).collect::<serde_json::Map<_, _>>(),
            });
            modules.insert(name.clone(), entry);
        }
        let mut paused = Vec::new();
        for name in self.supervised.keys().cloned() {
            let n = name.clone();
            if self.on_store(move |e| e.store().snapshot(&n)).await?.paused {
                paused.push(name);
            }
        }
        Ok(json!({
            "iid": self.instance.identity.iid, "epoch": self.epoch, "cfg": self.cfg,
            "rev": self.engine.rev, "label": self.configuration.template.label,
            "modules": modules, "paused": paused, "levels": levels, "counters": counters,
        }))
    }

    /// A request that changes something. Its result is stored under `op`, so
    /// that a repetition after a lost answer does not act twice.
    async fn change(&mut self, op: &str, p: Value) -> std::result::Result<Value, Refusal> {
        let asked: Changing<Value> = control::parse(p.clone())?;
        if asked.op.is_empty() || asked.op.len() > 128 {
            return refuse("BAD_FIELDS", "\"op\" must have 1 to 128 characters");
        }
        let request = json!({"cmd": op, "args": asked.args.clone()});
        let id = asked.op.clone();
        if let Some((known, result)) = self.on_store(move |e| e.store().operation(&id)).await? {
            if known != request {
                return refuse("OP_CONFLICT", "this operation id was used for another request");
            }
            return Ok(result);
        }
        if asked.epoch != self.epoch {
            return refuse("OLD_RUN", format!("this worker is run {}", self.epoch));
        }
        if self.stopping.is_some() && op != "stop" {
            return refuse("STOPPING", "the worker is stopping");
        }
        let operation = Operation { id: asked.op, request };
        match op {
            "pause" | "resume" => {
                let m: Modules = control::parse(asked.args)?;
                let modules =
                    m.modules.unwrap_or_else(|| self.supervised.keys().cloned().collect());
                let paused = op == "pause";
                let result = json!({"modules": modules, "paused": paused});
                self.record(operation, Change::Pause { modules, paused }, result).await
            }
            "refill" => {
                let r: Refill = control::parse(asked.args)?;
                let result = json!({"members": r.members, "budget": r.budget});
                let change = Change::Refill { members: r.members, budget: r.budget };
                self.record(operation, change, result).await
            }
            "restart-module" | "quarantine-module" => {
                let m: OneModule = control::parse(asked.args)?;
                let Some(s) = self.supervised.get(&m.module) else {
                    return refuse("NOT_FOUND", format!("there is no module {:?}", m.module));
                };
                let current = s.seat.view.borrow().generation;
                if current != m.generation {
                    return refuse("OLD_RUN", format!("the module has generation {current}"));
                }
                let directives = s.directives.clone();
                let result = json!({"module": m.module, "gen": current});
                let result = self.record(operation, Change::Note, result).await?;
                let restart = op == "restart-module";
                let _ = directives.send(if restart {
                    Directive::Restart
                } else {
                    Directive::Quarantine
                });
                Ok(result)
            }
            "configure" => self.configure(operation, control::parse(asked.args)?).await,
            "stop" => {
                control::parse::<control::None>(asked.args)?;
                let result =
                    self.record(operation, Change::Note, json!({"stopping": true})).await?;
                self.stopping.get_or_insert(StopReason::Requested);
                Ok(result)
            }
            _ => unreachable!("listed by the caller"),
        }
    }

    async fn record(
        &self,
        operation: Operation,
        change: Change,
        result: Value,
    ) -> std::result::Result<Value, Refusal> {
        self.on_store(move |e| e.control(Some(&operation), &change, result)).await.map(|o| o.result)
    }

    /// Compares a template with the current configuration.
    async fn propose(&self, c: Configure) -> std::result::Result<Proposal, Refusal> {
        let template: Template = control::parse(c.template)?;
        // Packages may have been installed since this process started.
        let library = self.library.reopen().or_else(|e| refuse("REFUSED", e.0))?;
        let proposed = self.engine.call(move |e| instance::propose(e.store(), &template, &library));
        let proposal = match proposed.await {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => return refuse("REFUSED", e.0),
            Err(_) => return refuse("STOPPING", "the writer thread has stopped"),
        };
        if c.base != proposal.base {
            return refuse("STALE", format!("the configuration is at version {}", proposal.base));
        }
        Ok(proposal)
    }

    /// Changes parameters while running. Modules whose parameters changed are
    /// replaced by a new process, one generation later; the others continue.
    async fn configure(
        &mut self,
        operation: Operation,
        c: Configure,
    ) -> std::result::Result<Value, Refusal> {
        let base = c.base;
        let proposal = self.propose(c).await?;
        if !proposal.is_live() {
            let text = "modules, releases and connections can only change while stopped";
            return refuse("NEEDS_STOP", text);
        }
        let root = self.instance.root.clone();
        let changed = self
            .engine
            .call(move |e| -> Result<Configuration> {
                let change = instance::change_for(&root, e.store(), &proposal)?;
                e.control(Some(&operation), &change, json!({"cfg": base + 1}))?;
                Configuration::read(e.store())
            })
            .await;
        let new = match changed {
            Ok(Ok(new)) => new,
            Ok(Err(e)) => return refuse("REFUSED", e.0),
            Err(_) => return refuse("STOPPING", "the writer thread has stopped"),
        };
        self.cfg = base + 1;
        for (name, module) in &new.modules {
            let directives = &self.supervised[name].directives;
            let configure = Directive::Configure(Box::new(module.clone()), self.cfg);
            let _ = directives.send(configure);
            if *module != self.configuration.modules[name] {
                let _ = directives.send(Directive::Restart);
            }
        }
        self.configuration = new;
        Ok(json!({"cfg": self.cfg}))
    }
}
