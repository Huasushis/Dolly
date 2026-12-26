//! Commands that go through the manager.

use crate::commands::{Context, runtime, text};
use clap::Subcommand;
use dolly_host::client::{self, CallError};
use dolly_host::{HostError, Result, new_id};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Subcommand)]
pub enum InstanceCommand {
    /// Create an instance in the manager's directory.
    Create {
        name: String,
        template: PathBuf,
        /// Deployment file for its runs.
        #[arg(long, value_name = "FILE")]
        deploy: Option<PathBuf>,
    },
    /// Let the manager take care of an existing instance directory.
    Register {
        name: String,
        root: PathBuf,
        /// Deployment file for its runs.
        #[arg(long, value_name = "FILE")]
        deploy: Option<PathBuf>,
    },
    /// Remove a stopped instance from the manager. Its directory stays.
    Forget { name: String },
    /// Show all instances: what they should do and what they do.
    List,
    /// Show one instance with its modules, queues and counters.
    Status { name: String },
    /// Start an instance and keep it running.
    Start(Waiting),
    /// Stop an instance. Unprocessed messages stay for the next start.
    Stop(Waiting),
    /// Replace the current run by a new one.
    Restart(Waiting),
    /// Stop exchanging messages. Modules keep running.
    Pause {
        name: String,
        /// Only these modules.
        #[arg(long = "module", value_name = "MODULE")]
        modules: Vec<String>,
    },
    /// Exchange messages again.
    Resume {
        name: String,
        #[arg(long = "module", value_name = "MODULE")]
        modules: Vec<String>,
    },
    /// Allow a feedback loop to send further messages.
    Refill {
        name: String,
        budget: u64,
        /// The modules of the loop, exactly as in the template.
        #[arg(required = true)]
        members: Vec<String>,
    },
    /// Set the deployment file for the next start.
    Deploy {
        name: String,
        /// Leave out to remove it.
        file: Option<PathBuf>,
    },
    /// Show what a new template would change, and prepare the change.
    Plan { name: String, template: PathBuf },
    /// Carry out a planned change.
    Apply {
        name: String,
        plan: String,
        /// Allow the change to add or remove modules and connections.
        #[arg(long)]
        connections: bool,
        /// Give up if messages on connections that go away are not consumed in
        /// this time.
        #[arg(long, value_name = "SECONDS", default_value_t = 10)]
        within: u64,
        /// Lose such messages instead of waiting.
        #[arg(long)]
        discard: bool,
    },
    /// Replace the process of one module, also after it was quarantined.
    RestartModule { name: String, module: String },
    /// End the process of one module and keep it ended.
    QuarantineModule { name: String, module: String },
    /// Show the latest diagnostic output of a module.
    Log {
        name: String,
        module: String,
        #[arg(long, default_value_t = 50)]
        lines: usize,
    },
    /// Show what happened to the instances.
    Events {
        /// Only events after this number.
        #[arg(long, default_value_t = 0)]
        after: i64,
    },
    /// Look up the result of an earlier operation.
    Operation { op: String },
}

#[derive(clap::Args)]
pub struct Waiting {
    name: String,
    /// Return as soon as the manager has accepted the request.
    #[arg(long)]
    no_wait: bool,
    /// Fail if the instance was changed since this `seq`.
    #[arg(long)]
    seq: Option<u64>,
    /// Identify the operation yourself, to repeat it safely.
    #[arg(long)]
    op: Option<String>,
}

struct Manager<'a> {
    c: &'a Context,
    runtime: tokio::runtime::Runtime,
}

impl Manager<'_> {
    fn call(&self, op: &str, p: Value) -> Result<Value> {
        let socket = dolly_manager::socket(&self.c.home);
        let within = p["args"]["within"].as_u64().unwrap_or(0).min(600);
        let answer = client::call(&socket, op, p, Duration::from_secs(60 + within));
        self.runtime.block_on(answer).map_err(|e| match e {
            CallError::Unreachable(e) => {
                HostError(format!("the manager is not running ({e}); start it with: dolly manager"))
            }
            other => other.into(),
        })
    }

    /// Carries out an operation. If the answer gets lost, its result can be
    /// looked up under the printed identifier.
    fn change(&self, command: &str, name: &str, args: Value) -> Result<Value> {
        self.change_as(new_id("o"), command, name, None, args)
    }

    fn change_as(
        &self,
        op: String,
        command: &str,
        name: &str,
        seq: Option<u64>,
        args: Value,
    ) -> Result<Value> {
        let mut p = json!({"op": op, "instance": name, "args": args});
        if let Some(seq) = seq {
            p["seq"] = seq.into();
        }
        self.call(command, p).map_err(|e| {
            HostError(format!("{e}\nTo look up the result: dolly instance operation {op}"))
        })
    }

    fn report(&self, done: &Value, message: &str) {
        self.c.show(done, || println!("{message}"));
    }
}

fn read(file: Option<&Path>) -> Result<Value> {
    Ok(file.map(dolly_config::read).transpose()?.unwrap_or_default())
}

fn some(modules: Vec<String>) -> Value {
    if modules.is_empty() { json!({}) } else { json!({"modules": modules}) }
}

pub fn execute(c: &Context, command: InstanceCommand) -> Result<()> {
    let m = Manager { c, runtime: runtime()? };
    match command {
        InstanceCommand::Create { name, template, deploy } => {
            let template: Value = dolly_config::read(&template)?;
            let args = json!({"template": template, "deployment": read(deploy.as_deref())?});
            let done = m.change("create", &name, args)?;
            m.report(&done, &format!("created {name}"));
        }
        InstanceCommand::Register { name, root, deploy } => {
            let root = std::path::absolute(&root)
                .map_err(|e| HostError(format!("{}: {e}", root.display())))?;
            let args = json!({"root": root, "deployment": read(deploy.as_deref())?});
            let done = m.change("register", &name, args)?;
            m.report(&done, &format!("registered {name}"));
        }
        InstanceCommand::Forget { name } => {
            let done = m.change("forget", &name, json!({}))?;
            let root = text(&done["result"]["root"]);
            m.report(&done, &format!("forgot {name}, its directory is still {root}"));
        }
        InstanceCommand::List => {
            let list = m.call("list", json!({}))?;
            c.show(&list, || {
                println!("{:<20} {:<9} {:<12} DIRECTORY", "NAME", "WANTED", "OBSERVED");
                for i in list["instances"].as_array().into_iter().flatten() {
                    let (name, wanted) = (text(&i["name"]), text(&i["wanted"]));
                    println!("{name:<20} {wanted:<9} {:<12} {}", observed(i), text(&i["root"]));
                }
            });
        }
        InstanceCommand::Status { name } => {
            let status = m.call("status", json!({"instance": name}))?;
            c.show(&status, || print_status(&status));
        }
        InstanceCommand::Start(w) => wait_for(&m, "start", w)?,
        InstanceCommand::Stop(w) => wait_for(&m, "stop", w)?,
        InstanceCommand::Restart(w) => wait_for(&m, "restart", w)?,
        InstanceCommand::Pause { name, modules } => {
            let done = m.change("pause", &name, some(modules))?;
            m.report(&done, "paused");
        }
        InstanceCommand::Resume { name, modules } => {
            let done = m.change("resume", &name, some(modules))?;
            m.report(&done, "resumed");
        }
        InstanceCommand::Refill { name, budget, members } => {
            let args = json!({"members": members, "budget": budget});
            let done = m.change("refill", &name, args)?;
            m.report(&done, "refilled");
        }
        InstanceCommand::Deploy { name, file } => {
            let args = json!({"deployment": read(file.as_deref())?});
            let done = m.change("deploy", &name, args)?;
            m.report(&done, "stored, effective at the next start");
        }
        InstanceCommand::Plan { name, template } => {
            let template: Value = dolly_config::read(&template)?;
            let plan = m.call("plan", json!({"instance": name, "template": template}))?;
            c.show(&plan, || {
                println!("{:#}", plan["proposal"]);
                println!("carry it out: dolly instance apply {name} {}", text(&plan["plan"]));
            });
        }
        InstanceCommand::Apply { name, plan, connections, within, discard } => {
            let args = json!({
                "plan": plan, "connections": connections, "within": within, "discard": discard,
            });
            let done = m.change("apply", &name, args)?;
            let version = &done["result"]["cfg"];
            m.report(&done, &format!("configuration is now at version {version}"));
        }
        InstanceCommand::RestartModule { name, module } => {
            let done = one_module(&m, "restart-module", &name, &module)?;
            m.report(&done, "restarting");
        }
        InstanceCommand::QuarantineModule { name, module } => {
            let done = one_module(&m, "quarantine-module", &name, &module)?;
            m.report(&done, "ended");
        }
        InstanceCommand::Log { name, module, lines } => {
            let p = json!({"instance": name, "module": module, "lines": lines});
            let log = m.call("log", p)?;
            c.show(&log, || {
                let lines = log["lines"].as_array().into_iter().flatten();
                lines.for_each(|l| println!("{}", text(l)));
            });
        }
        InstanceCommand::Events { after } => {
            let events = m.call("events", json!({"after": after}))?;
            c.show(&events, || {
                for e in events["events"].as_array().into_iter().flatten() {
                    let detail = if e["detail"].is_null() { "" } else { &e["detail"].to_string() };
                    let (instance, kind) = (text(&e["instance"]), text(&e["kind"]));
                    println!("{:>6} {} {instance:<20} {kind:<12} {detail}", e["id"], e["at"]);
                }
            });
        }
        InstanceCommand::Operation { op } => {
            println!("{:#}", m.call("operation", json!({"op": op}))?);
        }
    }
    Ok(())
}

fn observed(instance: &Value) -> &str {
    if instance["blocked"].is_string() {
        return "blocked";
    }
    match text(&instance["observed"]["state"]) {
        "" => "unknown",
        "running" if instance["observed"]["ready"] != true => "starting",
        state => state,
    }
}

fn one_module(m: &Manager, command: &str, name: &str, module: &str) -> Result<Value> {
    let status = m.call("status", json!({"instance": name}))?;
    let generation = &status["worker"]["modules"][module]["gen"];
    if generation.is_null() {
        return Err(HostError(format!("{name} is not running or has no module {module:?}")));
    }
    m.change(command, name, json!({"module": module, "gen": generation}))
}

/// Three things happen one after the other: the manager stores the request,
/// acts on it, and sees the result.
fn wait_for(m: &Manager, command: &str, w: Waiting) -> Result<()> {
    let op = w.op.unwrap_or_else(|| new_id("o"));
    let mut done = m.change_as(op.clone(), command, &w.name, w.seq, json!({}))?;
    let started = Instant::now();
    while !w.no_wait && text(&done["state"]) == "applying" {
        if started.elapsed() > Duration::from_secs(60) {
            let hint = format!("dolly instance status {}", w.name);
            return Err(HostError(format!("accepted, but not done after a minute; see: {hint}")));
        }
        std::thread::sleep(Duration::from_millis(50));
        done = m.call("operation", json!({"op": op}))?;
    }
    if text(&done["state"]) == "blocked" {
        let status = m.call("status", json!({"instance": w.name}))?;
        let log = PathBuf::from(text(&status["root"])).join("state/logs/worker.log");
        let reason = text(&status["blocked"]);
        return Err(HostError(format!("{} {reason}; see {}", w.name, log.display())));
    }
    m.report(&done, text(&done["state"]));
    Ok(())
}

fn print_status(s: &Value) {
    println!("{} should be {} and is {}", text(&s["name"]), text(&s["wanted"]), observed(s));
    println!("  directory {}", text(&s["root"]));
    println!("  identity  {}, seq {}", text(&s["iid"]), s["seq"]);
    for reason in [&s["blocked"], &s["observed"]["reason"]] {
        if let Some(reason) = reason.as_str() {
            println!("  because   {reason}");
        }
    }
    let w = &s["worker"];
    if w.is_null() {
        return;
    }
    println!(
        "  run       {}, configuration {}, connections {}",
        text(&w["epoch"]),
        w["cfg"],
        w["rev"]
    );
    println!(
        "  {:<20} {:<12} {:>10} {:>10}  WAITING INPUTS",
        "MODULE", "PHASE", "PROCESS", "VERSION"
    );
    for (name, module) in w["modules"].as_object().into_iter().flatten() {
        let paused = w["paused"].as_array().is_some_and(|p| p.iter().any(|x| x == name));
        let phase = format!("{}{}", text(&module["phase"]), if paused { ", paused" } else { "" });
        let ready: Vec<&str> = module["ready"].as_array().into_iter().flatten().map(text).collect();
        println!(
            "  {name:<20} {phase:<12} {:>10} {:>10}  {}",
            module["pid"],
            module["v"],
            ready.join(", ")
        );
        if let Some(error) = module["error"].as_str() {
            println!("    last failure: {error}");
        }
    }
}
