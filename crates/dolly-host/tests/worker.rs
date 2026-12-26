//! Whole instances with real module processes.

use dolly_config::{Library, Template};
use dolly_host::client::{CallError, call, worker_socket};
use dolly_host::instance::{self, Consent, Instance};
use dolly_host::supervisor::Phase;
use dolly_host::worker::{self, Options, Report, StopReason};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::oneshot;

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

struct Site {
    directory: tempfile::TempDir,
    library: Library,
}

impl Site {
    /// The example packages and some written for a test.
    fn new(programs: &[(&str, Value, &str)]) -> Site {
        let directory = tempfile::tempdir().unwrap();
        let examples = repository().join("examples/packages");
        let mut packages: Vec<PathBuf> =
            ["meter", "tally", "wordcount"].iter().map(|p| examples.join(p)).collect();
        for (name, ports, program) in programs {
            let package = directory.path().join(name);
            fs::create_dir(&package).unwrap();
            let manifest = json!({
                "format": 1, "name": name, "release": "1.0.0", "stateFormat": 1,
                "run": {"runtime": "python", "entry": "main.py"}, "ports": ports,
            });
            fs::write(package.join("dolly-package.json"), manifest.to_string()).unwrap();
            fs::write(package.join("main.py"), program).unwrap();
            let sdk = repository().join("sdk/python/dolly_module.py");
            fs::copy(sdk, package.join("dolly_module.py")).unwrap();
            packages.push(package);
        }
        let paths: Vec<&Path> = packages.iter().map(PathBuf::as_path).collect();
        Site { library: Library::in_place(&paths).unwrap(), directory }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    fn init(&self, name: &str, template: Value) -> PathBuf {
        let root = self.path(name);
        let template: Template = serde_json::from_value(template).unwrap();
        instance::init(&root, &template, &self.library).unwrap();
        root
    }

    async fn until_idle(&self, root: &Path) -> Report {
        let options = Options {
            until_idle: true,
            deadline: Some(Duration::from_secs(30)),
            ..Options::default()
        };
        let opened = Instance::open(root).unwrap();
        let never = std::future::pending();
        worker::run(opened, self.library.clone(), options, never, |_| ()).await.unwrap()
    }
}

fn two_meters() -> Value {
    dolly_config::read(&repository().join("examples/templates/two-meters.json")).unwrap()
}

fn states(report: &Report) -> Vec<u64> {
    let total = |s: &Value| s["total"].as_u64().or(s.as_u64()).unwrap();
    report.modules.values().map(|m| total(&m.state)).collect()
}

#[tokio::test]
async fn only_unconfined_modules_can_combine_shared_network_and_unix_services() {
    let mut site = Site::new(&[("client", json!({"in": [], "out": []}), "")]);
    let file = site.path("client/dolly-package.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    // The module never starts. An unsupported combination must fail before then.
    manifest["run"]["start"] = json!("on-demand");
    manifest["network"] = json!(true);
    manifest["services"] = json!({"local": {"protocol": "test", "required": false}});
    fs::write(file, manifest.to_string()).unwrap();
    site.library = Library::in_place(&[&site.path("client")]).unwrap();
    let template = json!({"format": 1, "label": "test", "modules": {
        "M": {"package": "client", "label": "M"}
    }});
    let root = site.init("a", template.clone());
    let deployment = json!({
        "format": 1, "network": ["M"],
        "services": {"test": {"kind": "unix", "protocol": "test",
            "path": "/run/dolly-services/test.sock", "timeout_ms": 500}},
        "bindings": {"M": {"local": "test"}}
    });
    for unconfined in [false, true] {
        let options = Options {
            deployment: serde_json::from_value(deployment.clone()).unwrap(),
            until_idle: true,
            unconfined,
            ..Options::default()
        };
        let opened = Instance::open(&root).unwrap();
        let never = std::future::pending();
        let result = worker::run(opened, site.library.clone(), options, never, |_| ()).await;
        if unconfined {
            assert_eq!(result.unwrap().modules["M"].phase, Phase::Asleep);
        } else {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("module M") && error.contains("local"), "{error}");
        }
    }

    let options = Options {
        deployment: serde_json::from_value(json!({"format": 1, "network": ["M"]})).unwrap(),
        deadline: Some(Duration::from_secs(15)),
        ..Options::default()
    };
    let (ready, started) = oneshot::channel();
    let opened = Instance::open(&root).unwrap();
    let run = worker::run(opened, site.library.clone(), options, std::future::pending(), |epoch| {
        ready.send(epoch.to_owned()).unwrap()
    });
    let talk = async {
        let epoch = started.await.unwrap();
        let socket = worker_socket(&root);
        let args = json!({"base": 1, "template": template, "deployment": deployment});
        assert_eq!(ask(&socket, "plan", args.clone()).await, Err("REFUSED".into()));
        let request = json!({"op":"configure", "epoch":epoch, "args":args});
        assert_eq!(ask(&socket, "configure", request).await, Err("REFUSED".into()));
        ask(&socket, "stop", json!({"op":"stop", "epoch":epoch, "args":{}})).await.unwrap();
    };
    assert_eq!(tokio::join!(run, talk).0.unwrap().cfg, 1);
}

#[tokio::test]
async fn data_survives_restarts_and_is_not_copied_to_a_clone() {
    let site = Site::new(&[]);
    let a = site.init("a", two_meters());
    let first = site.until_idle(&a).await;
    assert_eq!((states(&first), first.reason), (vec![2, 3, 10, 25], StopReason::Idle));
    assert!(first.is_clean());
    assert_eq!(first.counters.missed, 0);
    let b = site.path("b");
    instance::clone(&a, &b, "Copy", &site.library).unwrap();
    assert_eq!(states(&site.until_idle(&b).await), [2, 3, 10, 25]);
    let second = site.until_idle(&a).await;
    assert_eq!(states(&second), [4, 6, 30, 75]);
    assert_ne!(first.epoch, second.epoch);
    assert!(second.modules.values().all(|m| m.generation == 2));
    let (one, other) = (Instance::open(&a).unwrap(), Instance::open(&b).unwrap());
    assert_ne!(one.identity.iid, other.identity.iid);
    let mids = |i: &Instance| i.summary().unwrap()["modules"]["U"]["mid"].clone();
    assert_ne!(mids(&one), mids(&other));
}

#[tokio::test]
async fn an_instance_directory_has_one_user_and_one_place() {
    let site = Site::new(&[]);
    let a = site.init("a", two_meters());
    let opened = Instance::open(&a).unwrap();
    assert!(Instance::open(&a).unwrap_err().to_string().contains("in use"));
    drop(opened);

    let copied = site.path("copied");
    let status = std::process::Command::new("cp").arg("-a").args([&a, &copied]).status().unwrap();
    assert!(status.success());
    assert!(Instance::open(&copied).unwrap_err().to_string().contains("copy"));

    // Within one file system a rename keeps the inode, so nothing has changed.
    let renamed = site.path("renamed");
    fs::rename(&a, &renamed).unwrap();
    assert_eq!(states(&site.until_idle(&renamed).await), [2, 3, 10, 25]);

    fs::remove_dir_all(&renamed).unwrap();
    instance::adopt(&copied).unwrap();
    assert_eq!(states(&site.until_idle(&copied).await), [2, 3, 10, 25]);

    let open = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    fs::set_permissions(&copied, open).unwrap();
    assert!(Instance::open(&copied).unwrap_err().to_string().contains("only to you"));
}

const FRAGILE: &str = r#"
import os, pathlib, dolly_module
module = dolly_module.Module(inputs={"x": ["json"]})

@module.on_message("x")
def add(step):
    step.state = (step.state or 0) + step.message.data["v"]
    marker = pathlib.Path("crashed")
    if not marker.exists():
        marker.touch()
        os._exit(7)

print("this goes to the log, not into the protocol")
module.run()
"#;

#[tokio::test]
async fn a_crash_before_saving_repeats_the_step() {
    let site = Site::new(&[("fragile", json!({"in": ["x"], "out": []}), FRAGILE)]);
    let root = site.init(
        "a",
        json!({"format": 1, "label": "x", "modules": {
            "M": {"package": "meter", "label": "M", "set": {"count": 5}},
            "F": {"package": "fragile", "label": "F"},
        }, "hubs": {"H": {"from": ["M.v"], "to": ["F.x"], "capacity": 2}}}),
    );
    let report = site.until_idle(&root).await;
    assert_eq!(states(&report), [1 + 2 + 3 + 4 + 5, 5]);
    let f = &report.modules["F"];
    assert_eq!((f.generation, f.v, f.phase), (2, 5, Phase::Ready));
    assert!(report.is_clean());
    let log = fs::read_to_string(root.join("state/logs/F.log")).unwrap();
    assert!(log.contains("module this goes to the log"), "{log}");
    assert!(log.contains("exit status: 7"), "{log}");
}

#[tokio::test]
async fn a_module_that_keeps_failing_is_isolated_and_the_others_continue() {
    let broken = "import sys\nprint('cannot work', file=sys.stderr)\nsys.exit(3)\n";
    let site = Site::new(&[("broken", json!({"in": ["x"], "out": []}), broken)]);
    let mut template = two_meters();
    template["modules"]["B"] = json!({"package": "broken", "label": "B"});
    template["hubs"]["I"] = json!({"from": ["L.v"], "to": ["B.x"], "capacity": 1});
    let root = site.init("a", template);
    let report = site.until_idle(&root).await;
    let b = &report.modules["B"];
    assert_eq!((b.phase, b.generation, b.unread), (Phase::Quarantined, 3, 1));
    assert!(b.error.as_ref().unwrap().contains("exit status: 3"));
    assert_eq!(report.modules["V"].state, 25);
    assert!(!report.is_clean());
}

#[tokio::test]
async fn on_demand_modules_start_only_for_a_message() {
    let site = Site::new(&[(
        "texts",
        json!({"in": [], "out": ["t"]}),
        "import dolly_module\nmodule = dolly_module.Module(outputs={'t': ['text']})\n\
         @module.on_writable('t')\ndef send(step):\n    n = step.state or 0\n    \
         if n < 3:\n        step.state = n + 1\n        step.send('t', {'a': 'one two ' * n})\n\
         module.run()\n",
    )]);
    let idle = json!({"format": 1, "label": "x", "modules": {
        "W": {"package": "wordcount", "label": "W"}}});
    let root = site.init("idle", idle.clone());
    let report = site.until_idle(&root).await;
    let w = &report.modules["W"];
    assert_eq!((w.phase, w.generation), (Phase::Asleep, 0));

    let mut used = idle;
    used["modules"]["T"] = json!({"package": "texts", "label": "T"});
    used["modules"]["U"] = json!({"package": "tally", "label": "U"});
    used["hubs"] = json!({"H": {"from": ["T.t"], "to": ["W.text"], "capacity": 1}});
    let root = site.init("used", used);
    let report = site.until_idle(&root).await;
    // The texts are counted at the same time, so they can end in any order.
    let mut state = report.modules["W"].state.clone();
    state["finished"].as_array_mut().unwrap().sort_by_key(|n| n.as_u64());
    assert_eq!(state, json!({"jobs": {}, "finished": [0, 2, 4]}));
}

/// Runs an instance next to a conversation with its control socket.
async fn controlled<F: Future<Output = ()>>(
    site: &Site,
    root: &Path,
    talk: impl FnOnce(PathBuf, String) -> F,
) -> Report {
    let (ready, started) = oneshot::channel::<String>();
    let opened = Instance::open(root).unwrap();
    let deadline = Some(Duration::from_secs(30));
    let options = Options { deadline, ..Options::default() };
    let never = std::future::pending();
    let tell = |epoch: &str| ready.send(epoch.to_string()).unwrap();
    let run = worker::run(opened, site.library.clone(), options, never, tell);
    let socket = worker_socket(root);
    let conversation = async { talk(socket, started.await.unwrap()).await };
    tokio::join!(run, conversation).0.unwrap()
}

async fn ask(socket: &Path, op: &str, p: Value) -> Result<Value, String> {
    call(socket, op, p, Duration::from_secs(10)).await.map_err(|e| match e {
        CallError::Refused { code, .. } => code,
        other => panic!("{other}"),
    })
}

#[tokio::test]
async fn an_operator_can_change_a_running_instance() {
    let site = Site::new(&[]);
    let mut template = two_meters();
    template["defaults"]["meter"] = json!({"count": 0});
    let root = site.init("a", template.clone());
    let report = controlled(&site, &root, |socket, epoch| async move {
        let s = &socket;
        let probe = ask(s, "probe", json!({"nonce": "n1"})).await.unwrap();
        assert_eq!((&probe["nonce"], &probe["epoch"]), (&json!("n1"), &json!(epoch)));
        let change = |id: &str, args: Value| json!({"op": id, "epoch": epoch, "args": args});

        // Pausing stops exchanges completely, resuming continues them.
        let paused = ask(s, "pause", change("o1", json!({}))).await.unwrap();
        let positions = || async {
            let status = ask(s, "status", json!({})).await.unwrap();
            (status["levels"]["positions"]["H"].as_u64().unwrap(), status)
        };
        let (before, _) = positions().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (after, status) = positions().await;
        assert_eq!(before, after);
        assert_eq!(status["paused"], json!(["L", "R", "U", "V"]));
        let counters = &status["counters"];
        let last = counters["published"].as_u64().unwrap() + counters["received"].as_u64().unwrap();
        assert_eq!(paused["lastExchange"], last);
        assert_eq!(paused["exchangeAllowed"], json!([]));
        let partial = ask(s, "resume", change("o2", json!({"modules":["L"]}))).await.unwrap();
        assert_eq!(partial["lastExchange"], last);
        assert_eq!(partial["exchangeAllowed"], json!(["L"]));
        ask(s, "resume", change("all", json!({}))).await.unwrap();
        while positions().await.0 <= after {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Repeating an operation returns the stored result; reusing its id fails.
        let repeated = ask(s, "pause", change("o1", json!({}))).await.unwrap();
        assert_eq!(repeated, paused);
        assert_eq!(repeated["paused"], true);
        assert_eq!(positions().await.1["paused"], json!([]));
        assert_eq!(ask(s, "resume", change("o1", json!({}))).await, Err("OP_CONFLICT".into()));
        let found = ask(s, "operation", json!({"op": "o1"})).await.unwrap();
        assert_eq!((&found["found"], &found["result"]), (&json!(true), &repeated));

        // A request meant for an earlier run or an earlier process is refused.
        let late = json!({"op": "o3", "epoch": "e0", "args": {}});
        assert_eq!(ask(s, "pause", late).await, Err("OLD_RUN".into()));
        let status = positions().await.1;
        let generation = status["modules"]["U"]["gen"].as_u64().unwrap();
        let wrong = change("o4", json!({"module": "U", "gen": generation + 1}));
        assert_eq!(ask(s, "restart-module", wrong).await, Err("OLD_RUN".into()));
        let right = change("o5", json!({"module": "U", "gen": generation}));
        let replaced = ask(s, "restart-module", right.clone()).await.unwrap();
        assert_eq!(replaced["previousGen"], generation);
        assert_eq!(replaced["gen"], generation + 1);
        assert_eq!(ask(s, "restart-module", right).await.unwrap(), replaced);
        loop {
            let u = positions().await.1["modules"]["U"].clone();
            if u["gen"] == generation + 1 && u["phase"] == "ready" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // New parameters replace only the processes they concern.
        template["modules"]["V"]["set"] = json!({"factor": 1, "enabled": false});
        let configure = |id, base, t: &Value| change(id, json!({"base": base, "template": t}));
        assert_eq!(ask(s, "configure", configure("o6", 9, &template)).await, Err("STALE".into()));
        ask(s, "configure", configure("o7", 1, &template)).await.unwrap();
        let mut other = template.clone();
        other["hubs"]["H"]["to"] = json!(["U.x"]);
        let connections = configure("o8", 2, &other);
        assert_eq!(ask(s, "configure", connections).await, Err("NEEDS_CONFIRMATION".into()));
        loop {
            let status = positions().await.1;
            if status["modules"]["V"]["gen"] == 2 && status["modules"]["V"]["phase"] == "ready" {
                assert_eq!(
                    (&status["cfg"], &status["modules"]["L"]["gen"]),
                    (&json!(2), &json!(1))
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(ask(s, "format-disk", json!({})).await, Err("UNSUPPORTED".into()));
        ask(s, "stop", change("o9", json!({}))).await.unwrap();
    })
    .await;
    assert_eq!((report.reason, report.cfg), (StopReason::Requested, 2));
    assert!(report.modules.values().all(|m| m.phase == Phase::Ready), "{report:?}");
    assert!(!worker_socket(&root).exists());
}

/// As if another thread were creating a process at this moment: until the new
/// program starts, a child has copies of all descriptors.
#[test]
fn an_instance_is_free_as_soon_as_it_is_closed() {
    let site = Site::new(&[]);
    let root = site.init("a", two_meters());
    let opened = Instance::open(&root).unwrap();
    // All numbers first: a copy made meanwhile would appear in the list, too.
    let numbers: Vec<i32> = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .filter(|f| std::fs::read_link(f.path()).is_ok_and(|to| to == root))
        .map(|f| f.file_name().into_string().unwrap().parse().unwrap())
        .collect();
    // SAFETY: the descriptors belong to `opened`, which is still alive.
    let copy = |n: &i32| unsafe { std::os::fd::BorrowedFd::borrow_raw(*n) }.try_clone_to_owned();
    let copies: Vec<_> = numbers.iter().map(|n| copy(n).unwrap()).collect();
    assert_eq!(copies.len(), 1);
    assert!(Instance::open(&root).unwrap_err().to_string().contains("in use"));
    drop(opened);
    Instance::open(&root).unwrap();
    drop(copies);
}

#[tokio::test]
async fn stopping_and_starting_again_loses_and_repeats_nothing() {
    let site = Site::new(&[]);
    let mut template = two_meters();
    template["defaults"]["meter"] = json!({"count": 0});
    let root = site.init("a", template);
    for round in 0..4 {
        controlled(&site, &root, |socket, epoch| async move {
            tokio::time::sleep(Duration::from_millis(40 + 30 * round)).await;
            let stop = json!({"op": format!("stop{round}"), "epoch": epoch, "args": {}});
            ask(&socket, "stop", stop).await.unwrap();
        })
        .await;
    }
    // Let the tallies catch up without new messages.
    let mut quiet = two_meters();
    quiet["defaults"]["meter"] = json!({"count": 1});
    let template: Template = serde_json::from_value(quiet).unwrap();
    let opened = Instance::open(&root).unwrap();
    let consent = Consent { base: 1, connections: false, discard: false };
    instance::apply(&opened, &template, &site.library, consent, None).unwrap();
    drop(opened);
    let report = site.until_idle(&root).await;
    let [l, r, u, v] = states(&report)[..] else { panic!() };
    let sum = |last: u64, step: u64| (1..=last / step).map(|i| i * step).sum::<u64>();
    assert!(l > 2 * 4, "the meters worked: {l}");
    assert_eq!(u, 2 * (sum(l, 2) + sum(r, 3)));
    assert_eq!(v, 5 * (sum(l, 2) + sum(r, 3)));
}

#[tokio::test]
async fn connections_of_a_stopped_instance_can_change() {
    let site = Site::new(&[]);
    let root = site.init("a", two_meters());
    site.until_idle(&root).await;
    let mut template = two_meters();
    template["modules"].as_object_mut().unwrap().remove("R");
    template["modules"]["W"] = json!({"package": "tally", "label": "W"});
    template["hubs"]["H"] = json!({"from": ["L.v"], "to": ["U.x", "V.x", "W.x"], "capacity": 4});
    let template: Template = serde_json::from_value(template).unwrap();
    let opened = Instance::open(&root).unwrap();
    let apply = |base, connections| {
        let consent = Consent { base, connections, discard: false };
        instance::apply(&opened, &template, &site.library, consent, None)
    };
    assert!(apply(1, false).unwrap_err().to_string().contains("--connections"));
    assert!(apply(3, true).unwrap_err().to_string().contains("version 1"));
    let done = apply(1, true).unwrap();
    assert_eq!((&done["cfg"], &done["rev"]), (&json!(2), &json!(2)));
    assert_eq!((&done["added"], &done["removed"]), (&json!(["W"]), &json!(["R"])));
    drop(opened);
    let report = site.until_idle(&root).await;
    // W starts at the change: it counts 4 with factor 2, but not the 2 sent before.
    assert_eq!(report.modules["W"].state, 4 * 2);
    assert_eq!(report.modules["U"].state, 10 + 2 * 4);
}

/// Sends one number after the other, as fast as it can, each exactly once.
const SOURCE: &str = r#"
import dolly_module
module = dolly_module.Module(outputs={"n": ["json"]})

@module.on_writable("n")
def send(step):
    step.state = (step.state or 0) + 1
    step.send("n", {"n": step.state})

module.run()
"#;

/// Keeps the first and the last number and how many there were.
const SINK: &str = r#"
import dolly_module
module = dolly_module.Module(inputs={"n": ["json"]})

@module.on_message("n")
def receive(step):
    n = step.message.data["n"]
    s = step.state or {"first": n, "count": 0}
    if s["count"] and n != s["last"] + 1:
        raise RuntimeError(f"{n} after {s['last']}")
    step.state = {"first": s["first"], "last": n, "count": s["count"] + 1}

module.run()
"#;

/// Never consumes anything.
const DEAF: &str = r#"
import dolly_module
dolly_module.Module(inputs={"n": ["json"]}).run()
"#;

fn stream() -> Site {
    Site::new(&[
        ("source", json!({"in": [], "out": ["n"]}), SOURCE),
        ("sink", json!({"in": ["n"], "out": []}), SINK),
        ("deaf", json!({"in": ["n"], "out": []}), DEAF),
    ])
}

/// Repeats a question until the answer satisfies `look`.
async fn until(socket: &Path, look: impl Fn(&Value) -> bool) -> Value {
    let started = std::time::Instant::now();
    loop {
        let status = ask(socket, "status", json!({})).await.unwrap();
        if look(&status) {
            return status;
        }
        assert!(started.elapsed() < Duration::from_secs(20), "{status:#}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn consumed(status: &Value, module: &str) -> u64 {
    status["modules"][module]["v"].as_u64().unwrap_or(0)
}

#[tokio::test]
async fn connections_change_while_other_modules_continue() {
    let site = stream();
    let hub = |from: &str, to: Value| json!({"from": [from], "to": to, "capacity": 4});
    let one = |package: &str| json!({"package": package, "label": package});
    let mut template = json!({"format": 1, "label": "x", "modules": {
        "A": one("source"), "B": one("source"), "S": one("sink"), "T": one("sink"),
    }, "hubs": {"H": hub("A.n", json!(["S.n"])), "K": hub("B.n", json!(["T.n"]))}});
    let root = site.init("a", template.clone());
    let report = controlled(&site, &root, |socket, epoch| async move {
        let s = &socket;
        let change = |id: &str, args: Value| json!({"op": id, "epoch": epoch, "args": args});
        until(s, |now| consumed(now, "S") > 20 && consumed(now, "T") > 20).await;

        // S goes, U and V come. Nothing on the way to S may be lost, and
        // neither A, which keeps its port, nor B and T are touched.
        let first = template.clone();
        template["modules"].as_object_mut().unwrap().remove("S");
        template["modules"]["U"] = one("sink");
        template["modules"]["V"] = one("sink");
        template["hubs"]["H"] = hub("A.n", json!(["U.n", "V.n"]));
        let plan = json!({"base": 1, "template": template});
        let plan = ask(s, "plan", plan).await.unwrap();
        assert_eq!(plan["closed"], json!(["A.n"]), "{plan:#}");
        assert_eq!((&plan["replaced"], &plan["added"]), (&json!([]), &json!(["U", "V"])));
        let args = json!({"base": 1, "template": template, "connections": true});
        let done = ask(s, "configure", change("o1", args.clone())).await.unwrap();
        assert_eq!(
            (&done["cfg"], &done["rev"], &done["removed"]),
            (&json!(2), &json!(2), &json!(["S"]))
        );
        let repeated = ask(s, "configure", change("o1", args)).await.unwrap();
        assert_eq!(repeated, done);
        let status = until(s, |now| consumed(now, "U") > 20 && consumed(now, "V") > 20).await;
        for untouched in ["A", "B", "T"] {
            assert_eq!(status["modules"][untouched]["gen"], 1, "{untouched}: {status:#}");
        }
        assert!(status["modules"].get("S").is_none());

        // Back to the first configuration, as a new version.
        let history = ask(s, "history", json!({})).await.unwrap();
        assert_eq!(history["configurations"].as_array().unwrap().len(), 2);
        let past = ask(s, "configuration", json!({"number": 1})).await.unwrap();
        assert_eq!(past["template"]["hubs"], first["hubs"]);
        assert_eq!(past["template"]["modules"]["A"]["release"], "1.0.0");
        let args = json!({"base": 2, "template": past["template"], "connections": true});
        ask(s, "configure", change("o2", args)).await.unwrap();
        until(s, |now| consumed(now, "S") > 20 && consumed(now, "T") > 100).await;
        ask(s, "stop", change("o3", json!({}))).await.unwrap();
    })
    .await;
    assert_eq!(report.cfg, 3);
    // Every sink checks the order itself and would be restarted otherwise.
    for (name, m) in &report.modules {
        assert_eq!((m.generation, m.phase), (1, Phase::Ready), "{name}: {m:?}");
    }
    // The new S starts after what the others had received before.
    assert!(report.modules["S"].state["first"].as_u64().unwrap() > 20);
}

#[tokio::test]
async fn a_change_is_given_up_or_loses_messages_only_on_request() {
    let site = stream();
    let one = |package: &str| json!({"package": package, "label": package});
    let mut template = json!({"format": 1, "label": "x", "modules": {
        "A": one("source"), "D": one("deaf"), "B": one("source"), "T": one("sink"),
    }, "hubs": {
        "H": {"from": ["A.n"], "to": ["D.n"], "capacity": 2},
        "K": {"from": ["B.n"], "to": ["T.n"], "capacity": 2},
    }});
    let root = site.init("a", template.clone());
    let report = controlled(&site, &root, |socket, epoch| async move {
        let s = &socket;
        let change = |id: &str, args: Value| json!({"op": id, "epoch": epoch, "args": args});
        let full = |now: &Value| now["modules"]["A"]["writable"] == json!([]);
        until(s, |now| full(now) && consumed(now, "T") > 5).await;
        template["modules"].as_object_mut().unwrap().remove("D");
        template["modules"]["E"] = one("sink");
        template["hubs"]["H"]["to"] = json!(["E.n"]);
        let args = |more: Value| {
            let mut args = json!({"base": 1, "template": template, "connections": true});
            args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            args
        };
        // The worker answers others while it waits, but makes no second change.
        let waiting = args(json!({"within": 1}));
        let waits = ask(s, "configure", change("o1", waiting));
        let meanwhile = async {
            until(s, |now| now["changing"] == true).await;
            let second = change("o2", args(json!({})));
            assert_eq!(ask(s, "configure", second).await, Err("NOT_NOW".into()));
        };
        assert_eq!(tokio::join!(waits, meanwhile).0, Err("NOT_DRAINED".into()));
        let status = until(s, |now| now["changing"] == false).await;
        assert_eq!((&status["cfg"], &status["modules"]["D"]["gen"]), (&json!(1), &json!(1)));

        let discard = change("o3", args(json!({"discard": true})));
        let done = ask(s, "configure", discard).await.unwrap();
        assert!(done["discarded"].as_u64().unwrap() > 2, "{done}");
        until(s, |now| consumed(now, "E") > 5).await;
        ask(s, "stop", change("o4", json!({}))).await.unwrap();
    })
    .await;
    assert_eq!((report.cfg, report.modules["T"].generation), (2, 1));
    assert_eq!(report.modules["E"].phase, Phase::Ready);
}

#[tokio::test]
async fn a_change_in_progress_does_not_hold_up_the_end() {
    let site = stream();
    let one = |package: &str| json!({"package": package, "label": package});
    let mut template = json!({"format": 1, "label": "x",
        "modules": {"A": one("source"), "D": one("deaf")},
        "hubs": {"H": {"from": ["A.n"], "to": ["D.n"], "capacity": 2}}});
    let root = site.init("a", template.clone());
    let report = controlled(&site, &root, |socket, epoch| async move {
        let s = &socket;
        let change = |id: &str, args: Value| json!({"op": id, "epoch": epoch, "args": args});
        until(s, |now| now["modules"]["A"]["writable"] == json!([])).await;
        template["modules"].as_object_mut().unwrap().remove("D");
        template["hubs"] = json!({});
        let args = json!({"base": 1, "template": template, "connections": true, "within": 600});
        let waits = ask(s, "configure", change("o1", args));
        let meanwhile = async {
            until(s, |now| now["changing"] == true).await;
            ask(s, "stop", change("o2", json!({}))).await.unwrap();
        };
        assert_eq!(tokio::join!(waits, meanwhile).0, Err("STOPPING".into()));
    })
    .await;
    assert_eq!((report.cfg, report.modules.len()), (1, 2));
}

const OBEDIENT: &str = r#"
import dolly_module
module = dolly_module.Module()

@module.on_action("add")
def add(step):
    step.state = (step.state or 0) + step.action.values["n"]

module.run()
"#;

#[tokio::test]
async fn actions_reach_modules_that_are_asleep() {
    let mut site = Site::new(&[("obedient", json!({"in": [], "out": []}), OBEDIENT)]);
    let file = site.path("obedient/dolly-package.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    manifest["run"]["start"] = json!("on-demand");
    let n = json!({"kind": "int", "min": 0, "max": 9, "default": 5});
    manifest["actions"] = json!({"add": {"summary": "Adds a number", "fields": {"n": n}}});
    fs::write(&file, manifest.to_string()).unwrap();
    site.library = Library::in_place(&[&site.path("obedient")]).unwrap();
    let modules = json!({"O": {"package": "obedient", "label": "O"}});
    let root = site.init("a", json!({"format": 1, "label": "x", "modules": modules}));
    let report = controlled(&site, &root, |socket, epoch| async move {
        let s = &socket;
        let ask_for = |id: &str, action: &str, values: Value| {
            let args = json!({"module": "O", "action": action, "values": values});
            let p = json!({"op": id, "epoch": epoch, "args": args});
            async move { ask(s, "action", p).await }
        };
        assert_eq!(ask_for("a1", "drop", json!({})).await, Err("NOT_FOUND".into()));
        assert_eq!(ask_for("a2", "add", json!({"n": 10})).await, Err("BAD_FIELDS".into()));
        let first = ask_for("a3", "add", json!({"n": 3})).await.unwrap();
        assert_eq!(first["number"], 1);
        ask_for("a4", "add", json!({})).await.unwrap();
        until(s, |now| consumed(now, "O") == 2).await;
        let all = ask(s, "actions", json!({})).await.unwrap();
        let states: Vec<&Value> =
            all["requests"].as_array().unwrap().iter().map(|r| &r["state"]).collect();
        assert_eq!(states, ["done", "done"]);
        assert_eq!(all["offered"]["O"]["add"]["summary"], "Adds a number");
        let stop = json!({"op": "s", "epoch": epoch, "args": {}});
        ask(s, "stop", stop).await.unwrap();
    })
    .await;
    assert_eq!((&report.modules["O"].state, report.modules["O"].generation), (&json!(8), 1));
}

/// Sends to the other before it takes anything, whatever happens.
const STUBBORN: &str = r#"
import dolly_module
module = dolly_module.Module(inputs={"in": ["json"]}, outputs={"out": ["text", "json"]})

@module.on_writable("out")
def send(step):
    step.state = (step.state or 0) + 1
    step.send("out", {"n": step.state})

@module.on_message("in", sends="out")
def take(step):
    step.keep()

module.run()
"#;

#[tokio::test]
async fn who_waits_for_whom_is_visible() {
    let ports = json!({"in": ["in"], "out": ["out"]});
    let idle = "import dolly_module\nm = dolly_module.Module(inputs={'in': ['text']}, \
                outputs={'out': ['json']})\n@m.on_message('in')\ndef f(step): pass\nm.run()\n";
    let site = Site::new(&[("stubborn", ports.clone(), STUBBORN), ("quiet", ports, idle)]);
    let one = |package: &str| json!({"package": package, "label": package});
    let template = json!({"format": 1, "label": "x",
        "modules": {"A": one("stubborn"), "B": one("stubborn"), "Q": one("quiet"), "R": one("quiet")},
        "hubs": {
            "ab": {"from": ["A.out"], "to": ["B.in"], "capacity": 1},
            "ba": {"from": ["B.out"], "to": ["A.in"], "capacity": 1},
            "qr": {"from": ["Q.out"], "to": ["R.in"], "capacity": 1},
        },
        "feedback": [{"members": ["A", "B"], "budget": 1000}]});
    let root = site.init("a", template);
    controlled(&site, &root, |socket, epoch| async move {
        let s = &socket;
        let doing = |now: &Value, module: &str| now["modules"][module]["doing"].clone();
        let status = until(s, |now| {
            doing(now, "A") == "interlocked"
                && doing(now, "B") == "interlocked"
                && doing(now, "Q") == "idle"
        })
        .await;
        assert_eq!(status["interlocked"], json!([["A", "B"]]), "{status:#}");
        let of_a = status["waiting"].as_array().unwrap().iter().find(|w| w["module"] == "A");
        let obstacle = json!({"because": "hub", "hub": "ab", "inputs": ["B.in"]});
        assert_eq!(of_a.unwrap()["obstacles"], json!([obstacle]));

        let graph = ask(s, "graph", json!({})).await.unwrap();
        let readable: Vec<&Value> = graph["readable"].as_array().unwrap().iter().collect();
        let formats = |hub: &str| &readable.iter().find(|r| r["hub"] == hub).unwrap()["formats"];
        assert_eq!((formats("ab"), formats("qr")), (&json!("some"), &json!("none")));
        assert_eq!(graph["modules"]["A"]["in"], json!(["in"]));
        ask(s, "stop", json!({"op": "s", "epoch": epoch, "args": {}})).await.unwrap();
    })
    .await;
}

#[test]
fn planning_reports_changes_to_the_label_and_queue_limits() {
    let site = Site::new(&[]);
    let mut template = two_meters();
    let root = site.init("a", template.clone());
    let opened = Instance::open(&root).unwrap();
    let store = opened.store().unwrap();
    let plan = |t: Value| {
        instance::propose(&store, &serde_json::from_value(t).unwrap(), &site.library).unwrap()
    };
    assert!(plan(template.clone()).is_empty());
    template["label"] = json!("another label");
    let changed = plan(template.clone());
    assert!(!changed.is_empty());
    assert_eq!(json!(changed)["label"]["after"], "another label");
    template = two_meters();
    template["limits"] = json!({"queueItems": 20});
    let changed = plan(template);
    assert!(!changed.is_empty());
    assert_eq!(json!(changed)["limits"]["before"]["queueItems"], 8);
    assert_eq!(json!(changed)["limits"]["after"]["queueItems"], 20);
}

#[tokio::test]
async fn a_missing_cache_directory_is_detected_before_replacing_a_module() {
    let site = Site::new(&[]);
    let mut template = two_meters();
    let root = site.init("a", template.clone());
    let cache = root.join("state/cache");
    let report = controlled(&site, &root, |socket, epoch| async move {
        let change = |id: &str, args: Value| json!({"op": id, "epoch": epoch, "args": args});
        let saved = cache.with_file_name("saved-cache");
        fs::rename(&cache, &saved).unwrap();
        fs::write(&cache, "not a directory").unwrap();
        template["modules"]["W"] = json!({"package": "tally", "label": "W"});
        template["modules"]["L"]["set"]["step"] = json!(11);
        let args = json!({"base": 1, "template": template, "connections": true});
        let result = ask(&socket, "configure", change("add", args)).await;
        fs::remove_file(&cache).unwrap();
        fs::rename(&saved, &cache).unwrap();
        assert_eq!(result, Err("REFUSED".into()));
        let status = ask(&socket, "status", json!({})).await.unwrap();
        assert_eq!(status["cfg"], 1);
        assert_eq!(status["modules"]["L"]["gen"], 1);
        ask(&socket, "stop", change("stop", json!({}))).await.unwrap();
    })
    .await;
    assert_eq!(report.cfg, 1);
}

#[tokio::test]
async fn a_second_restart_cannot_end_the_next_generation() {
    let program = r#"
import dolly_module, time
from pathlib import Path
module = dolly_module.Module()

@module.on_stop
def finish(step):
    while not Path("continue").exists():
        time.sleep(0.01)

module.run()
"#;
    let site = Site::new(&[("slow", json!({"in": [], "out": []}), program)]);
    let root = site.init(
        "a",
        json!({"format": 1, "label": "x", "modules": {
            "M": {"package": "slow", "label": "M"}
        }}),
    );
    let member = fs::read_dir(root.join("state/modules")).unwrap().next().unwrap().unwrap();
    let proceed = member.path().join("data/continue");
    let report = controlled(&site, &root, |socket, epoch| async move {
        let restart = |id: &str| json!({"op":id,"epoch":epoch,"args":{"module":"M","gen":1}});
        let first = ask(&socket, "restart-module", restart("first"));
        let meanwhile = async {
            let pending = loop {
                let saved = ask(&socket, "operation", json!({"op":"first"})).await.unwrap();
                if saved["found"] == true {
                    break saved["result"].clone();
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            assert_eq!(pending["pending"], true);
            assert!(pending.get("gen").is_none());
            let response = ask(&socket, "restart-module", restart("second")).await;
            fs::write(proceed, "").unwrap();
            response
        };
        let (first, second) = tokio::join!(first, meanwhile);
        assert_eq!(first.unwrap()["gen"], 2);
        let status = until(&socket, |s| {
            s["modules"]["M"]["gen"] == 2 && s["modules"]["M"]["phase"] == "ready"
        })
        .await;
        assert_eq!(status["modules"]["M"]["gen"], 2);
        assert!(matches!(second.as_ref().err().map(String::as_str), Some("NOT_NOW" | "OLD_RUN")));
        ask(&socket, "stop", json!({"op":"end", "epoch":epoch, "args":{}})).await.unwrap();
    })
    .await;
    assert_eq!(report.modules["M"].generation, 2);
}

#[test]
fn an_upgrade_must_understand_actions_that_are_still_waiting() {
    let site = Site::new(&[]);
    let template = two_meters();
    let root = site.init("a", template.clone());
    let opened = Instance::open(&root).unwrap();
    let mut store = opened.store().unwrap();
    // The previous release accepted this action. The selected package no longer does.
    let pending = dolly_store::Change::Request {
        module: "U".into(),
        action: "obsolete".into(),
        values: json!({}),
        within: None,
    };
    store.control(None, &pending, json!({})).unwrap();
    let plan =
        |value| instance::propose(&store, &serde_json::from_value(value).unwrap(), &site.library);
    let error = plan(template.clone()).expect_err("the action would never run");
    assert!(error.to_string().contains("waiting action obsolete"));
    let mut removed = template;
    removed["modules"].as_object_mut().unwrap().remove("U");
    removed["hubs"]["H"]["to"] = json!(["V.x"]);
    assert_eq!(plan(removed).unwrap().removed, ["U"]);
}

#[tokio::test]
async fn lowering_the_meter_limit_below_the_count_does_not_restart_sending() {
    let site = Site::new(&[]);
    let mut template = two_meters();
    template["modules"]["L"]["set"]["count"] = json!(3);
    let root = site.init("a", template.clone());
    let report = controlled(&site, &root, |socket, epoch| async move {
        let change = |id: &str, args: Value| json!({"op":id,"epoch":epoch,"args":args});
        until(&socket, |s| consumed(s, "U") == 4 && consumed(s, "V") == 4).await;
        template["modules"]["L"]["set"]["count"] = json!(1);
        let args = json!({"base": 1, "template": template});
        ask(&socket, "configure", change("lower", args)).await.unwrap();
        let now = until(&socket, |s| {
            let left = &s["modules"]["L"];
            left["gen"] == 2 && (left["doing"] == "idle" || consumed(s, "L") > 3)
        })
        .await;
        assert_eq!(consumed(&now, "L"), 3);
        ask(&socket, "stop", change("end", json!({}))).await.unwrap();
    })
    .await;
    assert_eq!(states(&report), [6, 3, 30, 75]);
}

#[tokio::test]
async fn inconsistent_saved_limits_are_refused_before_starting_processes() {
    let site = Site::new(&[]);
    let root = site.init("a", two_meters());
    let opened = Instance::open(&root).unwrap();
    {
        let mut store = opened.store().unwrap();
        let mut limits = store.limits().clone();
        limits.queue_items += 1;
        let inconsistent = dolly_store::Change::Configure {
            base: 1,
            configuration: store.configuration().clone(),
            limits,
        };
        store.control(None, &inconsistent, json!({})).unwrap();
    }
    let options =
        Options { until_idle: true, deadline: Some(Duration::from_secs(15)), ..Options::default() };
    let result = worker::run(opened, site.library, options, std::future::pending(), |_| ()).await;
    assert!(result.unwrap_err().to_string().contains("limits"));
    let reopened = Instance::open(&root).unwrap();
    assert_eq!(reopened.store().unwrap().snapshot("L").unwrap().generation, 0);
}
