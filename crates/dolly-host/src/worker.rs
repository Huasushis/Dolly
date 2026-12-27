//! The worker: runs one instance from start to stop.

use crate::activity;
use crate::client;
use crate::confine;
use crate::control::{
    self, Action, Changing, Log, Modules, Numbered, OneModule, Plan, Refill, Refusal, refuse,
};
use crate::engine::{self, Counters, Handle, Observer};
use crate::grants::{self, Prepared};
use crate::instance::{self, Configuration, Instance, connected};
use crate::logs::ModuleLog;
use crate::process::{self, Method};
use crate::resources::Groups;
use crate::supervisor::{
    Assignment, Directive, ModuleStatus, Phase, STOP_GRACE, Supervised, Supervisor,
};
use crate::{Result, fail, new_id};
use dolly_config::manifest::Metric;
use dolly_config::{Deployment, Library};
use dolly_store::{Change, Operation, Store, StoreError};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;

mod reconfigure;

use reconfigure::Reconfiguration;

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

struct ProcessChange {
    operation: Operation,
    accepted: Value,
    generation: u64,
    restart: bool,
    reply: Option<oneshot::Sender<std::result::Result<Value, Refusal>>>,
}

impl ProcessChange {
    /// Only the supervisor knows whether it received the directive before
    /// another event (such as a crash) replaced the target process.
    fn observed(&self, status: ModuleStatus) -> Option<Value> {
        if !status.directive_received {
            return None;
        }
        let mut result = json!({
            "module": self.accepted["module"], "previousGen": self.generation,
            "epoch": self.accepted["epoch"], "phase": status.phase,
        });
        match (self.restart, status.phase) {
            (false, Phase::Quarantined) => {
                result["gen"] = self.generation.into();
                result["reason"] = "quarantined by an operator".into();
            }
            (true, Phase::Asleep) => result["reason"] = "waiting for input".into(),
            (true, Phase::Quarantined) => {
                result["reason"] = status.last_error.unwrap_or_else(|| "quarantined".into()).into();
            }
            (true, Phase::Starting | Phase::Ready | Phase::Finished)
                if status.generation > self.generation
                    && (status.pid.is_some() || status.phase == Phase::Finished) =>
            {
                result["gen"] = status.generation.into();
            }
            _ => return None,
        }
        Some(result)
    }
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
    /// Version of the connections.
    rev: u64,
    deployment: Deployment,
    /// What each module can use from outside its own directories.
    given: BTreeMap<String, Prepared>,
    method: Method,
    echo_logs: bool,
    /// The supervisors.
    tasks: JoinSet<()>,
    reconfiguration: Option<Reconfiguration>,
    process_changes: BTreeMap<String, ProcessChange>,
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
    let left = process::end_left_over(&mids).await;
    if !left.is_empty() {
        return fail(format!(
            "processes {left:?} of an earlier run cannot be ended and may use the data of this \
             instance"
        ));
    }
    let plan = check_plan(&configuration, &store, &library)?;
    let bindings = options.deployment.bind(&plan, &library)?;
    grants::check_services(&bindings, !options.unconfined)?;
    // The confinement check starts a helper. Keep it in the worker's
    // subgroup so it cannot delay enabling controllers in the parent.
    let groups = if options.delegated { Groups::take()? } else { None };
    let confine = if options.unconfined { None } else { Some(confine::check()?) };
    let method = Method { confine, groups };
    let protected = [instance.root.as_path(), library.root()];
    let nothing = BTreeMap::new();
    let given = grants::prepare(bindings, &protected, method.groups.as_ref(), &nothing)?;
    // Everything that can be refused was checked. From here on data changes.
    for member in configuration.members.values() {
        instance::prepare_cache(&instance.root, &member.mid)?;
    }
    let listener = client::listen(&client::worker_socket(&instance.root))
        .map_err(|e| crate::HostError(format!("cannot open the control socket: {e}")))?;
    let cfg = store.cfg();
    let epoch = options.epoch.clone().unwrap_or_else(|| new_id("e"));
    let (engine, mut finished) = engine::start(store, options.observer)?;
    let mut worker = Worker {
        instance,
        library,
        engine: engine.clone(),
        supervised: BTreeMap::new(),
        epoch: epoch.clone(),
        stop: watch::channel(false).0,
        configuration: configuration.clone(),
        cfg,
        rev: plan.graph.rev,
        deployment: options.deployment,
        given,
        method,
        echo_logs: options.echo_logs,
        tasks: JoinSet::new(),
        reconfiguration: None,
        process_changes: BTreeMap::new(),
        stopping: None,
    };
    for (name, module) in &configuration.modules {
        let assignment = Assignment {
            package: worker.library.find(&module.package, Some(&module.release))?.clone(),
            module: module.clone(),
            cfg,
            rev: plan.graph.rev,
            connected: connected(&plan.graph, name),
            given: worker.given[name].clone(),
        };
        worker.supervise(name, assignment);
    }

    let (requests, mut inbox) = mpsc::channel::<ControlRequest>(16);
    let listening = tokio::spawn(control::listen(listener, move |op, parameters| {
        let requests = requests.clone();
        async move {
            let (reply, answer) = oneshot::channel();
            let gone = || refuse("STOPPING", "the worker is stopping");
            let process_change = matches!(op.as_str(), "restart-module" | "quarantine-module");
            match requests.send(ControlRequest { op, parameters, reply }).await {
                // The worker continues observing the command after a timeout
                // or a lost connection. The caller can ask for its receipt.
                Ok(()) if process_change => match tokio::time::timeout(STOP_GRACE, answer).await {
                    Ok(Ok(result)) => result,
                    _ => refuse("UNKNOWN", "the module change has not been confirmed"),
                },
                Ok(()) => answer.await.unwrap_or_else(|_| gone()),
                Err(_) => gone(),
            }
        }
    }));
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
        worker.advance().await;
        worker.check_process_changes().await;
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
            () = tokio::time::sleep(reconfigure::LOOK_AGAIN), if worker.reconfiguration.is_some() => {}
        }
    };
    if let Some(result) = failure {
        // Without the writer nothing can be saved any more, so end at once.
        worker.tasks.shutdown().await;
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
    if let Some(r) = worker.reconfiguration.take() {
        let stopping = Refusal { code: "STOPPING", message: "the worker is stopping".into() };
        worker.abandon(r, stopping).await;
    }
    engine.call(|e| e.hold()).await?;
    let _ = worker.stop.send(true);
    let ending = async {
        loop {
            tokio::select! {
                done = worker.tasks.join_next() => if done.is_none() { break },
                Some(request) = inbox.recv() => worker.answer(request).await,
            }
        }
    };
    if tokio::time::timeout(STOP_GRACE * 3, ending).await.is_err() {
        worker.tasks.shutdown().await;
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
    if &plan.limits != store.limits() {
        return fail("the stored limits do not match the instance template");
    }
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

fn status_of(s: &Supervised) -> ModuleStatus {
    s.status.lock().expect("no panic while held").clone()
}

impl Worker {
    /// Starts to look after a module that is part of the current configuration.
    fn supervise(&mut self, name: &str, assigned: Assignment) {
        let mid = self.configuration.members[name].mid.clone();
        let root = &self.instance.root;
        let log = ModuleLog::new(&root.join("state/logs"), name, self.echo_logs);
        let log = Arc::new(log);
        let cache = root.join("state/cache").join(&mid);
        let on_demand = assigned.is_on_demand();
        let status = Arc::new(Mutex::new(ModuleStatus::new(on_demand)));
        let (directives, inbox) = mpsc::unbounded_channel();
        let seat = self.engine.seat(name);
        let reach = assigned.given.reach.clone();
        let supervisor = Supervisor {
            engine: self.engine.clone(),
            seat: seat.clone(),
            name: name.to_string(),
            data: instance::data_directory(root, &mid),
            mid,
            assigned,
            run: self.epoch.clone(),
            method: self.method.clone(),
            remains: Vec::new(),
            cache,
            log: log.clone(),
            status: status.clone(),
            directives: inbox,
            stop: self.stop.subscribe(),
        };
        self.tasks.spawn(supervisor.run());
        let supervised = Supervised { status, directives, log, on_demand, seat, reach };
        self.supervised.insert(name.to_string(), supervised);
    }

    fn has_started(&self) -> bool {
        self.supervised.values().all(|s| {
            s.on_demand
                || matches!(status_of(s).phase, Phase::Ready | Phase::Finished | Phase::Quarantined)
        })
    }

    /// Modules that somebody should look at.
    fn attention(&self) -> Vec<&String> {
        let is_wrong = |s: &Supervised| {
            matches!(status_of(s).phase, Phase::Backoff | Phase::Quarantined)
                || activity::doing(status_of(s).phase, &s.seat, &[], &[])
                    == activity::Doing::Spinning
        };
        self.supervised.iter().filter(|(_, s)| is_wrong(s)).map(|(name, _)| name).collect()
    }

    /// Whether nothing will happen without an outside event. The modules are
    /// looked at twice, because the engine may act while the first look is
    /// going on.
    async fn is_idle(&self) -> bool {
        if self.reconfiguration.is_some() || !self.process_changes.is_empty() {
            return false;
        }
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
        let module = request.parameters["args"]["module"].as_str().map(String::from);
        match self.handle(&request.op, request.parameters).await {
            Ok(Some(value)) => drop(request.reply.send(Ok(value))),
            Ok(None) if request.op == "configure" => {
                let r = self.reconfiguration.as_mut().expect("accepted");
                r.reply = Some(request.reply);
            }
            Ok(None) => {
                let name = module.expect("validated module");
                self.process_changes.get_mut(&name).expect("accepted").reply = Some(request.reply);
            }
            Err(refusal) => drop(request.reply.send(Err(refusal))),
        }
    }

    /// Wait between control requests so other modules, probes and stop
    /// requests keep making progress during a slow restart.
    async fn check_process_changes(&mut self) {
        let mut done = Vec::new();
        for (name, change) in &self.process_changes {
            let module = &self.supervised[name];
            let status = status_of(module);
            let replaced = !status.directive_received
                && module.seat.view.borrow().generation != change.generation;
            let result = change.observed(status);
            if result.is_some() || module.directives.is_closed() || replaced {
                done.push((name.clone(), result));
            }
        }
        for (name, result) in done {
            let change = self.process_changes.remove(&name).expect("still pending");
            let Some(reply) = change.reply else { continue };
            let answer = if let Some(result) = result {
                let saved = self
                    .on_store(move |e| {
                        e.store().finish_operation(&change.operation, &change.accepted, &result)?;
                        Ok(result)
                    })
                    .await;
                saved.or_else(|_| refuse("UNKNOWN", "could not save the observed module change"))
            } else {
                refuse("UNKNOWN", "the supervisor could not confirm the module change")
            };
            let _ = reply.send(answer);
        }
    }

    /// Yields nothing if the answer follows when the change is made.
    async fn handle(&mut self, op: &str, p: Value) -> std::result::Result<Option<Value>, Refusal> {
        if matches!(
            op,
            "pause"
                | "resume"
                | "refill"
                | "configure"
                | "restart-module"
                | "quarantine-module"
                | "action"
                | "stop"
        ) {
            return self.change(op, p).await;
        }
        self.look(op, p).await.map(Some)
    }

    /// Requests that change nothing.
    async fn look(&self, op: &str, p: Value) -> std::result::Result<Value, Refusal> {
        match op {
            "probe" => Ok(json!({
                "nonce": p["nonce"], "iid": self.instance.identity.iid, "epoch": self.epoch,
                "pid": std::process::id(), "cfg": self.cfg, "rev": self.rev, "control": 1,
                "ready": self.has_started(), "stopping": self.stopping.is_some(),
                "attention": self.attention(),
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
                let Plan { base, template, deployment } = control::parse(p)?;
                let deployment = deployment.as_ref().unwrap_or(&self.deployment);
                let proposal = self.propose(base, template, deployment).await?;
                Ok(serde_json::to_value(&proposal).expect("serializes"))
            }
            "log" => {
                let q: Log = control::parse(p)?;
                let Some(s) = self.supervised.get(&q.module) else {
                    return refuse("NOT_FOUND", format!("there is no module {:?}", q.module));
                };
                Ok(json!({"lines": s.log.recent(q.lines)}))
            }
            "configuration" => {
                let n: Numbered = control::parse(p)?;
                let (cfg, rev) = (self.cfg, self.rev);
                let current = json!({
                    "cfg": cfg, "rev": rev, "template": self.configuration.template,
                    "modules": self.configuration.modules,
                });
                let Some(number) = n.number.filter(|n| *n != cfg) else { return Ok(current) };
                let past = self.engine.call(move |e| instance::past_template(e.store(), number));
                match past.await {
                    Ok(Ok(template)) => Ok(json!({"cfg": number, "template": template})),
                    Ok(Err(e)) => refuse("NOT_FOUND", e.0),
                    Err(_) => refuse("STOPPING", "the writer thread has stopped"),
                }
            }
            "graph" => {
                control::parse::<control::None>(p)?;
                self.graph().await
            }
            "history" => {
                control::parse::<control::None>(p)?;
                match self.engine.call(|e| instance::history(e.store())).await {
                    Ok(Ok(history)) => Ok(json!({"configurations": history})),
                    Ok(Err(e)) => refuse("FAILED", e.0),
                    Err(_) => refuse("STOPPING", "the writer thread has stopped"),
                }
            }
            "actions" => {
                let n: Numbered = control::parse(p)?;
                let found = self.on_store(move |e| e.store().action_records(n.number, 100)).await?;
                let offered = self.configuration.actions(&self.library);
                Ok(json!({"requests": found, "offered": offered}))
            }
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

    /// The connections as they are now, with all components expanded.
    async fn graph(&self) -> std::result::Result<Value, Refusal> {
        let (graph, limits) =
            self.on_store(|e| Ok((e.store().graph().clone(), e.store().limits().clone()))).await?;
        let mut formats = BTreeMap::new();
        for (name, s) in &self.supervised {
            let known = s.seat.formats.lock().expect("no panic while held");
            formats.extend(known.as_deref().map(|f| (name.clone(), f.clone())));
        }
        Ok(instance::graph(self.cfg, &self.configuration, &graph, &limits, &formats))
    }

    async fn status(&self) -> std::result::Result<Value, Refusal> {
        let (levels, counters, blocked) = self
            .on_store(|e| {
                let (counters, blocked) = (e.counters().clone(), e.store().blocked());
                e.store().levels().map(|l| (l, counters, blocked))
            })
            .await?;
        let waiting = activity::waiting(blocked, |output| {
            let (module, port) = dolly_graph::split_address(output);
            let seat = self.supervised.get(module).map(|s| s.seat.view.borrow());
            seat.is_none_or(|view| {
                view.writable.iter().any(|p| p == port)
                    || (!view.reply.inputs.is_empty()
                        && view.reply.outputs.iter().any(|p| p == port))
            })
        });
        let interlocked = activity::interlocked(&waiting);
        let mut modules = serde_json::Map::new();
        for (name, s) in &self.supervised {
            let status = status_of(s);
            let view = s.seat.view.borrow().clone();
            let entry = json!({
                "phase": status.phase, "gen": view.generation, "pid": status.pid, "v": view.version,
                "failures": status.failures, "error": status.last_error,
                "ready": view.ready, "writable": view.writable,
                "reply": view.reply,
                "action": view.action.as_ref().map(|a| &a.requested.name), "held": view.held.len(),
                "doing": activity::doing(status.phase, &s.seat, &waiting, &interlocked),
                "usage": s.usage(),
                "services": s.reach.iter().map(|(role, r)| {
                    (role.clone(), json!(*r.lock().expect("no panic while held")))
                }).collect::<serde_json::Map<_, _>>(),
            });
            modules.insert(name.clone(), entry);
        }
        let mut paused = Vec::new();
        for name in self.supervised.keys().cloned() {
            let n = name.clone();
            let saved = self.on_store(move |e| e.store().snapshot(&n)).await?;
            let metrics = self.configuration.metrics(&self.library, &name);
            if !metrics.is_empty() {
                let state = serde_json::from_str(&saved.state).unwrap_or_default();
                let read = |m: &Metric| json!({"summary": m.summary, "value": m.read(&state)});
                modules[&name]["metrics"] = metrics.iter().map(|(n, m)| (n, read(m))).collect();
            }
            if saved.paused {
                paused.push(name);
            }
        }
        Ok(json!({
            "iid": self.instance.identity.iid, "epoch": self.epoch, "cfg": self.cfg,
            "rev": self.rev, "label": self.configuration.template.label,
            "modules": modules, "paused": paused, "levels": levels, "counters": counters,
            "waiting": waiting, "interlocked": interlocked,
            "changing": self.reconfiguration.is_some(),
        }))
    }

    /// A request that changes something. Its result is stored under `op`, so
    /// that a repetition after a lost answer does not act twice.
    async fn change(&mut self, op: &str, p: Value) -> std::result::Result<Option<Value>, Refusal> {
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
            if result["pending"] == true {
                return refuse("UNKNOWN", "the module change has not been confirmed");
            }
            return Ok(Some(result));
        }
        if asked.epoch != self.epoch {
            return refuse("OLD_RUN", format!("this worker is run {}", self.epoch));
        }
        if self.stopping.is_some() && op != "stop" {
            return refuse("STOPPING", "the worker is stopping");
        }
        let concurrent =
            matches!(op, "configure" | "restart-module" | "quarantine-module" | "action");
        if concurrent && self.reconfiguration.is_some() {
            return refuse("NOT_NOW", "the configuration is being changed");
        }
        if op == "configure" && !self.process_changes.is_empty() {
            return refuse("NOT_NOW", "a module process is being changed");
        }
        let operation = Operation { id: asked.op, request };
        let result = match op {
            "pause" | "resume" => {
                let m: Modules = control::parse(asked.args)?;
                let modules =
                    m.modules.unwrap_or_else(|| self.supervised.keys().cloned().collect());
                let paused = op == "pause";
                let epoch = self.epoch.clone();
                // The writer has flushed the preceding exchanges. No new one
                // can intervene between counting them and saving this receipt.
                self.on_store(move |e| {
                    let last = e.counters().published + e.counters().received;
                    let mut allowed: BTreeSet<_> = e.store().unpaused().map(String::from).collect();
                    for module in &modules {
                        if paused {
                            allowed.remove(module);
                        } else {
                            allowed.insert(module.clone());
                        }
                    }
                    let result = json!({
                        "modules": modules, "paused": paused, "epoch": epoch,
                        "lastExchange": last, "exchangeAllowed": allowed, "privateAllowed": true,
                    });
                    let change = Change::Pause { modules, paused };
                    e.control(Some(&operation), &change, result).map(|o| o.result)
                })
                .await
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
                if self.process_changes.contains_key(&m.module) {
                    return refuse("NOT_NOW", "another process change is already in progress");
                }
                let accepted = json!({
                    "module": m.module, "previousGen": current, "epoch": self.epoch, "pending": true,
                });
                self.record(operation.clone(), Change::Note, accepted.clone()).await?;
                s.status.lock().expect("no panic while held").directive_received = false;
                let restart = op == "restart-module";
                let directive = if restart {
                    Directive::Restart(current)
                } else {
                    Directive::Quarantine(current)
                };
                if s.directives.send(directive).is_err() {
                    return refuse("UNKNOWN", "the module supervisor has ended");
                }
                self.process_changes.insert(
                    m.module,
                    ProcessChange {
                        operation,
                        accepted,
                        generation: current,
                        restart,
                        reply: None,
                    },
                );
                return Ok(None);
            }
            "configure" => {
                self.reconfigure(operation, control::parse(asked.args)?).await?;
                return Ok(None);
            }
            "action" => {
                let a: Action = control::parse(asked.args)?;
                let Some(module) = self.configuration.modules.get(&a.module) else {
                    return refuse("NOT_FOUND", format!("there is no module {:?}", a.module));
                };
                let package = self.library.find(&module.package, Some(&module.release));
                let package = package.or_else(|e| refuse("REFUSED", e.0))?;
                let Some(action) = package.manifest.actions.get(&a.action) else {
                    let text = format!("module {} has no action {:?}", a.module, a.action);
                    return refuse("NOT_FOUND", text);
                };
                let values = action.complete(&a.values).or_else(|e| refuse("BAD_FIELDS", e.0))?;
                let result = json!({"module": a.module, "action": a.action});
                let change = Change::Request {
                    module: a.module,
                    action: a.action,
                    values: json!(values),
                    within: a.within,
                };
                self.record(operation, change, result).await
            }
            "stop" => {
                control::parse::<control::None>(asked.args)?;
                let result =
                    self.record(operation, Change::Note, json!({"stopping": true})).await?;
                self.stopping.get_or_insert(StopReason::Requested);
                Ok(result)
            }
            _ => unreachable!("listed by the caller"),
        };
        result.map(Some)
    }

    async fn record(
        &self,
        operation: Operation,
        change: Change,
        result: Value,
    ) -> std::result::Result<Value, Refusal> {
        self.on_store(move |e| e.control(Some(&operation), &change, result)).await.map(|o| o.result)
    }
}
