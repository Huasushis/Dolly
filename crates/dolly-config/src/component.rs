//! Components: parts of a template that can be used several times.
//!
//! A component exists only in the template. Before anything is checked or run,
//! every copy of it is replaced by its modules and hubs, whose names then
//! begin with the name of the copy. No program and no message notices it.

use crate::template::{ModuleEntry, ResolvedModule, Template};
use crate::{ConfigError, MAX_LABEL, Result, check_label, check_name, ensure, fail};
use dolly_graph::{Feedback, Hub, PortAddress, split_address};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Component {
    pub modules: BTreeMap<String, ModuleEntry>,
    #[serde(default)]
    pub hubs: BTreeMap<String, Hub>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub feedback: Vec<Feedback>,
    /// The only ports that can be connected from outside.
    #[serde(default)]
    pub ports: OuterPorts,
}

/// Ports of a component, each of which is a port of one of its modules.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OuterPorts {
    #[serde(default, rename = "in")]
    pub inputs: BTreeMap<String, PortAddress>,
    #[serde(default, rename = "out")]
    pub outputs: BTreeMap<String, PortAddress>,
}

/// One use of a component.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentCopy {
    pub component: String,
    pub label: String,
    /// Parameters by module of the component.
    #[serde(default)]
    pub set: BTreeMap<String, BTreeMap<String, Value>>,
}

/// Name of a module or hub of a component inside a copy.
fn inside(copy: &str, name: &str) -> String {
    format!("{copy}-{name}")
}

fn address_inside(copy: &str, address: &str) -> PortAddress {
    inside(copy, address)
}

fn label_inside(copy: &ComponentCopy, entry: &ModuleEntry) -> String {
    let label = format!("{}: {}", copy.label, entry.label);
    if label.chars().count() <= MAX_LABEL {
        return label;
    }
    label.chars().take(MAX_LABEL - 1).chain(['…']).collect()
}

impl Template {
    /// The same template without components.
    pub fn expand(&self) -> Result<Template> {
        if self.components.is_empty() && self.copies.is_empty() {
            return Ok(self.clone());
        }
        let mut flat =
            Template { components: BTreeMap::new(), copies: BTreeMap::new(), ..self.clone() };
        for name in self.components.keys() {
            check_name("component", name)?;
        }
        for (name, copy) in &self.copies {
            check_name("copy", name)?;
            check_label(&copy.label)?;
            ensure(!self.modules.contains_key(name), || {
                format!("{name} names a module and a copy of a component")
            })?;
        }
        self.connect_outside(&mut flat.hubs)?;
        for (name, copy) in &self.copies {
            self.add_copy(&mut flat, name, copy)
                .map_err(|e| ConfigError(format!("copy {name}: {e}")))?;
        }
        Ok(flat)
    }

    fn component_of(&self, copy: &ComponentCopy) -> Result<&Component> {
        self.components
            .get(&copy.component)
            .ok_or_else(|| ConfigError(format!("there is no component {:?}", copy.component)))
    }

    /// Replaces ports of copies by the ports they stand for.
    fn connect_outside(&self, hubs: &mut BTreeMap<String, Hub>) -> Result<()> {
        for (hub, h) in hubs {
            for (side, addresses) in [("input", &mut h.to), ("output", &mut h.from)] {
                for address in addresses {
                    let (name, port) = split_address(address);
                    let Some(copy) = self.copies.get(name) else {
                        // Otherwise a port that a component does not offer
                        // could be reached by the name it gets in the end.
                        ensure(self.modules.contains_key(name), || {
                            format!("hub {hub}: there is no module or copy {name:?}")
                        })?;
                        continue;
                    };
                    let component = self.component_of(copy)?;
                    let offered = match side {
                        "input" => &component.ports.inputs,
                        _ => &component.ports.outputs,
                    };
                    let Some(inner) = offered.get(port) else {
                        let text = format!(
                            "hub {hub}: component {} offers no {side} {port:?}",
                            copy.component
                        );
                        return fail(text);
                    };
                    *address = address_inside(name, inner);
                }
            }
        }
        Ok(())
    }

    fn add_copy(&self, flat: &mut Template, name: &str, copy: &ComponentCopy) -> Result<()> {
        let component = self.component_of(copy)?;
        for module in copy.set.keys() {
            ensure(component.modules.contains_key(module), || {
                format!("component {} has no module {module:?}", copy.component)
            })?;
        }
        // Check local references before adding the copy prefix. Otherwise a
        // missing member could resolve to an unrelated top-level module.
        for (hub, definition) in &component.hubs {
            check_name("hub", hub)?;
            for address in definition.from.iter().chain(&definition.to) {
                ensure(component.modules.contains_key(split_address(address).0), || {
                    format!("hub {hub} names {address} outside the component")
                })?;
            }
        }
        for feedback in &component.feedback {
            for member in &feedback.members {
                ensure(component.modules.contains_key(member), || {
                    format!("feedback names {member} outside the component")
                })?;
            }
        }
        let offered = component.ports.inputs.iter().chain(&component.ports.outputs);
        for (port, address) in offered {
            check_name("port", port)?;
            ensure(component.modules.contains_key(split_address(address).0), || {
                format!("port {port} of component {} leads nowhere", copy.component)
            })?;
        }
        for (module, entry) in &component.modules {
            check_name("module", module)?;
            check_label(&entry.label)?;
            let mut set = entry.set.clone();
            set.extend(copy.set.get(module).cloned().unwrap_or_default());
            let entry = ModuleEntry { label: label_inside(copy, entry), set, ..entry.clone() };
            let full = inside(name, module);
            ensure(flat.modules.insert(full.clone(), entry).is_none(), || {
                format!("there is already a module {full}")
            })?;
        }
        for (hub, h) in &component.hubs {
            let all = |side: &[String]| side.iter().map(|a| address_inside(name, a)).collect();
            let h = Hub { from: all(&h.from), to: all(&h.to), capacity: h.capacity };
            let full = inside(name, hub);
            ensure(flat.hubs.insert(full.clone(), h).is_none(), || {
                format!("there is already a hub {full}")
            })?;
        }
        flat.feedback.extend(component.feedback.iter().map(|f| Feedback {
            members: f.members.iter().map(|m| inside(name, m)).collect(),
            budget: f.budget,
        }));
        Ok(())
    }

    /// Even an unused public port must resolve in the declared direction.
    pub(crate) fn check_ports(&self, ports: &BTreeMap<String, dolly_graph::Ports>) -> Result<()> {
        for (name, copy) in &self.copies {
            let component = self.component_of(copy)?;
            for (inputs, offered) in
                [(true, &component.ports.inputs), (false, &component.ports.outputs)]
            {
                for (port, address) in offered {
                    let (member, inner) = split_address(address);
                    let declared = &ports[&inside(name, member)];
                    let side = if inputs { &declared.inputs } else { &declared.outputs };
                    ensure(side.iter().any(|p| p == inner), || {
                        format!("copy {name}: port {port} leads to an undeclared port {address}")
                    })?;
                }
            }
        }
        Ok(())
    }

    /// Names for people, by module name after expansion.
    pub fn labels(&self) -> BTreeMap<String, String> {
        let mut labels: BTreeMap<String, String> =
            self.modules.iter().map(|(n, m)| (n.clone(), m.label.clone())).collect();
        for (name, copy) in &self.copies {
            let modules = self.components.get(&copy.component).map(|c| &c.modules);
            labels.extend(
                modules
                    .into_iter()
                    .flatten()
                    .map(|(m, e)| (inside(name, m), label_inside(copy, e))),
            );
        }
        labels
    }

    /// The same template with exactly the releases of `modules`. Components
    /// are expanded if their copies have different ones.
    pub fn pinned(&self, modules: &BTreeMap<String, ResolvedModule>) -> Template {
        let mut pinned = self.clone();
        for (name, entry) in &mut pinned.modules {
            entry.release = modules.get(name).map(|m| m.release.clone());
        }
        for (component, c) in &mut pinned.components {
            let copies: Vec<&String> = self
                .copies
                .iter()
                .filter(|(_, u)| u.component == *component)
                .map(|u| u.0)
                .collect();
            for (module, entry) in &mut c.modules {
                let mut releases: Vec<&String> = copies
                    .iter()
                    .filter_map(|copy| modules.get(&inside(copy, module)))
                    .map(|m| &m.release)
                    .collect();
                releases.dedup();
                match releases.as_slice() {
                    [] => {}
                    [one] => entry.release = Some((*one).clone()),
                    _ => {
                        let flat = self.expand().expect("it was compiled before");
                        return flat.pinned(modules);
                    }
                }
            }
        }
        pinned
    }
}
