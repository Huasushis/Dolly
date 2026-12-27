//! A current value can be replaced before it is published. It never enters a
//! receiver queue. Each output keeps at most one visible and one pending value.
use crate::{Commit, Mirror, Result, Store, StoreError, Writer, hex};
use dolly_graph::{Graph, split_address};
use dolly_wire::{ErrorCode, MAX_STATE, Rejection, protocol::Source};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Current {
    pub source: Source,
    pub version: String,
    pub body: Arc<str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    at: u64,
    body: Option<Arc<str>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Slot {
    visible: Option<Saved>,
    pending: Option<Saved>,
}

fn reject(code: ErrorCode, text: &str) -> StoreError {
    StoreError::Rejected(Rejection::new(code, text))
}

fn valid(text: &str) -> bool {
    // A current answer adds the frame, ok, values array and entry object.
    dolly_json::parse_with_depth(text.as_bytes(), dolly_json::MAX_DEPTH - 4)
        .is_ok_and(|v| !v.is_null() && dolly_json::canonical(&v) == text)
}

impl Slot {
    fn items(&self) -> impl Iterator<Item = &Saved> {
        self.visible.iter().chain(&self.pending)
    }

    fn size(&self) -> usize {
        // Reserve for either order in which updates of two outputs can publish.
        self.items().filter_map(|v| v.body.as_ref()).map(|x| x.len()).max().unwrap_or(0)
    }

    fn replace(&self, update: Saved, connected: bool) -> Self {
        let old = self.visible.as_ref().and_then(|v| v.body.as_ref());
        if old == update.body.as_ref() {
            return Self { visible: self.visible.clone(), pending: None };
        }
        if connected {
            Self { visible: self.visible.clone(), pending: Some(update) }
        } else {
            Self { visible: update.body.is_some().then_some(update), pending: None }
        }
    }

    pub(super) fn due(&self, before: Option<u64>) -> Option<u64> {
        self.pending.as_ref().map(|v| v.at).filter(|at| before.is_none_or(|n| *at <= n))
    }

    pub(super) fn published(&self) -> Self {
        Self { visible: self.pending.clone().filter(|v| v.body.is_some()), pending: None }
    }

    pub(super) fn save(&self, w: &Writer, port: &str) -> Result<()> {
        if self.visible.is_none() && self.pending.is_none() {
            w.run("DELETE FROM meta WHERE key='current/' || ?1", [port])?;
        } else {
            let text = serde_json::to_string(self).expect("serializable current value");
            w.one(
                "INSERT OR REPLACE INTO meta(key,value) VALUES ('current/' || ?1,?2)",
                (port, text),
            )?;
        }
        Ok(())
    }

    pub(super) fn install(self, m: &mut Mirror, port: String) {
        if self.visible.is_none() && self.pending.is_none() {
            m.current.remove(&port);
        } else {
            m.current.insert(port, self);
        }
    }
}

impl Store {
    pub(super) fn source(&self, reader: &str, port: &str) -> Source {
        let (sender, output) = split_address(port);
        let a = self.mirror.modules[reader].identity.as_bytes();
        let b = self.mirror.modules[sender].identity.as_bytes();
        Source {
            module: hex(&self.keyed(&[b"sender", a, b])),
            output: hex(&self.keyed(&[b"output", a, b, output.as_bytes()])),
        }
    }

    /// A read neither consumes a queue position nor confers attachment rights.
    pub fn current(&self, reader: &str, input: &str) -> Result<Vec<Current>> {
        let owner = self.module(reader)?;
        if !self.graph.ports[reader].inputs.iter().any(|p| p == input) {
            return Err(reject(ErrorCode::Denied, "not an input"));
        }
        let mut values = Vec::new();
        if owner.paused || self.mirror.current.is_empty() {
            return Ok(values);
        }
        let address = format!("{reader}.{input}");
        for hub in self.plan.sources.get(&address).into_iter().flatten() {
            for port in &self.graph.hubs[hub].from {
                let Some(saved) = self.mirror.current.get(port).and_then(|s| s.visible.as_ref())
                else {
                    continue;
                };
                let source = self.source(reader, port);
                let version = hex(&self.keyed(&[
                    b"current",
                    source.output.as_bytes(),
                    &saved.at.to_be_bytes(),
                ]));
                values.push(Current {
                    source,
                    version,
                    body: saved.body.clone().expect("visible value"),
                });
            }
        }
        values.sort_unstable_by(|a, b| a.source.output.cmp(&b.source.output));
        Ok(values)
    }

    pub(super) fn prepare_values(
        &self,
        module: &str,
        c: &Commit,
    ) -> Result<BTreeMap<String, Slot>> {
        let mut changes = BTreeMap::new();
        if c.current.is_empty() {
            return Ok(changes);
        }
        let ports = &self.graph.ports[module].outputs;
        for (local, v) in &c.current {
            if !ports.contains(local) {
                return Err(reject(ErrorCode::Denied, "not an output"));
            }
            let key = format!("{module}.{local}");
            let body = if v.is_null() {
                None
            } else {
                let text = dolly_json::canonical(v);
                if text.len() > MAX_STATE {
                    return Err(reject(ErrorCode::TooLarge, "current value is too large"));
                }
                if !valid(&text) {
                    return Err(reject(
                        ErrorCode::BadShape,
                        "invalid or deeply nested current value",
                    ));
                }
                Some(Arc::from(text))
            };
            let old = self.mirror.current.get(&key).cloned().unwrap_or_default();
            if old.pending.as_ref().is_some_and(|p| p.body == body) {
                continue;
            }
            let next =
                old.replace(Saved { at: c.version, body }, self.plan.routes.contains_key(&key));
            if next != old {
                changes.insert(key, next);
            }
        }
        let size: usize = ports
            .iter()
            .map(|p| {
                let key = format!("{module}.{p}");
                changes.get(&key).or_else(|| self.mirror.current.get(&key)).map_or(0, Slot::size)
            })
            .sum();
        if size > MAX_STATE {
            return Err(reject(
                ErrorCode::TooLarge,
                "current values exceed their combined size limit",
            ));
        }
        Ok(changes)
    }

    pub(super) fn due_value(&self, port: &str) -> Option<u64> {
        self.mirror.current.get(port)?.due(self.mirror.outputs[port].queue.front().map(|q| q.0))
    }
}

pub(super) fn restore(db: &Connection, graph: &Graph, m: &mut Mirror) -> Result<()> {
    let mut statement =
        db.prepare("SELECT substr(key,9),value FROM meta WHERE key GLOB 'current/*'")?;
    let mut rows = statement.query([])?;
    let mut sizes = BTreeMap::<String, usize>::new();
    while let Some(row) = rows.next()? {
        let port: String = row.get(0)?;
        let (module, output) = split_address(&port);
        let bad = || StoreError::Corrupt(format!("invalid current value of {port}"));
        if !graph.ports.get(module).is_some_and(|p| p.outputs.iter().any(|o| o == output)) {
            return Err(bad());
        }
        let text: String = row.get(1)?;
        let raw = dolly_json::parse(text.as_bytes()).map_err(|_| bad())?;
        let slot: Slot = serde_json::from_value(raw).map_err(|_| bad())?;
        let size = sizes.entry(module.to_owned()).or_default();
        *size += slot.size();
        let mut previous = 0;
        if *size > MAX_STATE
            || slot == Slot::default()
            || slot.visible.as_ref().is_some_and(|s| s.body.is_none())
        {
            return Err(bad());
        }
        for v in slot.items() {
            if v.at <= previous
                || v.at > m.modules[module].version
                || v.body.as_ref().is_some_and(|b| !valid(b))
            {
                return Err(bad());
            }
            previous = v.at;
        }
        m.current.insert(port, slot);
    }
    Ok(())
}
