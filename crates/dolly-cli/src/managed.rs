//! Commands that go through the manager. They are made from its table of
//! operations: only what is shown to people is written here.

use crate::commands::{Context, runtime, text};
use clap::builder::ValueParser;
use clap::{Arg, ArgAction, ArgMatches, Command, FromArgMatches, Subcommand, value_parser};
use dolly_host::client::{self, CallError};
use dolly_host::{HostError, Result, fail, new_id};
use dolly_manager::operations::{self, Field, Kind, OPERATIONS, Operation, Subject};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// One operation of the table, as typed by somebody.
pub struct InstanceCommand {
    operation: &'static Operation,
    typed: ArgMatches,
}

fn offered() -> impl Iterator<Item = &'static Operation> {
    OPERATIONS.iter().filter(|o| o.command == operations::Command::Instance)
}

/// These are accepted at once and take effect a little later.
fn takes_time(o: &Operation) -> bool {
    matches!(o.name, "start" | "stop" | "restart")
}

fn argument(field: &Field) -> Arg {
    let mut a = Arg::new(field.name).required(field.required);
    if !field.summary.is_empty() {
        a = a.help(field.summary);
    }
    let file = value_parser!(PathBuf);
    a = match field.kind {
        Kind::Flag => a.action(ArgAction::SetTrue),
        Kind::Number { min, max } => a.value_parser(value_parser!(u64).range(min..=max)),
        Kind::Template => a.value_parser(file).value_name("TEMPLATE"),
        Kind::Deployment => a.value_parser(file).value_name("FILE"),
        Kind::Directory => a.value_parser(file).value_name("DIRECTORY"),
        Kind::Values => a.action(ArgAction::Append).value_parser(ValueParser::new(assignment)),
        Kind::Modules => a.action(ArgAction::Append).value_name("MODULE"),
        Kind::Text | Kind::Module | Kind::Action => a,
    };
    if field.positional {
        let many = field.kind == Kind::Modules;
        return if many { a.num_args(1..) } else { a };
    }
    if field.kind == Kind::Values {
        a = a.value_name("KEY=VALUE");
    }
    // Typed once for each module.
    a.long(if field.kind == Kind::Modules { "module" } else { field.name })
}

/// `KEY=VALUE`, where the value is JSON if it can be read as such.
fn assignment(text: &str) -> std::result::Result<(String, Value), String> {
    let (key, value) = text.split_once('=').ok_or("write KEY=VALUE")?;
    let value = serde_json::from_str(value).unwrap_or_else(|_| value.into());
    Ok((key.into(), value))
}

fn command(o: &'static Operation) -> Command {
    let mut command = Command::new(o.name).about(o.summary);
    let name = Arg::new("instance").value_name("NAME");
    command = match o.subject {
        Subject::None => command,
        Subject::One | Subject::New => command.arg(name.required(true)),
        Subject::OneOrAll => command.arg(name.help("All instances if absent.")),
    };
    command = command.args(o.fields.iter().map(argument));
    if takes_time(o) {
        let help = "Return as soon as the manager has accepted the request.";
        command =
            command.arg(Arg::new("no-wait").long("no-wait").action(ArgAction::SetTrue).help(help));
    }
    if o.is_change {
        let help = "Fail if the instance was changed since this `seq`.";
        let seq = Arg::new("seq").long("seq").value_parser(value_parser!(u64)).help(help);
        let help = "Identify the operation yourself, to repeat it safely.";
        command = command.arg(seq).arg(Arg::new("op").long("op").help(help));
    }
    command
}

impl Subcommand for InstanceCommand {
    fn augment_subcommands(c: Command) -> Command {
        c.subcommands(offered().map(command)).subcommand_required(true).arg_required_else_help(true)
    }

    fn augment_subcommands_for_update(c: Command) -> Command {
        Self::augment_subcommands(c)
    }

    fn has_subcommand(name: &str) -> bool {
        offered().any(|o| o.name == name)
    }
}

impl FromArgMatches for InstanceCommand {
    fn from_arg_matches(matches: &ArgMatches) -> std::result::Result<Self, clap::Error> {
        let (name, typed) = matches.subcommand().expect("a subcommand is required");
        let operation = operations::find(name).expect("only operations are offered");
        Ok(InstanceCommand { operation, typed: typed.clone() })
    }

    fn update_from_arg_matches(
        &mut self,
        matches: &ArgMatches,
    ) -> std::result::Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

#[derive(clap::Subcommand)]
pub enum WebCommand {
    /// Print an address that opens the console once.
    Open {
        /// The console can show everything, but change nothing.
        #[arg(long)]
        read_only: bool,
    },
    /// List the open sessions.
    Sessions,
    /// End one session, or all of them.
    Close { session: Option<String> },
}

struct Manager<'a> {
    c: &'a Context,
    runtime: tokio::runtime::Runtime,
}

impl Manager<'_> {
    fn call(&self, op: &str, p: Value) -> Result<Value> {
        let socket = dolly_manager::socket(&self.c.home);
        let seconds = |field: &str| p["args"][field].as_u64().unwrap_or(0).min(600);
        let limit = Duration::from_secs(60 + seconds("within") + seconds("timeout"));
        let answer = client::call(&socket, op, p, limit);
        self.runtime.block_on(answer).map_err(|e| match e {
            CallError::Unreachable(e) => {
                HostError(format!("the manager is not running ({e}); start it with: dolly manager"))
            }
            other => other.into(),
        })
    }
}

/// What was typed, in the form of the table.
fn arguments(o: &Operation, typed: &ArgMatches) -> Result<Map<String, Value>> {
    let mut args = Map::new();
    for field in o.fields {
        let name = field.name;
        let file = || typed.get_one::<PathBuf>(name);
        let read = |path: &PathBuf| -> Result<Value> { Ok(dolly_config::read(path)?) };
        let value = match field.kind {
            Kind::Flag => typed.get_flag(name).then_some(Value::Bool(true)),
            Kind::Number { .. } => typed.get_one::<u64>(name).map(|n| (*n).into()),
            Kind::Template | Kind::Deployment => file().map(read).transpose()?,
            Kind::Directory => file()
                .map(|path| {
                    let absolute = std::path::absolute(path);
                    absolute.map_err(|e| HostError(format!("{}: {e}", path.display())))
                })
                .transpose()?
                .map(|path| json!(path)),
            Kind::Values => typed
                .get_many::<(String, Value)>(name)
                .map(|pairs| Value::Object(pairs.map(|(k, v)| (k.clone(), v.clone())).collect())),
            Kind::Modules => typed
                .get_many::<String>(name)
                .map(|names| names.map(|n| Value::from(n.as_str())).collect()),
            Kind::Text | Kind::Module | Kind::Action => {
                typed.get_one::<String>(name).map(|text| text.as_str().into())
            }
        };
        args.extend(value.map(|v| (name.to_string(), v)));
    }
    Ok(args)
}

pub fn execute(c: &Context, command: InstanceCommand) -> Result<()> {
    let m = Manager { c, runtime: runtime()? };
    let InstanceCommand { operation: o, typed } = command;
    let mut p = json!({"args": arguments(o, &typed)?});
    let name = match o.subject {
        Subject::None => "",
        _ => typed.get_one::<String>("instance").map_or("", String::as_str),
    };
    if !name.is_empty() {
        p["instance"] = name.into();
    }
    if !o.is_change {
        if o.name == "watch" {
            return watch(&m, p);
        }
        let answer = m.call(o.name, p)?;
        c.show(&answer, || show(o.name, name, &answer));
        // For scripts that check a template before they use it.
        return if answer["valid"] == false { fail(text(&answer["problem"])) } else { Ok(()) };
    }
    let id = typed.get_one::<String>("op").cloned().unwrap_or_else(|| new_id("o"));
    p["op"] = id.as_str().into();
    if let Some(seq) = typed.get_one::<u64>("seq") {
        p["seq"] = (*seq).into();
    }
    let done = m.call(o.name, p).map_err(|e| {
        HostError(format!("{e}\nTo look up the result: dolly instance operation {id}"))
    })?;
    if takes_time(o) && !typed.get_flag("no-wait") {
        return wait_for(&m, name, &id, done);
    }
    c.show(&done, || println!("{}", receipt(o.name, name, &done)));
    Ok(())
}

pub fn web(c: &Context, command: &WebCommand) -> Result<()> {
    let m = Manager { c, runtime: runtime()? };
    match command {
        WebCommand::Open { read_only } => {
            let answer = m.call("web-open", json!({"args": {"read-only": read_only}}))?;
            c.show(&answer, || {
                println!("{}", text(&answer["url"]));
                println!("Open it within five minutes. It works once.");
            });
        }
        WebCommand::Sessions => {
            let answer = m.call("web-sessions", json!({}))?;
            c.show(&answer, || {
                for s in answer["sessions"].as_array().into_iter().flatten() {
                    let (id, right) = (text(&s["session"]), text(&s["right"]));
                    println!("{id} {right:<8} since {} until {}", s["since"], s["expiresAt"]);
                }
            });
        }
        WebCommand::Close { session } => {
            let args = session.as_ref().map_or(json!({}), |s| json!({"session": s}));
            let answer = m.call("web-close", json!({"args": args}))?;
            c.show(&answer, || println!("ended {}", answer["closed"]));
        }
    }
    Ok(())
}

/// What to tell somebody after a change.
fn receipt(command: &str, name: &str, done: &Value) -> String {
    let result = &done["result"];
    match command {
        "create" => format!("created {name} in {}", text(&result["root"])),
        "register" => format!("registered {name}"),
        "forget" => format!("forgot {name}, its directory is still {}", text(&result["root"])),
        "pause" | "resume" => {
            let action = if command == "pause" { "paused" } else { "resumed" };
            let Some(last) = result["lastExchange"].as_u64() else { return action.into() };
            let allowed: Vec<_> =
                result["exchangeAllowed"].as_array().into_iter().flatten().map(text).collect();
            let scope = if allowed.is_empty() { "none".into() } else { allowed.join(", ") };
            format!(
                "{action} after exchange {last} of run {}\nModules allowed to exchange messages: {scope}\nAll modules can still save private steps.",
                text(&result["epoch"]),
            )
        }
        "refill" => "refilled".into(),
        "deploy" => "stored, effective at the next start".into(),
        "action" => format!(
            "request {} is on its way, see: dolly instance actions {name}",
            result["number"]
        ),
        "restart-module" if result["previousGen"].is_null() => "restart requested".into(),
        "restart-module" if result["gen"].is_number() => format!(
            "module {} changed from generation {} to generation {} ({})",
            text(&result["module"]),
            result["previousGen"],
            result["gen"],
            text(&result["phase"])
        ),
        "restart-module" => format!(
            "module {} has no new process ({})",
            text(&result["module"]),
            text(&result["reason"])
        ),
        "quarantine-module" if result["phase"] == "quarantined" => format!(
            "module {} was quarantined by an operator at generation {}",
            text(&result["module"]),
            result["gen"]
        ),
        "quarantine-module" => "quarantine requested".into(),
        "apply" => {
            let lost = match result["discarded"].as_u64() {
                None | Some(0) => String::new(),
                Some(n) => format!(", {n} messages were discarded"),
            };
            format!("configuration is now at version {}{lost}", result["cfg"])
        }
        _ => text(&done["state"]).into(),
    }
}

/// Shows an answer to people.
fn show(command: &str, name: &str, answer: &Value) {
    let list = |key: &str| answer[key].as_array().into_iter().flatten();
    match command {
        "list" => {
            println!("{:<20} {:<9} {:<12} DIRECTORY", "NAME", "WANTED", "OBSERVED");
            list("instances").for_each(print_instance);
        }
        "status" => print_status(answer),
        "metrics" => print!("{}", text(&answer["text"])),
        "log" => list("lines").for_each(|l| println!("{}", text(l))),
        "events" => {
            for e in list("events") {
                let detail = if e["detail"].is_null() { "" } else { &e["detail"].to_string() };
                let (instance, kind, by) = (text(&e["instance"]), text(&e["kind"]), text(&e["by"]));
                println!("{:>6} {} {instance:<20} {kind:<12} {by:<12} {detail}", e["id"], e["at"]);
            }
        }
        "history" => {
            for c in list("configurations") {
                println!("{:>6} {} {}", c["cfg"], c["at"], text(&c["label"]));
            }
        }
        // Can be written to a file and used as a template again.
        "configuration" => println!("{:#}", answer["template"]),
        "actions" => {
            for (module, actions) in answer["offered"].as_object().into_iter().flatten() {
                for (action, a) in actions.as_object().into_iter().flatten() {
                    println!("{module} {action}: {}", text(&a["summary"]));
                    for (field, f) in a["fields"].as_object().into_iter().flatten() {
                        println!("    {field}: {f}");
                    }
                }
            }
            for r in list("requests") {
                let (module, action) = (text(&r["module"]), text(&r["name"]));
                println!(
                    "{:>6} {:<8} {module} {action} {}",
                    r["number"],
                    text(&r["state"]),
                    r["values"]
                );
            }
        }
        "packages" => {
            for p in list("packages") {
                let (name, release) = (text(&p["name"]), text(&p["release"]));
                println!("{name:<20} {release:<10} {}", text(&p["summary"]));
            }
        }
        "validate" => {
            for (module, m) in answer["modules"].as_object().into_iter().flatten() {
                println!(
                    "{module}: {} {} {}",
                    text(&m["package"]),
                    text(&m["release"]),
                    m["values"]
                );
            }
        }
        "plan" => {
            print_proposal(&answer["proposal"]);
            let confirm = if answer["needsConfirmation"] == true { " --connections" } else { "" };
            println!(
                "Carry it out with: dolly instance apply {name} {}{confirm}",
                text(&answer["plan"])
            );
        }
        _ => println!("{answer:#}"),
    }
}

/// What a change means, one line for each effect.
fn print_proposal(p: &Value) {
    let names = |key: &str| {
        let list: Vec<&str> = p[key].as_array().into_iter().flatten().map(text).collect();
        (!list.is_empty()).then(|| list.join(", "))
    };
    let mut is_empty = true;
    if let Some(label) = p["label"].as_object() {
        println!("Instance label: {} -> {}", label["before"], label["after"]);
        is_empty = false;
    }
    if let Some(limits) = p["limits"].as_object() {
        println!("Limits before: {}\nLimits after: {}", limits["before"], limits["after"]);
        is_empty = false;
    }
    for (key, what) in [
        ("added", "New modules"),
        ("removed", "Removed modules, which lose their state"),
        ("releases", "Modules that change to another release"),
        ("modules", "Modules with other settings or labels"),
        ("replaced", "Modules that get a new process"),
        ("closed", "Outputs that accept nothing until their messages are consumed"),
        ("obstacles", "Messages that have to be consumed first"),
    ] {
        if let Some(names) = names(key) {
            println!("{what}: {names}");
            is_empty = false;
        }
    }
    for key in ["added", "releases"] {
        for module in p[key].as_array().into_iter().flatten().map(text) {
            let package = &p["packages"][module];
            if package.is_object() {
                println!("  {module}: {} {}", text(&package["package"]), text(&package["release"]));
            }
        }
    }
    if let Some(c) = p["connections"].as_object() {
        for (key, sign) in [("removed", "-"), ("added", "+")] {
            for path in c[key].as_array().into_iter().flatten() {
                println!("  {sign} {} -> {}", text(&path[0]), text(&path[1]));
            }
        }
        for path in c["rerouted"].as_array().into_iter().flatten() {
            println!("  {} -> {} uses another hub", text(&path[0]), text(&path[1]));
        }
        let hubs: Vec<&str> =
            c["changed_hubs"].as_array().into_iter().flatten().map(text).collect();
        if !hubs.is_empty() {
            println!("New, removed or changed hubs: {}", hubs.join(", "));
        }
        if c["old_feedback"] != c["new_feedback"] {
            println!(
                "Loop limits before {}\nLoop limits after  {}",
                c["old_feedback"], c["new_feedback"]
            );
        }
        is_empty = false;
    }
    for (module, change) in p["grants"].as_object().into_iter().flatten() {
        println!("{module} may use something else outside its own directories:");
        println!("  before {}\n  after  {}", change["before"], change["after"]);
        is_empty = false;
    }
    if is_empty {
        println!("Nothing changes.");
    }
}

fn watch(m: &Manager, mut p: Value) -> Result<()> {
    if p["args"]["after"].is_null() {
        let now = m.call("list", json!({}))?;
        m.c.show(&now, || {
            now["instances"].as_array().into_iter().flatten().for_each(print_instance)
        });
        p["args"]["after"] = now["cursor"].clone();
    }
    loop {
        let news = match m.call("watch", p.clone()) {
            Err(e) if e.0.starts_with("STALE_CURSOR") => {
                p["args"] = json!({});
                return watch(m, p);
            }
            news => news?,
        };
        let is_empty = |key: &str| news[key].as_array().is_none_or(Vec::is_empty);
        if !(is_empty("changed") && is_empty("removed")) {
            m.c.show(&news, || {
                news["changed"].as_array().into_iter().flatten().for_each(print_instance);
                for iid in news["removed"].as_array().into_iter().flatten() {
                    println!("{} was forgotten", text(iid));
                }
            });
        }
        p["args"]["after"] = news["cursor"].clone();
    }
}

fn print_instance(i: &Value) {
    let (name, wanted) = (text(&i["name"]), text(&i["wanted"]));
    let attention: Vec<&str> =
        i["observed"]["attention"].as_array().into_iter().flatten().map(text).collect();
    let attention = match attention.as_slice() {
        [] => String::new(),
        modules => format!("  look at {}", modules.join(", ")),
    };
    println!("{name:<20} {wanted:<9} {:<12} {}{attention}", observed(i), text(&i["root"]));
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

/// Three things happen one after the other: the manager stores the request,
/// acts on it, and sees the result.
fn wait_for(m: &Manager, name: &str, id: &str, mut done: Value) -> Result<()> {
    let started = Instant::now();
    while text(&done["state"]) == "applying" {
        if started.elapsed() > Duration::from_secs(60) {
            let hint = format!("dolly instance status {name}");
            return fail(format!("accepted, but not done after a minute; see: {hint}"));
        }
        std::thread::sleep(Duration::from_millis(50));
        done = m.call("operation", json!({"args": {"id": id}}))?;
    }
    if text(&done["state"]) == "blocked" {
        let status = m.call("status", json!({"instance": name}))?;
        let log = Path::new(text(&status["root"])).join("state/logs/worker.log");
        return fail(format!("{name} {}; see {}", text(&status["blocked"]), log.display()));
    }
    m.c.show(&done, || println!("{}", text(&done["state"])));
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
        "  {:<20} {:<12} {:<12} {:>10} {:>10}  WAITING INPUTS",
        "MODULE", "PHASE", "DOING", "PROCESS", "VERSION"
    );
    for (name, module) in w["modules"].as_object().into_iter().flatten() {
        let paused = w["paused"].as_array().is_some_and(|p| p.iter().any(|x| x == name));
        let phase = format!("{}{}", text(&module["phase"]), if paused { ", paused" } else { "" });
        let ready: Vec<&str> = module["ready"].as_array().into_iter().flatten().map(text).collect();
        println!(
            "  {name:<20} {phase:<12} {:<12} {:>10} {:>10}  {}",
            text(&module["doing"]),
            module["pid"],
            module["v"],
            ready.join(", ")
        );
        for (metric, m) in module["metrics"].as_object().into_iter().flatten() {
            if !m["value"].is_null() {
                println!("    {metric}: {} ({})", m["value"], text(&m["summary"]));
            }
        }
        if let Some(error) = module["error"].as_str() {
            println!("    last failure: {error}");
        }
        let reserved: Vec<_> =
            module["reply"]["out"].as_array().into_iter().flatten().map(text).collect();
        if !reserved.is_empty() {
            println!("    reserved for replies on {}", reserved.join(", "));
        }
    }
    let members =
        |v: &Value| v.as_array().into_iter().flatten().map(text).collect::<Vec<_>>().join(", ");
    for entry in w["levels"]["loops"].as_array().into_iter().flatten() {
        println!("  Loop {} has {} publications left", members(&entry[0]), entry[1]);
    }
    for entry in w["levels"]["paced"].as_array().into_iter().flatten() {
        println!(
            "  Loop {} earns one publication every {} ms, {} of {} available, {} published",
            members(&entry["members"]),
            entry["period_ms"],
            entry["available"],
            entry["burst"],
            entry["published"]
        );
        if entry["retry_ms"].as_u64().is_some_and(|n| n > 0) {
            println!("    next token in {} ms", entry["retry_ms"]);
        }
    }
    for w in w["waiting"].as_array().into_iter().flatten() {
        let others: Vec<&str> = w["for"].as_array().into_iter().flatten().map(text).collect();
        let reasons: Vec<&str> = w["obstacles"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|o| match text(&o["because"]) {
                "paused" => "it is paused",
                "budget" => "the budget of its loop is used up",
                "pace" => "waiting for the next loop token",
                "hub" => "a hub is full",
                _ => "publication is blocked",
            })
            .collect();
        let whom =
            if others.is_empty() { String::new() } else { format!(" for {}", others.join(", ")) };
        println!("  {} waits{whom}: {}", text(&w["output"]), reasons.join(", "));
    }
    for group in w["interlocked"].as_array().into_iter().flatten() {
        let members: Vec<&str> = group.as_array().into_iter().flatten().map(text).collect();
        println!(
            "  {} wait for each other. They go on only if one of them consumes a message without \
             sending, or if a hub between them gets more capacity.",
            members.join(", ")
        );
    }
}
