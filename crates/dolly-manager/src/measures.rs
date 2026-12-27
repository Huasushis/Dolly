//! Measurements of running instances, for programs that collect them.

use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::Write;

/// Name, type and explanation of every measurement.
const MEASURES: &[(&str, &str, &str)] = &[
    ("dolly_instance_wanted", "gauge", "1 if the instance should be running"),
    ("dolly_instance_ready", "gauge", "1 if the instance is running and all modules have started"),
    ("dolly_configuration_version", "gauge", "Version of the configuration"),
    ("dolly_module_ready", "gauge", "1 if the module works, or is asleep because it has no work"),
    ("dolly_module_steps_total", "counter", "Saved steps of the module since it exists"),
    ("dolly_module_processes_total", "counter", "Processes the module has had since it exists"),
    ("dolly_module_memory_bytes", "gauge", "Memory used by the processes of the module"),
    ("dolly_module_cpu_seconds", "gauge", "Processor time of the processes that exist now"),
    ("dolly_module_metric", "gauge", "A number that the package of the module declares"),
    ("dolly_queue_messages", "gauge", "Messages waiting in an output, a hub, or for an input"),
    ("dolly_queue_bytes", "gauge", "Their size"),
    ("dolly_hub_messages_total", "counter", "Messages published on the hub since it exists"),
    ("dolly_loop_budget_remaining", "gauge", "Messages that the loop may still send"),
    ("dolly_loop_tokens", "gauge", "Publications currently available to the paced loop"),
    ("dolly_loop_wait_seconds", "gauge", "Seconds until the loop has a token"),
    ("dolly_loop_publications_total", "counter", "Publications since this loop began pacing"),
    ("dolly_interlocked_groups", "gauge", "Groups with a cycle of blocked outputs"),
    ("dolly_attachments", "gauge", "Stored attachments"),
    ("dolly_attachment_bytes", "gauge", "Their size"),
    ("dolly_store_bytes", "gauge", "Bytes of occupied database pages"),
    ("dolly_flushes_total", "counter", "Times that data was flushed to the device in this run"),
    ("dolly_flush_seconds_total", "counter", "Time that took"),
    ("dolly_failed_steps_total", "counter", "Steps undone because the storage failed, in this run"),
];

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Sample {
    pub name: &'static str,
    pub labels: BTreeMap<&'static str, String>,
    pub value: f64,
}

struct Samples<'a> {
    instance: &'a str,
    all: Vec<Sample>,
}

impl Samples<'_> {
    fn add(&mut self, name: &'static str, labels: &[(&'static str, &str)], value: f64) {
        debug_assert!(MEASURES.iter().any(|m| m.0 == name), "{name}");
        let mut labels: BTreeMap<_, _> =
            labels.iter().map(|(k, v)| (*k, (*v).to_string())).collect();
        labels.insert("instance", self.instance.to_string());
        self.all.push(Sample { name, labels, value });
    }
}

fn entries(value: &Value) -> impl Iterator<Item = (&str, &Value)> {
    value.as_object().into_iter().flatten().map(|(k, v)| (k.as_str(), v))
}

/// `status` is the answer to the operation of that name.
pub fn samples(status: &Value) -> Vec<Sample> {
    let mut s = Samples { instance: status["name"].as_str().unwrap_or_default(), all: Vec::new() };
    let number = |v: &Value| v.as_f64().unwrap_or_default();
    let yes = |b: bool| f64::from(u8::from(b));
    s.add("dolly_instance_wanted", &[], yes(status["wanted"] == "running"));
    s.add("dolly_instance_ready", &[], yes(status["observed"]["ready"] == true));
    let worker = &status["worker"];
    if worker.is_null() {
        return s.all;
    }
    s.add("dolly_configuration_version", &[], number(&worker["cfg"]));
    for (name, m) in entries(&worker["modules"]) {
        let labels = [("module", name)];
        let works = matches!(m["phase"].as_str(), Some("ready" | "asleep" | "finished"));
        s.add("dolly_module_ready", &labels, yes(works));
        s.add("dolly_module_steps_total", &labels, number(&m["v"]));
        s.add("dolly_module_processes_total", &labels, number(&m["gen"]));
        s.add("dolly_module_memory_bytes", &labels, number(&m["usage"]["memoryBytes"]));
        s.add("dolly_module_cpu_seconds", &labels, number(&m["usage"]["cpuMs"]) / 1000.0);
        for (metric, declared) in entries(&m["metrics"]) {
            if let Some(value) = declared["value"].as_f64() {
                s.add("dolly_module_metric", &[("module", name), ("metric", metric)], value);
            }
        }
    }
    let levels = &worker["levels"];
    for (kind, section) in [("output", "outputs"), ("hub", "hubs"), ("input", "inputs")] {
        for (name, level) in entries(&levels[section]) {
            let labels = [("queue", kind), ("name", name)];
            s.add("dolly_queue_messages", &labels, number(&level["items"]));
            s.add("dolly_queue_bytes", &labels, number(&level["bytes"]));
        }
    }
    for (hub, position) in entries(&levels["positions"]) {
        s.add("dolly_hub_messages_total", &[("hub", hub)], number(position));
    }
    for l in levels["loops"].as_array().into_iter().flatten() {
        let members = l[0].as_array().into_iter().flatten().filter_map(Value::as_str);
        let members = members.collect::<Vec<_>>().join(",");
        s.add("dolly_loop_budget_remaining", &[("members", &members)], number(&l[1]));
    }
    for l in levels["paced"].as_array().into_iter().flatten() {
        let members = l["members"].as_array().into_iter().flatten().filter_map(Value::as_str);
        let members = members.collect::<Vec<_>>().join(",");
        let labels = [("members", members.as_str())];
        s.add("dolly_loop_tokens", &labels, number(&l["available"]));
        s.add("dolly_loop_wait_seconds", &labels, number(&l["retry_ms"]) / 1000.0);
        s.add("dolly_loop_publications_total", &labels, number(&l["published"]));
    }
    s.add(
        "dolly_interlocked_groups",
        &[],
        worker["interlocked"].as_array().map_or(0, Vec::len) as f64,
    );
    s.add("dolly_attachments", &[], number(&levels["attachments"]["items"]));
    s.add("dolly_attachment_bytes", &[], number(&levels["attachments"]["bytes"]));
    s.add("dolly_store_bytes", &[], number(&levels["file_bytes"]));
    let counters = &worker["counters"];
    s.add("dolly_flushes_total", &[], number(&counters["flushes"]));
    s.add("dolly_flush_seconds_total", &[], number(&counters["flushing_micros"]) / 1e6);
    s.add("dolly_failed_steps_total", &[], number(&counters["failed"]));
    s.all
}

/// The text format that Prometheus reads.
pub fn as_text(samples: &[Sample]) -> String {
    let mut text = String::new();
    for (name, kind, help) in MEASURES {
        let mut of_this = samples.iter().filter(|s| s.name == *name).peekable();
        if of_this.peek().is_none() {
            continue;
        }
        writeln!(text, "# HELP {name} {help}.\n# TYPE {name} {kind}").expect("writes to a string");
        for s in of_this {
            let escape =
                |v: &str| v.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
            let labels: Vec<String> =
                s.labels.iter().map(|(k, v)| format!("{k}=\"{}\"", escape(v))).collect();
            writeln!(text, "{name}{{{}}} {}", labels.join(","), s.value).expect("the same");
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_status_becomes_text_for_prometheus() {
        let level = json!({"items": 2, "bytes": 30});
        let worker = json!({"cfg": 3,
            "modules": {"A": {"phase": "ready", "v": 7, "gen": 2, "usage": {"cpuMs": 1500},
                "metrics": {"sum": {"summary": "Sum", "value": -2.5},
                    "none": {"summary": "Not there yet", "value": null}}}},
            "interlocked": [["S"]],
            "levels": {"outputs": {"A.x": level}, "loops": [[["A", "B"], 5]],
                "paced":[{"members":["C","D"],"available":0,"retry_ms":125,"published":23}],
                "file_bytes": 4096}});
        let status = json!({"name": "one", "wanted": "running", "observed": {"ready": true},
            "worker": worker});
        let text = as_text(&samples(&status));
        for line in [
            "# TYPE dolly_module_steps_total counter",
            "dolly_module_steps_total{instance=\"one\",module=\"A\"} 7",
            "dolly_module_cpu_seconds{instance=\"one\",module=\"A\"} 1.5",
            "dolly_module_metric{instance=\"one\",metric=\"sum\",module=\"A\"} -2.5",
            "dolly_queue_messages{instance=\"one\",name=\"A.x\",queue=\"output\"} 2",
            "dolly_loop_budget_remaining{instance=\"one\",members=\"A,B\"} 5",
            "dolly_loop_tokens{instance=\"one\",members=\"C,D\"} 0",
            "dolly_loop_wait_seconds{instance=\"one\",members=\"C,D\"} 0.125",
            "dolly_loop_publications_total{instance=\"one\",members=\"C,D\"} 23",
            "dolly_interlocked_groups{instance=\"one\"} 1",
        ] {
            assert!(text.lines().any(|l| l == line), "{line}\n{text}");
        }
        assert!(!text.contains("metric=\"none\""));
        let stopped = json!({"name": "a\"b", "wanted": "stopped", "worker": null});
        let text = as_text(&samples(&stopped));
        assert!(text.contains("dolly_instance_ready{instance=\"a\\\"b\"} 0"));
        assert_eq!(text.lines().filter(|l| !l.starts_with('#')).count(), 2);
    }
}
