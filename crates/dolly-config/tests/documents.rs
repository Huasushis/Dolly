//! Manifests, templates, deployment files and the package directory.

use dolly_config::manifest::Metric;
use dolly_config::{Deployment, Library, Manifest, Template};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

fn examples() -> Library {
    let root = repository().join("examples/packages");
    let packages = ["clock", "meter", "tally", "wordcount"].map(|p| root.join(p));
    Library::in_place(&packages.each_ref().map(PathBuf::as_path)).unwrap()
}

fn document(path: &str) -> Value {
    dolly_config::read(&repository().join(path)).unwrap()
}

/// Replaces the value at a path such as `/modules/U/label`, or adds it.
fn set(document: &mut Value, path: &str, value: Value) {
    let (parent, key) = path.rsplit_once('/').unwrap();
    match document.pointer_mut(parent).unwrap() {
        Value::Object(fields) => drop(fields.insert(key.into(), value)),
        Value::Array(items) => items[key.parse::<usize>().unwrap()] = value,
        _ => panic!("{parent} has no fields"),
    }
}

fn compile(template: Value) -> Result<dolly_config::Plan, String> {
    let template: Template = serde_json::from_value(template).map_err(|e| e.to_string())?;
    template.compile(&examples(), 1, &BTreeMap::new()).map_err(|e| e.to_string())
}

fn bind(deployment: Value) -> Result<dolly_config::deploy::Bindings, String> {
    let d: Deployment = serde_json::from_value(deployment).map_err(|e| e.to_string())?;
    let plan = compile(document("examples/templates/two-meters.json")).unwrap();
    d.bind(&plan, &examples()).map_err(|e| e.to_string())
}

#[test]
fn every_example_deployment_reaches_only_the_bound_module() {
    for name in ["local", "container", "gateway", "published", "unix"] {
        let bound = bind(document(&format!("examples/deployments/{name}.json"))).unwrap();
        assert_eq!(bound["U"].services.keys().collect::<Vec<_>>(), ["scale"], "{name}");
        assert!(["L", "R", "V"].iter().all(|m| bound[*m] == Default::default()), "{name}");
    }
    assert!(
        bind(serde_json::to_value(Deployment::default()).unwrap()).unwrap()["U"]
            == Default::default()
    );
}

#[test]
fn inconsistent_deployments_are_refused() {
    let factor = "/services/factor";
    let cases = [
        ("container", "/zone".into(), json!("host")),
        ("container", "/networks".into(), json!([])),
        ("container", "/networks".into(), json!(["work", "work"])),
        ("container", format!("{factor}/host"), json!("127.0.0.1")),
        ("container", format!("{factor}/host"), json!("localhost")),
        ("container", format!("{factor}/host"), json!("factor:7800")),
        ("container", format!("{factor}/port"), json!(0)),
        ("container", format!("{factor}/port"), json!(true)),
        ("container", format!("{factor}/port"), json!(65536)),
        ("container", format!("{factor}/timeout_ms"), json!(0)),
        ("container", format!("{factor}/protocol"), json!("scale-2")),
        ("container", format!("{factor}/address"), json!("http://other")),
        ("container", "/bindings/U/scale".into(), json!("absent")),
        ("container", "/bindings/N".into(), json!({})),
        ("container", "/bindings/L".into(), json!({"scale": "factor"})),
        ("local", format!("{factor}/host"), json!("localhost")),
        ("local", format!("{factor}/host"), json!("0.0.0.0")),
        ("published", "/zone".into(), json!("container")),
        ("gateway", format!("{factor}/host"), json!("elsewhere")),
        ("unix", format!("{factor}/path"), json!("/run/dolly-services/../private")),
        ("unix", format!("{factor}/path"), json!("/run/docker.sock")),
        ("unix", format!("{factor}/path"), json!("/run/user/1000/bus")),
        ("local", "/format".into(), json!(2)),
    ];
    for (name, path, value) in cases {
        let mut d = document(&format!("examples/deployments/{name}.json"));
        set(&mut d, &path, value.clone());
        assert!(bind(d).is_err(), "{name} with {path} = {value}");
    }
    let mut own = document("examples/deployments/unix.json");
    set(&mut own, "/services/factor/path", json!("/run/user/1000/dolly-services/factor.sock"));
    bind(own).unwrap();
}

#[test]
fn a_required_service_must_be_bound() {
    let directory = tempfile::tempdir().unwrap();
    let mut manifest = document("examples/packages/tally/dolly-package.json");
    set(&mut manifest, "/services/scale/required", json!(true));
    fs::write(directory.path().join("dolly-package.json"), manifest.to_string()).unwrap();
    fs::write(directory.path().join("main.mjs"), "").unwrap();
    let library = Library::in_place(&[directory.path()]).unwrap();
    let template = json!({"format": 1, "label": "x",
        "modules": {"U": {"package": "tally", "label": "U"}}});
    let template: Template = serde_json::from_value(template).unwrap();
    let plan = template.compile(&library, 1, &BTreeMap::new()).unwrap();
    let error = Deployment::default().bind(&plan, &library).unwrap_err();
    assert!(error.to_string().contains("requires a service"), "{error}");
}

#[test]
fn parameters_come_from_package_then_defaults_then_module() {
    let plan = compile(document("examples/templates/two-meters.json")).unwrap();
    assert_eq!(plan.modules["U"].values["factor"], 2);
    assert_eq!(plan.modules["V"].values["factor"], 5);
    assert_eq!(plan.modules["V"].values["enabled"], true);
    assert_eq!(plan.modules["L"].values["count"], 1);
}

#[test]
fn faulty_templates_are_refused() {
    let cases = [
        ("/format", json!(2)),
        ("/label", json!(" ")),
        ("/label", json!("a\u{202e}b")),
        ("/modules", json!({})),
        ("/modules/1U", json!({"package": "tally", "label": "x"})),
        ("/modules/U/package", json!("absent")),
        ("/modules/U/release", json!("9.9.9")),
        ("/modules/U/release", json!("01.0.1")),
        ("/modules/U/program", json!("/bin/sh")),
        ("/modules/U/set", json!({"factor": 0})),
        ("/modules/U/set", json!({"factor": 2.0})),
        ("/modules/U/set", json!({"factor": "2"})),
        ("/modules/U/set", json!({"enabled": 1})),
        ("/modules/U/set", json!({"other": 1})),
        ("/defaults/tally", json!({"other": 1})),
        ("/defaults/clock", json!({"seconds": 0})),
        ("/defaults/absent", json!({})),
        ("/hubs/H/from", json!(["L.absent"])),
        ("/hubs/H/from", json!(["U.x"])),
        ("/hubs/H/to", json!([])),
        ("/hubs/H/capacity", json!(0)),
        ("/hubs/H/capacity", json!(65537)),
        ("/limits", json!({"queueItems": 0})),
    ];
    for (path, value) in cases {
        let mut t = document("examples/templates/two-meters.json");
        set(&mut t, path, value.clone());
        assert!(compile(t).is_err(), "{path} = {value}");
    }
}

#[test]
fn a_module_keeps_its_package_and_state_layout() {
    let library = examples();
    let mut t = document("examples/templates/two-meters.json");
    let old = compile(t.clone()).unwrap().modules;
    set(&mut t, "/modules/U", json!({"package": "clock", "label": "U"}));
    set(&mut t, "/hubs/H/to", json!(["V.x"]));
    let changed: Template = serde_json::from_value(t).unwrap();
    let plan = changed.compile(&library, 2, &old).unwrap();
    assert!(plan.check_continuity(&old).unwrap_err().to_string().contains("package cannot change"));

    let mut layout = old.clone();
    layout.get_mut("V").unwrap().state_format = 7;
    assert!(plan.check_continuity(&layout).is_err());

    // The same release with other files is not the same package.
    let mut other = old;
    other.get_mut("V").unwrap().digest = "00".into();
    let error = changed.compile(&library, 2, &other).unwrap_err();
    assert!(error.to_string().contains("differs"), "{error}");
}

#[test]
fn faulty_manifests_are_refused() {
    let good = document("examples/packages/tally/dolly-package.json");
    let check = |m: &Value| -> Result<(), String> {
        let m: Manifest = serde_json::from_value(m.clone()).map_err(|e| e.to_string())?;
        m.validate().map_err(|e| e.to_string())
    };
    check(&good).unwrap();
    let cases = [
        ("/format", json!(0)),
        ("/name", json!("a.b")),
        ("/name", json!("a".repeat(64))),
        ("/release", json!("1.0")),
        ("/release", json!("1.0.0-rc1")),
        ("/stateFormat", json!(0)),
        ("/run/entry", json!("../main.mjs")),
        ("/run/entry", json!("/bin/sh")),
        ("/run/entry", json!("a//b")),
        ("/run/runtime", json!("bash")),
        ("/run/arguments", json!(["-x"])),
        ("/ports/in", json!(["x", "x"])),
        ("/ports/in", json!(["x.y"])),
        ("/fields/factor/default", json!(0)),
        ("/fields/factor/min", json!(2000)),
        ("/fields/factor/kind", json!("float")),
        ("/fields/enabled/default", json!("true")),
        ("/fields/mode", json!({"kind": "choice", "options": ["a", "a"], "default": "a"})),
        ("/fields/mode", json!({"kind": "choice", "options": ["a"], "default": "b"})),
        ("/fields/note", json!({"kind": "text", "maxLength": 3, "default": "long"})),
        ("/metrics/sum/at", json!("total")),
        ("/metrics/sum/at", json!("/a~2")),
        ("/metrics/sum/summary", json!("")),
        ("/services/scale/protocol", json!("scale 1")),
        ("/unknown", json!(1)),
    ];
    for (path, value) in cases {
        let mut m = good.clone();
        set(&mut m, path, value.clone());
        assert!(check(&m).is_err(), "{path} = {value}");
    }
}

#[test]
fn a_metric_is_a_number_somewhere_in_the_state() {
    let state = json!({"total": {"a/b": 7}, "list": [1.5, "two"]});
    let read = |at: &str, state: &Value| {
        Metric { summary: "Some number".into(), at: at.into() }.read(state)
    };
    assert_eq!(read("/total/a~1b", &state), Some(7.0));
    assert_eq!(read("/list/0", &state), Some(1.5));
    assert_eq!(read("", &json!(-3)), Some(-3.0));
    for nothing in ["", "/total", "/list/1", "/list/2", "/absent"] {
        assert_eq!(read(nothing, &state), None, "{nothing}");
    }
    assert_eq!(read("", &Value::Null), None);
}

#[test]
fn installing_copies_verifies_and_never_replaces() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("packages");
    let source = directory.path().join("source");
    fs::create_dir(&source).unwrap();
    let example = repository().join("examples/packages/meter");
    for file in fs::read_dir(example).unwrap() {
        let file = file.unwrap();
        if file.file_type().unwrap().is_dir() {
            continue;
        }
        fs::copy(file.path(), source.join(file.file_name())).unwrap();
    }
    fs::create_dir(source.join("__pycache__")).unwrap();
    fs::write(source.join("__pycache__/x.pyc"), "generated").unwrap();

    let mut library = Library::open(&root).unwrap();
    assert!(library.find("meter", None).is_err());
    let installed = library.install(&source).unwrap();
    assert!(!installed.directory.join("__pycache__").exists());
    assert_eq!(library.install(&source).unwrap(), installed, "repeating changes nothing");
    let library = Library::open(&root).unwrap();
    let original = installed.manifest.release.as_str();
    library.verify(library.find("meter", Some(original)).unwrap()).unwrap();

    // Other contents under the same release.
    fs::write(source.join("extra.txt"), "x").unwrap();
    let mut library = library;
    assert!(library.install(&source).unwrap_err().to_string().contains("increase the release"));

    // A newer release is preferred, by number and not by text.
    let manifest = fs::read_to_string(source.join("dolly-package.json")).unwrap();
    for release in ["1.9.0", "1.10.0"] {
        fs::write(source.join("dolly-package.json"), manifest.replace(original, release)).unwrap();
        library.install(&source).unwrap();
    }
    let mut library = Library::open(&root).unwrap();
    assert_eq!(library.find("meter", None).unwrap().manifest.release, "1.10.0");
    library.remove("meter", "1.10.0").unwrap();
    assert_eq!(
        Library::open(&root).unwrap().find("meter", None).unwrap().manifest.release,
        "1.9.0"
    );

    // Modification after installation.
    let package = library.find("meter", Some(original)).unwrap().clone();
    let program = package.directory.join("main.py");
    let writable = std::os::unix::fs::PermissionsExt::from_mode(0o600);
    fs::set_permissions(&program, writable).unwrap();
    fs::write(&program, "print('other')").unwrap();
    assert!(library.verify(&package).unwrap_err().to_string().contains("modified"));
}

#[test]
fn links_and_missing_programs_are_not_packaged() {
    let directory = tempfile::tempdir().unwrap();
    let manifest = document("examples/packages/meter/dolly-package.json");
    fs::write(directory.path().join("dolly-package.json"), manifest.to_string()).unwrap();
    let inspect = || dolly_config::library::inspect(directory.path()).unwrap_err().to_string();
    assert!(inspect().contains("does not exist"));
    std::os::unix::fs::symlink("/etc/hostname", directory.path().join("main.py")).unwrap();
    assert!(inspect().contains("only files and directories"));
}

#[test]
fn documents_are_strict_json_of_limited_size() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("t.json");
    for text in [r#"{"format":1,"format":1}"#, "{} {}", "\u{feff}{}"] {
        fs::write(&file, text).unwrap();
        assert!(dolly_config::read::<Value>(&file).is_err(), "{text}");
    }
    fs::write(&file, format!("\"{}\"", "a".repeat(262_144))).unwrap();
    assert!(dolly_config::read::<Value>(&file).unwrap_err().to_string().contains("larger"));
}

#[test]
fn copies_of_a_component_become_ordinary_modules() {
    let template = document("examples/templates/two-counters.json");
    let plan = compile(template.clone()).unwrap();
    let modules: Vec<&str> = plan.modules.keys().map(String::as_str).collect();
    assert_eq!(modules, ["A-Meter", "A-Sum", "All", "B-Meter", "B-Sum"]);
    assert_eq!(plan.modules["B-Meter"].values["step"], 10);
    assert_eq!(plan.graph.hubs["all"].from, ["A-Meter.v", "B-Meter.v"]);
    assert_eq!(plan.graph.hubs["B-values"].to, ["B-Sum.x"]);
    // The same as if somebody had written it out.
    let typed: Template = serde_json::from_value(template).unwrap();
    let flat = typed.expand().unwrap();
    assert!(flat.components.is_empty() && flat.copies.is_empty());
    assert_eq!(flat.compile(&examples(), 1, &BTreeMap::new()).unwrap(), plan);
    assert_eq!(typed.labels()["B-Sum"], "Fast: Sum");
    // Exact releases go into the component, unless its copies differ.
    let pinned = typed.pinned(&plan.modules);
    let original = Some(plan.modules["A-Sum"].release.as_str());
    assert_eq!(pinned.components["counter"].modules["Sum"].release.as_deref(), original);
    assert_eq!(pinned.copies, typed.copies);
    let mut different = plan.modules.clone();
    different.get_mut("B-Sum").unwrap().release = "2.0.0".into();
    let pinned = typed.pinned(&different);
    assert!(pinned.copies.is_empty());
    assert_eq!(pinned.modules["B-Sum"].release.as_deref(), Some("2.0.0"));
    assert_eq!(pinned.modules["A-Sum"].release.as_deref(), original);
}

#[test]
fn a_component_shows_only_the_ports_it_offers() {
    let cases = [
        ("/hubs/all/from", json!(["A.sum"]), "offers no output"),
        ("/hubs/all/from", json!(["A-Meter.v"]), "no module or copy"),
        ("/hubs/all/to", json!(["A.values"]), "offers no input"),
        ("/copies/A/component", json!("clock"), "no component"),
        ("/copies/A/set", json!({"Clock": {}}), "has no module"),
        ("/copies/A/set", json!({"Meter": {"speed": 1}}), "no field"),
        ("/copies/All", json!({"component": "counter", "label": "x"}), "names a module and a copy"),
        ("/modules/A-Sum", json!({"package": "tally", "label": "x"}), "already a module A-Sum"),
        ("/hubs/A-values", json!({"from": [], "to": [], "capacity": 1}), "already a hub"),
        ("/components/counter/ports/out/values", json!("Clock.sum"), "leads nowhere"),
        ("/components/counter/ports/out/values", json!("Sum.y"), "Sum.y"),
        ("/components/counter/modules/A.b", json!({"package": "tally", "label": "x"}), "A.b"),
    ];
    for (place, value, expected) in cases {
        let mut template = document("examples/templates/two-counters.json");
        set(&mut template, place, value);
        let error = compile(template).unwrap_err();
        assert!(error.contains(expected), "{place}: {error}");
    }
}

#[test]
fn an_internal_connection_cannot_select_an_unrelated_module() {
    let mut t = document("examples/templates/two-counters.json");
    t["modules"]["A-Other"] = json!({"package": "tally", "label": "Outside"});
    t["copies"].as_object_mut().unwrap().remove("B");
    t["hubs"]["all"]["from"] = json!(["A.values"]);
    t["components"]["counter"]["hubs"]["values"]["to"] = json!(["Other.x"]);
    assert!(compile(t).unwrap_err().contains("Other.x"));
    let mut t = document("examples/templates/two-counters.json");
    t["components"]["counter"]["ports"]["out"]["unused"] = json!("Meter.noSuchPort");
    assert!(compile(t).unwrap_err().contains("Meter.noSuchPort"));
}

#[test]
fn two_releases_cannot_hide_one_another_in_the_library() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("main.py"), "").unwrap();
    let mut manifest = document("examples/packages/meter/dolly-package.json");
    let root = directory.path().join("library");
    let mut library = Library::open(&root).unwrap();
    for release in ["1.0.0", "01.0.0"] {
        manifest["release"] = json!(release);
        fs::write(source.join("dolly-package.json"), manifest.to_string()).unwrap();
        let installed = library.install(&source);
        assert_eq!(installed.is_ok(), release == "1.0.0");
    }
    assert!(Library::open(&root).unwrap().find("meter", Some("1.0.0")).is_ok());
}

#[test]
fn a_loop_inside_a_component_has_one_limit_per_copy() {
    let mut t = document("examples/templates/two-counters.json");
    let component = &mut t["components"]["counter"];
    component["hubs"]["back"] = json!({"from":["Sum.sum"],"to":["Sum.x"],"capacity":1});
    let pace = json!({"burst":4,"period_ms":10});
    component["feedback"] = json!([{"members":["Sum"],"pace":pace}]);
    let plan = compile(t.clone()).unwrap();
    let policies = json!([
        {"members":["A-Sum"],"pace":pace},
        {"members":["B-Sum"],"pace":pace}
    ]);
    assert_eq!(serde_json::to_value(&plan.graph.feedback).unwrap(), policies);
    let template: Template = serde_json::from_value(t.clone()).unwrap();
    assert_eq!(template.loops().unwrap(), [vec!["A-Sum"], vec!["B-Sum"]]);
    let pinned = template.pinned(&plan.modules);
    assert_eq!(pinned.expand().unwrap().feedback, plan.graph.feedback);
    let compiled = dolly_graph::compile(&plan.graph).unwrap();
    assert_eq!(compiled.loop_of_output["A-Sum.sum"], 0);
    assert_eq!(compiled.loop_of_output["B-Sum.sum"], 1);
    assert!(!compiled.loop_of_output.contains_key("A-Meter.v"));
    t["components"]["counter"]["feedback"][0]["pace"]["period_ms"] = json!(0);
    assert!(compile(t).unwrap_err().contains("period_ms"));
}
