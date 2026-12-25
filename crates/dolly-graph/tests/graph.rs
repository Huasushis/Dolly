use dolly_graph::{Feedback, Graph, GraphError, compare, compile, path_count, paths};
use serde_json::{Value, json};

fn fixture() -> Value {
    dolly_json::parse(include_bytes!("../../../conformance/fixtures/net.json")).unwrap()
}

fn graph(v: Value) -> Graph {
    serde_json::from_value(v).unwrap()
}

/// The fixture with one hub field replaced.
fn with_hub_field(field: &str, value: Value) -> Graph {
    let mut g = fixture();
    g["hubs"]["H"][field] = value;
    graph(g)
}

#[test]
fn the_fixture_has_exactly_five_paths() {
    let g = graph(fixture());
    let plan = compile(&g).unwrap();
    assert_eq!(plan.routes["A.x"], ["H"]);
    assert_eq!(plan.sources["C.q"], ["J"]);
    let all = paths(&g);
    assert_eq!((all.len(), path_count(&g)), (5, 5));
    assert!(!all.contains_key(&("B.x".into(), "C.q".into())));
}

#[test]
fn malformed_hubs_are_named_in_the_error() {
    let check = |field, value, expected| {
        assert_eq!(compile(&with_hub_field(field, value)).unwrap_err(), expected);
    };
    let unknown = |port: &str| GraphError::UnknownPort { hub: "H".into(), port: port.into() };
    check("to", json!(["A.x"]), unknown("A.x"));
    check("from", json!(["C.p"]), unknown("C.p"));
    check("from", json!(["A"]), unknown("A"));
    check("to", json!([]), GraphError::EmptySide("H".into()));
    check("capacity", json!(0), GraphError::Capacity("H".into()));
    let twice = GraphError::DuplicateMember { hub: "H".into(), port: "D.p".into() };
    check("to", json!(["D.p", "D.p"]), twice);
}

#[test]
fn shapes_that_only_look_right_are_refused() {
    for (path, value) in [("capacity", json!(true)), ("capacity", json!(2.0)), ("extra", json!(1))]
    {
        let mut g = fixture();
        g["hubs"]["H"][path] = value;
        assert!(serde_json::from_value::<Graph>(g).is_err(), "{path}");
    }
}

#[test]
fn names_are_bounded_ascii() {
    for good in ["a", "A-b_9", &"x".repeat(63)] {
        assert!(dolly_graph::is_name(good), "{good}");
    }
    for bad in ["", "9a", "-a", "a.b", "é", "a\n", &"x".repeat(64)] {
        assert!(!dolly_graph::is_name(bad), "{bad}");
    }
}

#[test]
fn an_output_reaches_an_input_by_one_path_only() {
    let mut g = fixture();
    g["hubs"]["K"] = json!({"from": ["B.x"], "to": ["D.p"], "capacity": 1});
    let expected = GraphError::DuplicatePath {
        from: "B.x".into(),
        to: "D.p".into(),
        hubs: ["H".into(), "K".into()],
    };
    assert_eq!(compile(&graph(g)).unwrap_err(), expected);
}

#[test]
fn loops_must_be_acknowledged_exactly_once() {
    let mut g = fixture();
    g["ports"]["A"]["in"] = json!(["p"]);
    g["hubs"]["H"]["to"].as_array_mut().unwrap().push(json!("A.p"));
    let itself = vec!["A".to_string()];
    assert_eq!(
        compile(&graph(g.clone())).unwrap_err(),
        GraphError::UnacknowledgedLoop(itself.clone())
    );
    g["feedback"] = json!([{"members": ["A"], "budget": 2}]);
    let plan = compile(&graph(g.clone())).unwrap();
    assert_eq!((plan.loops[0].members.clone(), plan.loops[0].budget), (itself, 2));
    // A.x stays in the loop, A.y and B.x leave it.
    assert_eq!(plan.loop_of_output.keys().collect::<Vec<_>>(), ["A.x"]);

    for (feedback, stale) in [
        (json!([{"members": ["A"], "budget": 2}, {"members": ["B"], "budget": 2}]), true),
        (json!([{"members": ["A"], "budget": 0}]), false),
        (json!([{"members": ["A", "A"], "budget": 1}]), false),
        (json!([{"members": ["A"], "budget": 1}, {"members": ["A"], "budget": 1}]), false),
    ] {
        g["feedback"] = feedback;
        let error = compile(&graph(g.clone())).unwrap_err();
        assert_eq!(matches!(error, GraphError::NoSuchLoop(_)), stale, "{error}");
    }
}

fn complete(writers: usize, readers: usize) -> Graph {
    let names = |prefix: &str, n: usize| (0..n).map(|i| format!("{prefix}{i}")).collect::<Vec<_>>();
    let (w, r) = (names("W", writers), names("R", readers));
    let mut ports = serde_json::Map::new();
    for i in &w {
        ports.insert(i.clone(), json!({"in": [], "out": ["x"]}));
    }
    for i in &r {
        ports.insert(i.clone(), json!({"in": ["y"], "out": []}));
    }
    let from: Vec<_> = w.iter().map(|i| format!("{i}.x")).collect();
    let to: Vec<_> = r.iter().map(|i| format!("{i}.y")).collect();
    graph(json!({"rev": 1, "ports": ports, "feedback": [],
                 "hubs": {"G": {"from": from, "to": to, "capacity": 3}}}))
}

#[test]
fn one_hub_replaces_many_connections() {
    for (w, r) in [(1, 1), (1, 64), (32, 64)] {
        let g = complete(w, r);
        compile(&g).unwrap();
        let members = g.hubs["G"].from.len() + g.hubs["G"].to.len();
        assert_eq!((members, path_count(&g)), (w + r, (w * r) as u128));
    }
}

#[test]
fn large_graphs_are_checked_without_expanding_them() {
    // 16 million relations, and a chain long enough to overflow a recursive search.
    let g = complete(4000, 4000);
    compile(&g).unwrap();
    assert_eq!(path_count(&g), 16_000_000);

    let n = 50_000;
    let name = |i: usize| format!("N{i}");
    let mut ports = serde_json::Map::new();
    let mut hubs = serde_json::Map::new();
    for i in 0..n {
        ports.insert(name(i), json!({"in": ["i"], "out": ["o"]}));
        let next = name((i + 1) % n);
        let hub = json!({"from": [format!("N{i}.o")], "to": [format!("{next}.i")], "capacity": 1});
        hubs.insert(format!("H{i}"), hub);
    }
    let mut g = graph(json!({"rev": 1, "ports": ports, "hubs": hubs, "feedback": []}));
    assert!(matches!(compile(&g), Err(GraphError::UnacknowledgedLoop(m)) if m.len() == n));
    g.feedback.push(Feedback { members: g.ports.keys().cloned().collect(), budget: 5 });
    assert_eq!(compile(&g).unwrap().loop_of_output.len(), n);
}

#[test]
fn comparison_reports_added_reach_and_ignores_order() {
    let old = graph(fixture());
    let mut same = fixture();
    same["rev"] = json!(2);
    same["hubs"]["H"]["to"] = json!(["D.p", "C.p"]);
    let d = compare(&old, &graph(same.clone())).unwrap();
    assert!(d.is_empty() && !d.needs_review);

    // Joining both hubs quietly adds four relations.
    let mut merged = fixture();
    merged["hubs"] =
        json!({"H": {"from": ["A.x", "A.y", "B.x"], "to": ["C.p", "C.q", "D.p"], "capacity": 2}});
    let d = compare(&old, &graph(merged)).unwrap();
    assert_eq!((d.added.len(), d.removed.len(), d.rerouted.len()), (4, 0, 1));
    assert_eq!(d.changed_hubs, ["H", "J"]);
    assert_eq!(d.affected, ["A", "B", "C", "D"]);
    assert!(d.needs_review);

    let mut smaller = fixture();
    smaller["hubs"].as_object_mut().unwrap().remove("J");
    let d = compare(&old, &graph(smaller)).unwrap();
    assert_eq!((d.removed.len(), d.needs_review), (1, false));
    assert_eq!(d.affected, ["A", "C"]);
}
