//! Reads one graph per line and prints what `compile` found, or an error
//! object. Used by `conformance/check_graph.py`.

use dolly_graph::{Graph, LoopPolicy, compile, paths};
use serde_json::json;
use std::io::{BufRead, BufWriter, Write};

fn main() {
    let mut out = BufWriter::new(std::io::stdout().lock());
    for line in std::io::stdin().lock().lines() {
        let line = line.expect("readable input");
        let answer = dolly_json::parse(line.as_bytes())
            .map_err(|e| e.to_string())
            .and_then(|v| serde_json::from_value::<Graph>(v).map_err(|e| e.to_string()))
            .and_then(|g| compile(&g).map(|p| (g, p)).map_err(|e| e.to_string()));
        let shown = match answer {
            Ok((graph, plan)) => json!({
                "routes": plan.routes,
                "paths": paths(&graph).into_iter().map(|((a, b), h)| [a, b, h]).collect::<Vec<_>>(),
                "loops": plan.loops.iter().map(|l| match l.policy {
                    LoopPolicy::Budget(n) => json!([l.members, n]),
                    LoopPolicy::Pace(p) => json!([l.members, {"pace": p}]),
                }).collect::<Vec<_>>(),
                "charged": plan.loop_of_output,
            }),
            Err(error) => json!({ "error": error }),
        };
        writeln!(out, "{shown}").expect("writable output");
    }
}
