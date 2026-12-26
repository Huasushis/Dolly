//! Whole instances with real module processes.

use dolly_config::{Library, Template};
use dolly_host::client::{CallError, call, worker_socket};
use dolly_host::instance::{self, Instance};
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
    assert_eq!(report.modules["W"].state, json!({"jobs": {}, "finished": [0, 2, 4]}));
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
        ask(s, "pause", change("o1", json!({}))).await.unwrap();
        let positions = || async {
            let status = ask(s, "status", json!({})).await.unwrap();
            (status["levels"]["positions"]["H"].as_u64().unwrap(), status)
        };
        let (before, _) = positions().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (after, status) = positions().await;
        assert_eq!(before, after);
        assert_eq!(status["paused"], json!(["L", "R", "U", "V"]));
        ask(s, "resume", change("o2", json!({}))).await.unwrap();
        while positions().await.0 <= after {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Repeating an operation returns the stored result; reusing its id fails.
        let repeated = ask(s, "pause", change("o1", json!({}))).await.unwrap();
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
        ask(s, "restart-module", right).await.unwrap();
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
        assert_eq!(ask(s, "configure", connections).await, Err("NEEDS_STOP".into()));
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
    instance::apply(&opened, &template, &site.library, 1, false, None).unwrap();
    drop(opened);
    let report = site.until_idle(&root).await;
    let [l, r, u, v] = states(&report)[..] else { panic!() };
    let sum = |last: u64, step: u64| (1..=last / step).map(|i| i * step).sum::<u64>();
    assert!(l > 2 * 4, "the meters worked: {l}");
    assert_eq!(u, 2 * (sum(l, 2) + sum(r, 3)));
    assert_eq!(v, 5 * (sum(l, 2) + sum(r, 3)));
}

#[tokio::test]
async fn connections_change_only_while_stopped_and_drained() {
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
        instance::apply(&opened, &template, &site.library, base, connections, None)
    };
    assert!(apply(1, false).unwrap_err().to_string().contains("--connections"));
    assert!(apply(3, true).unwrap_err().to_string().contains("version 1"));
    assert_eq!(apply(1, true).unwrap(), json!({"cfg": 2, "rev": 2}));
    drop(opened);
    let report = site.until_idle(&root).await;
    // W starts at the change: it counts 4 with factor 2, but not the 2 sent before.
    assert_eq!(report.modules["W"].state, 4 * 2);
    assert_eq!(report.modules["U"].state, 10 + 2 * 4);
}
