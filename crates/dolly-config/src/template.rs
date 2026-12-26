//! Instance templates: modules, parameters and connections.

use crate::component::{Component, ComponentCopy};
use crate::manifest::{Manifest, Start, parse_release};
use crate::{Library, Result, check_format, check_label, check_name, ensure, fail};
use dolly_graph::{Feedback, Graph, Hub, Ports};
use dolly_store::Limits;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Template {
    pub format: u64,
    pub label: String,
    /// Parameters for every module of a package, by package name.
    #[serde(default)]
    pub defaults: BTreeMap<String, BTreeMap<String, Value>>,
    #[serde(default)]
    pub modules: BTreeMap<String, ModuleEntry>,
    /// Parts that can be used several times, see [`crate::component`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub components: BTreeMap<String, Component>,
    /// Uses of components. Their names are modules for everybody outside.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub copies: BTreeMap<String, ComponentCopy>,
    #[serde(default)]
    pub hubs: BTreeMap<String, Hub>,
    #[serde(default)]
    pub feedback: Vec<Feedback>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub limits: Limits,
}

fn is_default(limits: &Limits) -> bool {
    *limits == Limits::default()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleEntry {
    pub package: String,
    /// Without it, a new module gets the highest installed release and an
    /// existing one keeps the release it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    pub label: String,
    #[serde(default)]
    pub set: BTreeMap<String, Value>,
}

/// One module with everything decided: exact package contents and parameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ResolvedModule {
    pub package: String,
    pub release: String,
    /// Digest of the package files, so that a changed package is noticed.
    pub digest: String,
    pub state_format: u64,
    pub start: Start,
    pub values: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Plan {
    pub graph: Graph,
    pub modules: BTreeMap<String, ResolvedModule>,
    pub limits: Limits,
}

impl Template {
    /// Checks the template against the installed packages. `existing` holds
    /// the modules of the instance being changed; empty for a new instance.
    pub fn compile(
        &self,
        library: &Library,
        rev: u64,
        existing: &BTreeMap<String, ResolvedModule>,
    ) -> Result<Plan> {
        check_format(self.format)?;
        check_label(&self.label)?;
        let plan = self.expand()?.compile_flat(library, rev, existing)?;
        self.check_ports(&plan.graph.ports)?;
        Ok(plan)
    }

    /// Members of all loops, whether they are permitted or not.
    pub fn loops(&self) -> Result<Vec<Vec<String>>> {
        let flat = self.expand()?;
        let ports = flat.modules.keys().map(|m| (m.clone(), Ports::default())).collect();
        let graph = Graph { rev: 1, ports, hubs: flat.hubs, feedback: Vec::new() };
        Ok(dolly_graph::loops(&graph))
    }

    fn compile_flat(
        &self,
        library: &Library,
        rev: u64,
        existing: &BTreeMap<String, ResolvedModule>,
    ) -> Result<Plan> {
        ensure((1..=64).contains(&self.modules.len()), || {
            "an instance has 1 to 64 modules".into()
        })?;
        ensure(self.hubs.len() <= 128, || "an instance has at most 128 hubs".into())?;

        let mut manifests: BTreeMap<&str, Vec<&Manifest>> = BTreeMap::new();
        let mut modules = BTreeMap::new();
        let mut ports = BTreeMap::new();
        for (name, entry) in &self.modules {
            check_name("module", name)?;
            check_label(&entry.label)?;
            let in_module =
                |e: crate::ConfigError| crate::ConfigError(format!("module {name}: {e}"));
            let keep = existing.get(name).filter(|m| m.package == entry.package);
            let wanted = entry.release.as_deref().or(keep.map(|m| m.release.as_str()));
            let installed = library.find(&entry.package, wanted).map_err(in_module)?;
            let manifest = &installed.manifest;
            if let Some(old) = keep.filter(|m| m.release == manifest.release) {
                ensure(old.digest == installed.digest, || {
                    format!(
                        "module {name}: package {} {} differs from the one this instance uses",
                        manifest.name, manifest.release
                    )
                })?;
            }
            manifests.entry(&entry.package).or_default().push(manifest);

            let mut values: BTreeMap<String, Value> =
                manifest.fields.iter().map(|(k, f)| (k.clone(), f.default())).collect();
            let shared = self.defaults.get(&entry.package).into_iter().flatten();
            for (key, value) in shared.chain(&entry.set) {
                assign(manifest, &mut values, key, value).map_err(in_module)?;
            }
            ports.insert(name.clone(), manifest.ports.clone());
            let resolved = ResolvedModule {
                package: manifest.name.clone(),
                release: manifest.release.clone(),
                digest: installed.digest.clone(),
                state_format: manifest.state_format,
                start: manifest.run.start,
                values,
            };
            modules.insert(name.clone(), resolved);
        }
        for (package, values) in &self.defaults {
            check_name("package", package)?;
            // Unused defaults are checked too, against the highest release.
            if !manifests.contains_key(package.as_str()) {
                let manifest = &library.find(package, None)?.manifest;
                for (key, value) in values {
                    assign(manifest, &mut BTreeMap::new(), key, value)?;
                }
            }
        }
        let relations: usize =
            self.hubs.values().map(|h| h.from.len().saturating_mul(h.to.len())).sum();
        ensure(relations <= 65_536, || "the hubs join more than 65536 pairs of ports".into())?;
        for (name, hub) in &self.hubs {
            ensure(hub.capacity <= 65_536, || format!("hub {name}: capacity exceeds 65536"))?;
        }
        for f in &self.feedback {
            ensure(f.budget <= 1_000_000, || "a feedback budget exceeds 1000000".into())?;
        }
        self.limits.validate().map_err(crate::ConfigError)?;
        let graph = Graph { rev, ports, hubs: self.hubs.clone(), feedback: self.feedback.clone() };
        dolly_graph::compile(&graph).map_err(|e| crate::ConfigError(e.to_string()))?;
        Ok(Plan { graph, modules, limits: self.limits.clone() })
    }
}

fn assign(
    manifest: &Manifest,
    values: &mut BTreeMap<String, Value>,
    key: &str,
    value: &Value,
) -> Result<()> {
    let Some(field) = manifest.fields.get(key) else {
        return fail(format!("package {} has no field {key:?}", manifest.name));
    };
    field.check(value).map_err(|e| crate::ConfigError(format!("field {key}: {e}")))?;
    values.insert(key.to_string(), value.clone());
    Ok(())
}

impl Plan {
    /// Whether an existing module may continue with its new entry. Its data
    /// belongs to one package and one state layout.
    pub fn check_continuity(&self, old: &BTreeMap<String, ResolvedModule>) -> Result<()> {
        for (name, new) in &self.modules {
            let Some(before) = old.get(name) else { continue };
            ensure(new.package == before.package, || {
                format!(
                    "module {name}: the package cannot change from {} to {}; add a module under a new name",
                    before.package, new.package
                )
            })?;
            ensure(new.state_format == before.state_format, || {
                format!(
                    "module {name}: release {} stores state in layout {}, the data has layout {}",
                    new.release, new.state_format, before.state_format
                )
            })?;
        }
        Ok(())
    }
}

/// Orders releases by number, not by text.
pub(crate) fn release_order(release: &str) -> (u32, u32, u32) {
    parse_release(release).unwrap_or_default()
}
