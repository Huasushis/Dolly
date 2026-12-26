//! Carrying out the operations of the table.

use crate::measures;
use crate::operations::{OPERATIONS, Operator, Request, Right};
use crate::registry::{StoredOperation, StoredPlan};
use crate::web;
use crate::{Answer, Manager, Observed, PROBE_TIMEOUT, Record, WORKER_TIMEOUT, host, storage};
use dolly_config::{Deployment, Library, Template};
use dolly_host::client::{self, CallError};
use dolly_host::control::{CODES, Refusal, parse, refuse};
use dolly_host::instance::{self, Configuration, Instance};
use dolly_host::new_id;
use dolly_store::Store;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

type Checked<T> = Result<T, Refusal>;

/// A worker asks whether it may begin. Not in the table, because only workers
/// have a use for it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    iid: String,
    epoch: String,
}

/// The contents of a deployment file, where null means the same as no file.
fn deployment(value: &Value) -> Checked<Deployment> {
    if value.is_null() { Ok(Deployment::default()) } else { parse(value.clone()) }
}

/// Older workers only reported the generation they were asked to replace.
/// An acceptance by itself cannot establish what happened to that process.
fn result_state(command: &str, result: &Value) -> &'static str {
    if !matches!(command, "restart-module" | "quarantine-module") {
        return "applied";
    }
    if result["pending"] == true {
        return "unknown";
    }
    let generations = (result["previousGen"].as_u64(), result["gen"].as_u64());
    let replaced = matches!(generations, (Some(before), Some(after)) if after > before);
    match (command, result["phase"].as_str()) {
        ("quarantine-module", Some("quarantined")) => "applied",
        ("restart-module", Some("asleep" | "quarantined")) => "blocked",
        ("restart-module", Some("starting" | "ready" | "finished")) if replaced => "applied",
        _ => "unknown",
    }
}

#[test]
fn a_restart_needs_evidence_of_a_new_generation() {
    let state = |v| result_state("restart-module", &v);
    assert_eq!(state(json!({"module": "A", "gen": 1})), "unknown");
    assert_eq!(state(json!({"previousGen": 1, "pending": true})), "unknown");
    assert_eq!(state(json!({"previousGen": 1, "gen": 1, "phase": "ready"})), "unknown");
    assert_eq!(state(json!({"previousGen": 1, "gen": 2, "phase": "starting"})), "applied");
    assert_eq!(state(json!({"previousGen": 1, "phase": "quarantined"})), "blocked");
}

impl Manager {
    pub(crate) async fn handle(
        self: &Arc<Self>,
        operator: &Operator,
        name: &str,
        p: Value,
    ) -> Answer {
        if name == "ping" {
            return Ok(json!({"pid": std::process::id(), "control": 1}));
        }
        if name == "claim" && operator.right == Right::Own {
            return self.claim(&parse(p)?);
        }
        let request = Request::check(operator, name, p)?;
        if request.operation.is_change {
            self.change(operator, request).await
        } else {
            self.look(request).await
        }
    }

    fn claim(&self, c: &Claim) -> Answer {
        let record = self.find(&c.iid)?;
        if record.up && record.epoch.as_ref() == Some(&c.epoch) {
            return Ok(json!({}));
        }
        refuse("OLD_RUN", "this run was cancelled or replaced")
    }

    // ----- looking -----

    async fn look(self: &Arc<Self>, r: Request) -> Answer {
        match r.operation.name {
            "list" => {
                // Before the instances: a change in between is reported twice
                // rather than not at all.
                let cursor = self.changes.cursor();
                let records = storage(self.registry().list())?;
                let all: Vec<Value> = records.iter().map(|r| self.describe(r)).collect();
                Ok(json!({"instances": all, "cursor": cursor}))
            }
            "status" => self.status(&r.instance).await,
            "watch" => self.watch(&r).await,
            "metrics" => {
                let names = if r.instance.is_empty() {
                    storage(self.registry().list())?.into_iter().map(|r| r.iid).collect()
                } else {
                    vec![r.instance]
                };
                let mut samples = Vec::new();
                for name in names {
                    samples.extend(measures::samples(&self.status(&name).await?));
                }
                Ok(json!({"samples": samples, "text": measures::as_text(&samples)}))
            }
            "events" => {
                let limit = r.number("limit").unwrap_or(200);
                let registry = self.registry();
                // Events are stored by name, including after an instance is forgotten.
                let found = storage(registry.find(&r.instance))?;
                let name = found.as_ref().map_or(r.instance.as_str(), |record| &record.name);
                let events = registry.events(name, r.number("after"), limit);
                Ok(json!({"events": storage(events)?}))
            }
            "log" => {
                let record = self.find(&r.instance)?;
                let lines = r.number("lines").unwrap_or(50);
                self.ask_worker(&record, "log", json!({"module": r.text("module"), "lines": lines}))
                    .await
            }
            "graph" => {
                self.look_inside(&r.instance, "graph", json!({}), |store, configuration, _| {
                    let none = Default::default();
                    Ok(instance::graph(
                        store.cfg(),
                        configuration,
                        store.graph(),
                        store.limits(),
                        &none,
                    ))
                })
                .await
            }
            "history" => {
                let from_store = |store: &Store, _: &Configuration, _: &Library| {
                    Ok(json!({"configurations": instance::history(store)?}))
                };
                self.look_inside(&r.instance, "history", json!({}), from_store).await
            }
            "configuration" => self.configuration(&r.instance, r.number("version")).await,
            "actions" => {
                self.look_inside(
                    &r.instance,
                    "actions",
                    json!({}),
                    |store, configuration, library| {
                        let records = store.action_records(None, 100)?;
                        Ok(json!({"requests": records, "offered": configuration.actions(library)}))
                    },
                )
                .await
            }
            "operation" => self.operation(r.text("id")).await,
            "packages" => {
                let library = self.library()?;
                let all = library.iter().map(|p| json!(p.manifest)).collect::<Vec<_>>();
                Ok(json!({"packages": all}))
            }
            "validate" => self.validate(&r),
            "plan" => self.plan(&r).await,
            "operations" => {
                let codes: serde_json::Map<_, _> =
                    CODES.iter().map(|(code, text)| ((*code).into(), json!(text))).collect();
                Ok(json!({"operations": OPERATIONS, "codes": codes}))
            }
            "layout" => {
                let record = self.find(&r.instance)?;
                Ok(json!({"places": storage(self.registry().layout(&record.iid))?}))
            }
            "web-open" => {
                self.web()?.invite(if r.flag("read-only") { Right::Look } else { Right::Operate })
            }
            "web-sessions" => Ok(json!({"sessions": self.web()?.sessions()})),
            "web-close" => Ok(json!({"closed": self.web()?.close(r.text("session"))})),
            other => unreachable!("{other} is in the table"),
        }
    }

    fn web(&self) -> Checked<&web::Web> {
        self.web.as_ref().or_else(|reason| refuse("REFUSED", reason.clone()))
    }

    pub(crate) fn describe(&self, record: &Record) -> Value {
        let observed = self.observed.lock().expect("no panic while held");
        let seen = observed.get(&record.iid);
        json!({
            "name": record.name, "iid": record.iid, "root": record.root, "seq": record.seq,
            "wanted": if record.up { "running" } else { "stopped" },
            "blocked": record.blocked, "deployment": record.deployment,
            "observed": seen.map(|s| &s.state), "since": seen.map(|s| s.since),
            "observedMsAgo": seen.map(|s| s.looked.elapsed().as_millis() as u64),
        })
    }

    async fn status(self: &Arc<Self>, name: &str) -> Answer {
        let record = self.find(name)?;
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

    async fn watch(&self, r: &Request) -> Answer {
        let limit = Duration::from_secs(r.number("timeout").unwrap_or(25));
        let cursor =
            if r.has("after") { r.text("after").to_string() } else { self.changes.cursor() };
        match self.changes.after(&cursor, limit).await {
            Some(news) => Ok(json!({
                "cursor": news.cursor, "changed": news.changed, "removed": news.removed,
            })),
            None => refuse("STALE_CURSOR", "use the cursor in the answer to \"list\""),
        }
    }

    /// Asks the worker, or reads the database if nobody is working with it.
    async fn look_inside(
        &self,
        name: &str,
        op: &str,
        p: Value,
        from_store: impl FnOnce(&Store, &Configuration, &Library) -> dolly_host::Result<Value>,
    ) -> Answer {
        let record = self.find(name)?;
        let turn = self.turn(&record.iid);
        let turn = turn.lock().await;
        match self.observe(&record).await {
            Observed::Running { .. } => {
                drop(turn);
                self.ask_worker(&record, op, p).await
            }
            Observed::Stopped => {
                let library = self.library()?;
                let opened = host(Instance::open(&record.root))?;
                let store = host(opened.store())?;
                host(from_store(&store, &host(Configuration::read(&store))?, &library))
            }
            other => refuse("NOT_NOW", other.describe()),
        }
    }

    async fn configuration(&self, name: &str, version: Option<u64>) -> Answer {
        self.look_inside(name, "configuration", json!({"number": version}), |store, now, _| {
            match version.filter(|v| *v != store.cfg()) {
                None => Ok(json!({
                    "cfg": store.cfg(), "rev": store.graph().rev, "template": now.template,
                    "modules": now.modules,
                })),
                Some(v) => Ok(json!({"cfg": v, "template": instance::past_template(store, v)?})),
            }
        })
        .await
    }

    /// Problems are part of the answer, so that somebody who is still editing
    /// gets the rest of it as well.
    fn validate(&self, r: &Request) -> Answer {
        let library = self.library()?;
        let check = |template: &Template| -> dolly_config::Result<Value> {
            let plan = template.compile(&library, 1, &Default::default())?;
            let mut answer = json!({
                "valid": true, "modules": plan.modules, "graph": plan.graph,
            });
            if let Some(value) = r.args.get("deploy") {
                let deployment = deployment(value)
                    .map_err(|refusal| dolly_config::ConfigError(refusal.message))?;
                answer["grants"] = json!(deployment.bind(&plan, &library)?);
            }
            Ok(answer)
        };
        let (problem, loops) = match serde_json::from_value::<Template>(r.json("template")) {
            Err(e) => {
                return Ok(
                    json!({"valid": false, "problem": e.to_string(), "malformed": true, "loops": []}),
                );
            }
            Ok(template) => match check(&template) {
                Ok(answer) => return Ok(answer),
                Err(e) => (e.0, template.loops().unwrap_or_default()),
            },
        };
        Ok(json!({"valid": false, "problem": problem, "loops": loops}))
    }

    // ----- planning and applying -----

    async fn plan(&self, r: &Request) -> Answer {
        let record = self.find(&r.instance)?;
        if r.has("template") && r.has("version") {
            return refuse("BAD_FIELDS", "give a template or a version, not both");
        }
        let (template, current) = if r.has("template") {
            (r.json("template"), None)
        } else {
            let mut found = self.configuration(&record.iid, r.number("version")).await?;
            let current = if r.has("version") { None } else { found["cfg"].as_u64() };
            (found["template"].take(), current)
        };
        // Refused here with the place of the mistake, not by the worker.
        let typed: Template = parse(template.clone())?;
        let given = r.args.get("deploy").cloned();
        let given_deployment = given.as_ref().map(deployment).transpose()?;

        let turn = self.turn(&record.iid);
        let _turn = turn.lock().await;
        let record = self.find(&record.iid)?;
        let proposal = match self.observe(&record).await {
            Observed::Running { cfg, .. } => {
                let mut p = json!({"base": cfg, "template": template});
                if let Some(deployment) = &given_deployment {
                    p["deployment"] = json!(deployment);
                }
                self.ask_worker(&record, "plan", p).await?
            }
            Observed::Stopped => {
                let library = self.library()?;
                let opened = host(Instance::open(&record.root))?;
                let store = host(opened.store())?;
                let mut proposal = host(instance::propose(&store, &typed, &library))?;
                let before = deployment(&record.deployment)?;
                let after = given_deployment.unwrap_or_else(|| before.clone());
                host(proposal.compare_grants(&store, &library, &before, &after))?;
                json!(proposal)
            }
            other => return refuse("NOT_NOW", other.describe()),
        };
        let id = new_id("p");
        let base = proposal["base"].as_u64().unwrap_or_default();
        // A plan that should keep the current template must not restore one
        // that was replaced while we waited for the turn.
        if current.is_some_and(|cfg| cfg != base) {
            return refuse("STALE", "the configuration changed while preparing the plan");
        }
        if !proposal["packages"].is_object() {
            return refuse("STALE", "restart the worker before making a plan with this manager");
        }
        let plan = StoredPlan {
            iid: record.iid.clone(),
            seq: record.seq,
            base,
            template: template.clone(),
            packages: proposal["packages"].clone(),
            deployment: given,
        };
        let registry = self.registry();
        storage(registry.add_plan(&id, &plan))?;
        Ok(json!({
            "plan": id, "seq": record.seq, "expiresAt": registry.plan_expiry(),
            "needsConfirmation": !proposal["connections"].is_null(),
            "template": template, "proposal": proposal,
        }))
    }

    async fn apply(
        &self,
        record: &Record,
        r: &Request,
        request: &Value,
        plan: Option<&StoredPlan>,
    ) -> Answer {
        let plan = match plan {
            Some(plan) if plan.iid == record.iid => plan,
            _ => return refuse("NOT_FOUND", "there is no such plan, or it has expired"),
        };
        if plan.seq != record.seq {
            return refuse("STALE", "the instance has changed since the plan was made");
        }
        if !plan.packages.is_object() {
            return refuse("STALE", "the plan has no package versions, make a new plan");
        }
        let given = plan.deployment.as_ref().map(deployment).transpose()?;
        match self.observe(record).await {
            Observed::Running { epoch, .. } => {
                let within = r.number("within").unwrap_or(10);
                let mut args = json!({
                    "base": plan.base, "template": plan.template, "discard": r.flag("discard"),
                    "packages": plan.packages,
                    "connections": r.flag("connections"), "within": within,
                });
                if let Some(deployment) = &given {
                    args["deployment"] = json!(deployment);
                }
                let p = json!({"op": r.id, "epoch": epoch, "args": args});
                // Longer than the worker takes at most, so that the answer is
                // known in all but unusual cases.
                let patience = Duration::from_secs(within + 30);
                self.ask_worker_for(record, "configure", p, patience).await
            }
            Observed::Stopped => {
                let library = self.library()?;
                let template: Template = parse(plan.template.clone())?;
                let opened = host(Instance::open(&record.root))?;
                if opened.identity.iid != record.iid {
                    return refuse("STALE", "the directory contains another instance");
                }
                let store = host(opened.store())?;
                if store.cfg() != plan.base {
                    return refuse(
                        "STALE",
                        "the configuration has changed since the plan was made",
                    );
                }
                let proposed = host(instance::propose(&store, &template, &library))?;
                if json!(proposed.packages) != plan.packages {
                    return refuse("STALE", "the packages have changed since the plan was made");
                }
                for module in proposed.added.iter().chain(&proposed.releases) {
                    let version = &proposed.packages[module];
                    let installed = library.find(&version.package, Some(&version.release));
                    host(installed.and_then(|p| library.verify(p)).map_err(Into::into))?;
                }
                drop(store);
                let consent = instance::Consent {
                    base: plan.base,
                    connections: r.flag("connections"),
                    discard: r.flag("discard"),
                };
                let operation =
                    dolly_store::Operation { id: r.id.clone(), request: request.clone() };
                host(instance::apply(&opened, &template, &library, consent, Some(&operation)))
            }
            other => refuse("NOT_NOW", other.describe()),
        }
    }

    // ----- changing -----

    async fn repeat(&self, id: &str, by: &str, request: &Value, known: StoredOperation) -> Answer {
        if known.request != *request || known.by != by {
            return refuse("OP_CONFLICT", "this operation id was used for another request");
        }
        if known.state == "rejected" {
            let code = known.result["code"].as_str().unwrap_or_default();
            let message = known.result["message"].as_str().unwrap_or_default();
            return refusal(code, message);
        }
        if known.state == "accepted" {
            return refuse("NOT_NOW", "the manager is still carrying out this operation");
        }
        let answer = self.operation(id).await?;
        if answer["state"] == "unknown" {
            return refuse("UNKNOWN", "the outcome of this operation is still unknown");
        }
        Ok(answer)
    }

    async fn change(self: &Arc<Self>, operator: &Operator, r: Request) -> Answer {
        let command = r.operation.name;
        let mut request = json!({"cmd": command, "instance": r.instance, "args": r.args});
        if let Some(seq) = r.seq {
            request["seq"] = seq.into();
        }
        let is_new = matches!(command, "create" | "register");
        let key =
            if is_new { Ok(r.instance.clone()) } else { self.find(&r.instance).map(|r| r.iid) };
        let turn = key.as_ref().ok().map(|key| self.turn(key));
        let _turn = match &turn {
            Some(turn) => Some(turn.lock().await),
            None => None,
        };
        // Check after waiting so concurrent retries see the final outcome.
        // Even an instance that has been forgotten can have a stored result.
        let known = storage(self.registry().operation(&r.id))?;
        if let Some(known) = known {
            // Reproduce the old comparison only for receipts that predate
            // recording this condition. Replaying never changes the instance.
            if !known.records_seq && known.request.get("seq").is_none() {
                request.as_object_mut().expect("an object").remove("seq");
            }
            return self.repeat(&r.id, &operator.name, &request, known).await;
        }
        let key = key?;
        let record = if is_new { None } else { Some(self.find(&key)?) };
        if let (Some(seq), Some(record)) = (r.seq, &record)
            && seq != record.seq
        {
            return refuse("STALE", format!("the instance is at seq {}, not {seq}", record.seq));
        }
        if command == "arrange" {
            // Neither a change of the instance nor worth remembering.
            let iid = &record.expect("exists").iid;
            storage(self.registry().set_layout(iid, &r.json("places")))?;
            return Ok(json!({"op": r.id, "state": "applied", "result": {}}));
        }
        if matches!(command, "start" | "stop" | "restart" | "deploy") {
            if command == "deploy" {
                deployment(&r.json("deploy"))?;
            }
            let record = record.expect("an existing instance");
            storage(self.registry().intend(&record, &operator.name, &r.id, &request))?;
            self.look_at(&record.iid).await;
            return self.operation(&r.id).await;
        }
        let name = record.as_ref().map_or(r.instance.as_str(), |record| &record.name);
        let plan =
            if command == "apply" { storage(self.registry().plan(r.text("plan")))? } else { None };
        // A worker's receipt cannot prove that the manager also stored
        // a deployment. Keep the outcome unknown if interrupted in between.
        let worker_iid = match command {
            "forget" => None,
            "apply" if plan.as_ref().is_none_or(|p| p.deployment.is_some()) => None,
            _ => record.as_ref().map(|r| r.iid.as_str()),
        };
        storage(self.registry().accept(&operator.name, &r.id, name, &request, worker_iid))?;
        let outcome = match &record {
            None if command == "create" => self.create(&r),
            None => self.register(&r),
            Some(record) if command == "apply" => {
                self.apply(record, &r, &request, plan.as_ref()).await
            }
            Some(record) => self.change_one(record, &r).await,
        };
        let (state, result) = match &outcome {
            Ok(result) => (result_state(command, result), result.clone()),
            Err(e) if e.code == "UNKNOWN" => ("unknown", Value::Null),
            Err(e) => ("rejected", json!({"code": e.code, "message": e.message})),
        };
        let saved = match &plan {
            Some(StoredPlan { iid, deployment: Some(deployment), .. }) if outcome.is_ok() => {
                self.registry().conclude_deployment(&r.id, &result, iid, deployment)
            }
            _ => self.registry().conclude(&r.id, state, &result),
        };
        if let Err(e) = saved {
            let _ = self.registry().conclude(&r.id, "unknown", &Value::Null);
            return refuse("UNKNOWN", format!("the manager could not save the outcome: {e}"));
        }
        if let Err(e) = &outcome {
            let detail = json!({"op": r.id, "cmd": command, "code": e.code});
            storage(self.registry().event_by(&operator.name, name, "refused", &detail))?;
        }
        let now = storage(self.registry().find(name))?;
        match now {
            Some(record) => self.look_at(&record.iid).await,
            None if command == "forget" => self.changes.remove(&key),
            None => {}
        }
        outcome?;
        if state == "unknown" {
            return refuse("UNKNOWN", "the worker did not confirm the module change");
        }
        self.operation(&r.id).await
    }

    async fn change_one(&self, record: &Record, r: &Request) -> Answer {
        match r.operation.name {
            "forget" => {
                if record.up || self.observe(record).await != Observed::Stopped {
                    return refuse("NEEDS_STOP", "stop the instance first");
                }
                storage(self.registry().remove(record))?;
                Ok(json!({"root": record.root}))
            }
            command => {
                let Observed::Running { epoch, .. } = self.observe(record).await else {
                    return refuse("NOT_RUNNING", format!("{} is not running", record.name));
                };
                let args = match command {
                    "pause" | "resume" => json!({"modules": r.json("modules")}),
                    "refill" => json!({"budget": r.json("budget"), "members": r.json("members")}),
                    "action" => {
                        let values = if r.has("set") { r.json("set") } else { json!({}) };
                        json!({"module": r.json("module"), "action": r.json("action"),
                               "values": values, "within": r.json("within")})
                    }
                    "restart-module" | "quarantine-module" => {
                        let generation = match r.number("gen") {
                            Some(generation) => generation,
                            None => self.generation(record, r.text("module")).await?,
                        };
                        json!({"module": r.json("module"), "gen": generation})
                    }
                    other => unreachable!("{other} is in the table"),
                };
                let p = json!({"op": r.id, "epoch": epoch, "args": args});
                self.ask_worker(record, command, p).await
            }
        }
    }

    /// The number of the module's current process.
    async fn generation(&self, record: &Record, module: &str) -> Checked<u64> {
        let status = self.ask_worker(record, "status", json!({})).await?;
        match status["modules"][module]["gen"].as_u64() {
            Some(generation) => Ok(generation),
            None => refuse("NOT_FOUND", format!("there is no module {module:?}")),
        }
    }

    fn create(&self, r: &Request) -> Answer {
        self.check_name(&r.instance)?;
        let deploy = r.json("deploy");
        let deployed = deployment(&deploy)?;
        let template: Template = parse(r.json("template"))?;
        let library = self.library()?;
        let plan = template.compile(&library, 1, &Default::default());
        host(plan.and_then(|plan| deployed.bind(&plan, &library)).map_err(Into::into))?;
        let root = self.home.join("manager/instances").join(&r.instance);
        let created = host(instance::init(&root, &template, &library))?;
        let iid = created["iid"].as_str().expect("set by init");
        storage(self.registry().add(iid, &r.instance, &root, &deploy))?;
        Ok(json!({"iid": iid, "root": root}))
    }

    fn register(&self, r: &Request) -> Answer {
        self.check_name(&r.instance)?;
        let deploy = r.json("deploy");
        deployment(&deploy)?;
        let given = Path::new(r.text("root"));
        if !given.is_absolute() {
            return refuse("BAD_FIELDS", "\"root\" must begin with /");
        }
        let root = given
            .canonicalize()
            .or_else(|e| refuse("REFUSED", format!("{}: {e}", given.display())))?;
        let identity = host(instance::read_identity(&root))?;
        if storage(self.registry().find(&identity.iid))?.is_some() {
            return refuse("REFUSED", "this instance is already registered");
        }
        storage(self.registry().add(&identity.iid, &r.instance, &root, &deploy))?;
        Ok(json!({"iid": identity.iid, "root": root}))
    }

    fn check_name(&self, name: &str) -> Checked<()> {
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

    // ----- results -----

    /// Recover a receipt only from the instance that was asked, even after
    /// deregistration and reuse of its name by another instance.
    async fn recorded_result(&self, iid: &str, id: &str, request: &Value) -> Option<Value> {
        let record = self.find(iid).ok()?;
        if record.iid != iid {
            return None;
        }
        match self.observe(&record).await {
            Observed::Running { .. } => {
                let found = self.ask_worker(&record, "operation", json!({"op": id})).await.ok()?;
                (found["found"] == true).then(|| found["result"].clone())
            }
            Observed::Stopped => {
                let opened = Instance::open(&record.root).ok()?;
                if opened.identity.iid != iid {
                    return None;
                }
                let (saved, result) = opened.store().ok()?.operation(id).ok()??;
                // Offline changes save the manager's request. A running
                // worker calls the same operation configure, with expanded arguments.
                if saved["cmd"] == "apply" {
                    return (saved == *request).then_some(result);
                }
                let command = if request["cmd"] == "apply" {
                    "configure"
                } else {
                    request["cmd"].as_str()?
                };
                (saved["cmd"] == command).then_some(result)
            }
            _ => None,
        }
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
        let command = stored.request["cmd"].as_str().unwrap_or_default();
        if state == "unknown"
            && let Some(iid) = &stored.worker_iid
            && let Some(found) = self.recorded_result(iid, id, &stored.request).await
        {
            state = result_state(command, &found).into();
            result = found;
            if state != "unknown" {
                storage(self.registry().conclude(id, &state, &result))?;
            }
        }
        if state == "applied"
            && matches!(command, "start" | "stop" | "restart")
            && let Some(record) = &record
        {
            // Whether the intent has come true can only be seen.
            let observed = self.observed.lock().expect("no panic while held");
            let seen = observed.get(&record.iid).map(|s| s.state.clone());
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
        Ok(json!({
            "op": id, "by": stored.by, "state": state, "result": result, "request": stored.request,
        }))
    }

    // ----- workers and packages -----

    /// Calls the worker of a running instance.
    pub(crate) async fn ask_worker(&self, record: &Record, op: &str, p: Value) -> Answer {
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
            CallError::Refused { code, message } => refusal(&code, &message),
            CallError::Unreachable(_) => {
                refuse("NOT_RUNNING", format!("instance {} is not running", record.name))
            }
            CallError::Unknown(m) => refuse("UNKNOWN", m),
        })
    }

    fn library(&self) -> Checked<Library> {
        host(Library::open(&self.home.join("packages")).map_err(Into::into))
    }
}

fn refusal(code: &str, message: &str) -> Answer {
    match CODES.iter().find(|(known, _)| *known == code) {
        Some((code, _)) => refuse(code, message),
        None => refuse("REFUSED", format!("{code}: {message}")),
    }
}
