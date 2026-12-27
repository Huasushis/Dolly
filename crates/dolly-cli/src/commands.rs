//! What each command does.

use crate::managed;
use crate::{Cli, Command, Language, ModuleCommand, PackageCommand, RunArguments};
use dolly_config::{Deployment, Library, Template};
use dolly_host::worker::{self, Options, Report, StopReason};
use dolly_host::{HostError, Result, client, instance, process, testing};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use tokio::signal::unix::{SignalKind, signal};

pub struct Context {
    pub home: PathBuf,
    pub json: bool,
}

impl Context {
    fn packages(&self) -> PathBuf {
        self.home.join("packages")
    }

    fn library(&self) -> Result<Library> {
        Ok(Library::open(&self.packages())?)
    }

    /// Prints the JSON form, or what `text` prints.
    pub fn show(&self, value: &Value, text: impl FnOnce()) {
        if self.json { println!("{value:#}") } else { text() }
    }
}

fn default_home() -> Result<PathBuf> {
    let absolute =
        |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    absolute("XDG_DATA_HOME")
        .or_else(|| absolute("HOME").map(|h| h.join(".local/share")))
        .map(|p| p.join("dolly"))
        .ok_or_else(|| HostError("set DOLLY_HOME or HOME".into()))
}

pub fn execute(cli: Cli) -> Result<ExitCode> {
    let home = cli.home.map_or_else(default_home, Ok)?;
    let c = Context { home, json: cli.json };
    match cli.command {
        Command::Module(m) => return module(&c, m),
        Command::Package(p) => package(&c, p)?,
        Command::Plan { template, deploy } => plan(&c, &template, deploy.as_deref())?,
        Command::Diff { old, new } => diff(&c, &old, &new)?,
        Command::Init { root, template } => {
            let created = instance::init(&root, &dolly_config::read(&template)?, &c.library()?)?;
            c.show(&created, || {
                println!("created {} as {}", root.display(), text(&created["iid"]));
            });
        }
        Command::Run(arguments) => return run(&c, arguments),
        Command::Inspect { root } => {
            let summary = instance::Instance::open(&root)?.summary()?;
            println!("{summary:#}");
        }
        Command::Clone { source, target, label } => {
            let created = instance::clone(&source, &target, &label, &c.library()?)?;
            c.show(&created, || {
                println!("created {} as {}", target.display(), text(&created["iid"]));
            });
        }
        Command::Apply { root, template, base, connections, discard, dry_run } => {
            let template: Template = dolly_config::read(&template)?;
            let opened = instance::Instance::open(&root)?;
            let library = c.library()?;
            if dry_run {
                let proposal = instance::propose(&opened.store()?, &template, &library)?;
                println!("{:#}", serde_json::to_value(&proposal).expect("serializes"));
            } else {
                let consent = instance::Consent { base, connections, discard };
                let result = instance::apply(&opened, &template, &library, consent, None)?;
                c.show(&result, || println!("configuration is now at version {}", result["cfg"]));
            }
        }
        Command::Manager { confinement } => {
            let home = c.home.display();
            let ready = |how: &str| {
                eprintln!("dolly: manager ready in {home}, starts instances {how}");
            };
            let unconfined = confinement.unconfined;
            let manager = dolly_manager::run(&c.home, unconfined, interrupted(), ready);
            runtime()?.block_on(manager)?;
        }
        Command::Instance(command) => managed::execute(&c, command)?,
        Command::Web(command) => managed::web(&c, &command)?,
        Command::Adopt { root } => {
            let identity = instance::adopt(&root)?;
            c.show(&json!({"iid": identity.iid}), || println!("adopted {}", identity.iid));
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn interrupted() {
    let mut interrupt = signal(SignalKind::interrupt()).expect("signals are available");
    let mut terminate = signal(SignalKind::terminate()).expect("signals are available");
    tokio::select! { _ = interrupt.recv() => {}, _ = terminate.recv() => {} }
}

pub fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn module(c: &Context, command: ModuleCommand) -> Result<ExitCode> {
    match command {
        ModuleCommand::Check { directory } => {
            let package = dolly_config::library::inspect(&directory)?;
            let m = &package.manifest;
            let value = json!({"package": m.name, "release": m.release, "digest": package.digest});
            c.show(&value, || println!("{} {} is valid", m.name, m.release));
        }
        ModuleCommand::New { directory, language, name } => {
            crate::scaffold::create(&directory, language, name.as_deref())?;
            c.show(&json!({"created": directory}), || {
                let d = directory.display();
                match language {
                    Language::Rust => println!("created {d}\nbuild it: sh {d}/build.sh"),
                    _ => println!("created {d}\ntry it: dolly module test {d}"),
                }
            });
        }
        ModuleCommand::Test { directory, only, verbose, confinement } => {
            let unconfined = confinement.unconfined;
            return test(c, &directory, only.as_deref(), verbose, unconfined);
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn test(
    c: &Context,
    directory: &Path,
    only: Option<&str>,
    verbose: bool,
    unconfined: bool,
) -> Result<ExitCode> {
    process::adopt_orphans();
    let package = dolly_config::library::inspect(directory)?;
    let mut cases = testing::cases(directory)?;
    cases.retain(|(name, _)| only.is_none_or(|o| name.contains(o)));
    if cases.is_empty() {
        return Err(HostError(format!("no test cases in {}", directory.join("tests").display())));
    }
    let mut results = Vec::new();
    let mut failed = 0;
    for (name, case) in &cases {
        let outcome = runtime()?.block_on(testing::run(&package, case, false, unconfined));
        let outcome = outcome.map_err(|e| HostError(format!("case {name}: {e}")))?;
        let failure = outcome.failure.as_ref();
        failed += usize::from(failure.is_some());
        results.push(json!({
            "case": name, "passed": failure.is_none(),
            "step": failure.and_then(|f| f.step), "message": failure.map(|f| &f.message),
            "log": outcome.log,
        }));
        if c.json {
            continue;
        }
        match failure {
            None => println!("pass  {name}"),
            Some(f) => {
                let step = f.step.map(|s| format!("step {s}: ")).unwrap_or_default();
                println!("FAIL  {name}\n      {step}{}", f.message.replace('\n', "\n      "));
            }
        }
        if failure.is_some() || verbose {
            outcome.log.iter().for_each(|line| println!("      | {line}"));
        }
    }
    c.show(&json!(results), || println!("{} passed, {failed} failed", cases.len() - failed));
    Ok(if failed == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

fn package(c: &Context, command: PackageCommand) -> Result<()> {
    let mut library = c.library()?;
    match command {
        PackageCommand::Install { directories } => {
            let mut installed = Vec::new();
            for directory in &directories {
                let p = library.install(directory)?;
                installed.push(json!({
                    "package": p.manifest.name, "release": p.manifest.release, "digest": p.digest,
                    "asks": asks(&p.manifest),
                }));
            }
            c.show(&json!(installed), || {
                for p in &installed {
                    println!("installed {} {}", text(&p["package"]), text(&p["release"]));
                    let asks = p["asks"].as_array().expect("made above");
                    asks.iter().for_each(|a| println!("  {}", text(a)));
                }
            });
        }
        PackageCommand::List => {
            let entries: Vec<Value> = library
                .iter()
                .map(|p| {
                    let m = &p.manifest;
                    json!({"package": m.name, "release": m.release, "summary": m.summary,
                           "in": m.ports.inputs, "out": m.ports.outputs, "digest": p.digest})
                })
                .collect();
            c.show(&json!(entries), || {
                for p in library.iter() {
                    let m = &p.manifest;
                    println!("{:<24} {:<10} {}", m.name, m.release, m.summary);
                }
            });
        }
        PackageCommand::Remove { name, release } => {
            library.remove(&name, &release)?;
            c.show(&json!({"removed": {"package": name, "release": release}}), || {
                println!("removed {name} {release}");
            });
        }
    }
    Ok(())
}

/// What a package cannot do without an entry in a deployment file, in words.
fn asks(m: &dolly_config::Manifest) -> Vec<String> {
    let when = |required: bool| if required { "needs" } else { "can use" };
    let about = |d: &str| if d.is_empty() { String::new() } else { format!(": {d}") };
    let mut all = Vec::new();
    for (role, s) in &m.services {
        all.push(format!("{} a service {role:?} ({})", when(s.required), s.protocol));
    }
    for (role, f) in &m.folders {
        let how = if f.write { "read and write" } else { "read" };
        all.push(format!(
            "{} a folder {role:?} to {how}{}",
            when(f.required),
            about(&f.description)
        ));
    }
    for (role, s) in &m.secrets {
        all.push(format!("{} a secret {role:?}{}", when(s.required), about(&s.description)));
    }
    for (role, l) in &m.listeners {
        all.push(format!("{} an address to accept connections, {role:?}", when(l.required)));
    }
    if m.network {
        all.push("needs unrestricted access to the network and to this machine's ports".into());
    }
    all
}

fn deployment(file: Option<&Path>) -> Result<Deployment> {
    Ok(file.map(dolly_config::read).transpose()?.unwrap_or_default())
}

fn plan(c: &Context, template: &Path, deploy: Option<&Path>) -> Result<()> {
    let library = c.library()?;
    let template: Template = dolly_config::read(template)?;
    let plan = template.compile(&library, 1, &BTreeMap::new())?;
    let bindings = deployment(deploy)?.bind(&plan, &library)?;
    let routes = dolly_graph::compile(&plan.graph).expect("checked by the template").routes;
    let value = json!({"modules": plan.modules, "graph": plan.graph, "grants": bindings});
    c.show(&value, || {
        for (name, m) in &plan.modules {
            let values = serde_json::to_string(&m.values).expect("serializes");
            println!("{name}: {} {} {values}", m.package, m.release);
            let grants = &bindings[name];
            for (role, s) in &grants.services {
                let place = match (&s.path, &s.host, s.port) {
                    (Some(path), _, _) => path.clone(),
                    (_, Some(host), Some(port)) if host.contains(':') => format!("[{host}]:{port}"),
                    (_, host, port) => {
                        format!("{}:{}", host.as_deref().unwrap_or(""), port.unwrap_or(0))
                    }
                };
                println!("  service {role} ({}) at {place}", s.protocol);
            }
            for (role, f) in &grants.folders {
                let how = if f.write { "reads and writes" } else { "reads" };
                println!("  folder {role}: {how} {}", f.path.display());
            }
            for (role, path) in &grants.secrets {
                println!("  secret {role} from {}", path.display());
            }
            for (role, l) in &grants.listeners {
                println!("  accepts connections for {role} at {}", SocketAddr::new(l.host, l.port));
            }
            if grants.network {
                println!("  may use the network of this machine without restriction");
            }
        }
        for (output, hubs) in &routes {
            for hub in hubs {
                println!("{output} -> {hub} -> {}", plan.graph.hubs[hub].to.join(", "));
            }
        }
        for entry in &plan.graph.feedback {
            let members = entry.members.join(", ");
            match entry.policy {
                dolly_graph::LoopPolicy::Budget(n) => {
                    println!("Loop {members} has a budget of {n} publications")
                }
                dolly_graph::LoopPolicy::Pace(p) => println!(
                    "Loop {members} earns one publication every {} ms, burst up to {}",
                    p.period_ms, p.burst
                ),
            }
        }
    });
    Ok(())
}

fn diff(c: &Context, old: &Path, new: &Path) -> Result<()> {
    let library = c.library()?;
    let compile = |file: &Path, rev| -> Result<_> {
        let template: Template = dolly_config::read(file)?;
        Ok(template.compile(&library, rev, &BTreeMap::new())?.graph)
    };
    let difference = dolly_graph::compare(&compile(old, 1)?, &compile(new, 2)?)
        .map_err(|e| HostError(e.to_string()))?;
    println!("{:#}", serde_json::to_value(&difference).expect("serializes"));
    Ok(())
}

pub fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| HostError(format!("cannot start: {e}")))
}

fn run(c: &Context, arguments: RunArguments) -> Result<ExitCode> {
    process::adopt_orphans();
    let library = c.library()?;
    let root = arguments
        .root
        .canonicalize()
        .map_err(|e| HostError(format!("{}: {e}", arguments.root.display())))?;
    let opened = instance::Instance::open_soon(&root)?;
    let runtime = runtime()?;
    if let (Some(manager), Some(epoch)) = (&arguments.manager, &arguments.epoch) {
        // The directory is locked but untouched. If the manager has given up
        // on this run in the meantime, end without any effect.
        let p = json!({"iid": opened.identity.iid, "epoch": epoch});
        let claim = client::call(manager, "claim", p, Duration::from_secs(10));
        runtime.block_on(claim).map_err(|e| HostError(format!("the manager says {e}")))?;
    }
    let options = Options {
        deployment: deployment(arguments.deploy.as_deref())?,
        until_idle: arguments.until_idle,
        deadline: arguments.deadline,
        echo_logs: !arguments.quiet,
        epoch: arguments.epoch,
        unconfined: arguments.confinement.unconfined,
        delegated: arguments.delegated,
        observer: None,
    };
    let report = runtime.block_on(async {
        let quiet = arguments.quiet;
        let ready = move |epoch: &str| {
            if !quiet {
                eprintln!("dolly: ready, run {epoch}");
            }
        };
        worker::run(opened, library, options, interrupted(), ready).await
    })?;
    c.show(&serde_json::to_value(&report).expect("serializes"), || print_report(&report));
    Ok(if report.is_clean() { ExitCode::SUCCESS } else { ExitCode::from(3) })
}

fn print_report(report: &Report) {
    println!(
        "{}",
        match report.reason {
            StopReason::Requested => "stopped",
            StopReason::Idle => "idle",
            StopReason::DeadlineExceeded => "stopped at the deadline, not idle",
        }
    );
    for (name, m) in &report.modules {
        let phase = serde_json::to_value(m.phase).expect("serializes");
        println!("{name}: {} v{} state {}", text(&phase), m.v, m.state);
        if m.unread > 0 {
            println!("  {} received messages were not consumed", m.unread);
        }
        if let Some(error) = &m.error {
            println!("  last failure: {error}");
        }
    }
}
