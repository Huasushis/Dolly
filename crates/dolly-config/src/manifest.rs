//! `dolly-package.json`: what a module package declares about itself.

use crate::{Result, check_format, check_name, ensure, fail};
use dolly_graph::Ports;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub const FILE_NAME: &str = "dolly-package.json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Manifest {
    pub format: u64,
    pub name: String,
    /// `major.minor.patch`.
    pub release: String,
    /// One line for people choosing a package.
    #[serde(default)]
    pub summary: String,
    /// Version of the private state layout. Increase it when older state
    /// cannot be read any more.
    pub state_format: u64,
    pub run: Run,
    pub ports: Ports,
    #[serde(default)]
    pub fields: BTreeMap<String, Field>,
    /// What an operator can ask the running module to do.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub actions: BTreeMap<String, Action>,
    /// Numbers in the state of the module that people want to watch.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metrics: BTreeMap<String, Metric>,
    /// Services the module connects to by itself, by role.
    #[serde(default)]
    pub services: BTreeMap<String, ServiceNeed>,
    /// Folders of the user that the module reads or writes, by role.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub folders: BTreeMap<String, FolderNeed>,
    /// Passwords, keys and similar, by role.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secrets: BTreeMap<String, SecretNeed>,
    /// Network addresses at which the module accepts connections, by role.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub listeners: BTreeMap<String, ServiceNeed>,
    /// Whether the module has to reach addresses that cannot be listed as
    /// services. It can then also reach everything on this machine.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub network: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub runtime: Runtime,
    /// Program file, relative to the package directory.
    pub entry: String,
    #[serde(default)]
    pub start: Start,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runtime {
    /// `python3 entry`
    Python,
    /// `node entry`
    Node,
    /// The entry is an executable file.
    Native,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Start {
    /// The process runs as long as the instance does.
    #[default]
    Resident,
    /// The process is started when a message waits and may end when done.
    OnDemand,
}

/// A request of an operator to the module, such as "clear the cache".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    /// One line for the person who asks.
    pub summary: String,
    /// What can be said in addition.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, Field>,
}

/// A number in the saved state of the module. The host reads it there, so the
/// module does not have to report anything.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metric {
    /// One line that says what is counted or measured.
    pub summary: String,
    /// Where it is in the state, as a JSON Pointer (RFC 6901). Empty if the
    /// whole state is the number.
    #[serde(default)]
    pub at: String,
}

impl Metric {
    /// `None` if there is no number at this place, for example before the
    /// first step.
    pub fn read(&self, state: &Value) -> Option<f64> {
        state.pointer(&self.at)?.as_f64()
    }
}

impl Action {
    /// Checks what an operator gave and adds the defaults.
    pub fn complete(&self, given: &BTreeMap<String, Value>) -> Result<BTreeMap<String, Value>> {
        let mut values: BTreeMap<String, Value> =
            self.fields.iter().map(|(name, field)| (name.clone(), field.default())).collect();
        for (name, value) in given {
            let Some(field) = self.fields.get(name) else {
                return fail(format!("the action has no field {name:?}"));
            };
            field.check(value).map_err(|e| crate::ConfigError(format!("field {name}: {e}")))?;
            values.insert(name.clone(), value.clone());
        }
        Ok(values)
    }
}

/// A parameter that instance templates may set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "kind", rename_all = "lowercase")]
pub enum Field {
    Int {
        min: i64,
        max: i64,
        default: i64,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        description: String,
    },
    Bool {
        default: bool,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        description: String,
    },
    Choice {
        options: Vec<String>,
        default: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        description: String,
    },
    /// Free text. Not for passwords or keys: values are stored and shown.
    #[serde(rename_all = "camelCase")]
    Text {
        max_length: u64,
        default: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        description: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceNeed {
    /// Name of the application protocol, such as `scale-1`. A deployment can
    /// only bind a service that declares the same protocol.
    pub protocol: String,
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderNeed {
    /// Without it the module can only read.
    #[serde(default)]
    pub write: bool,
    pub required: bool,
    /// For the person who decides which folder to give.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretNeed {
    pub required: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

const INT_RANGE: std::ops::RangeInclusive<i64> = -(1 << 31)..=(1 << 31) - 1;

impl Manifest {
    pub fn validate(&self) -> Result<()> {
        check_format(self.format)?;
        check_name("package name", &self.name)?;
        ensure(parse_release(&self.release).is_some(), || {
            format!("release {:?} must have the form 1.2.3", self.release)
        })?;
        ensure(self.summary.chars().count() <= 200, || "summary exceeds 200 characters".into())?;
        ensure((1..=65_535).contains(&self.state_format), || {
            "stateFormat must be in 1..=65535".into()
        })?;
        check_entry(&self.run.entry)?;
        for (side, ports) in [("in", &self.ports.inputs), ("out", &self.ports.outputs)] {
            ensure(ports.len() <= 32, || format!("more than 32 ports in {side:?}"))?;
            let mut seen = BTreeSet::new();
            for port in ports {
                check_name("port", port)?;
                ensure(seen.insert(port), || format!("port {port} is listed twice in {side:?}"))?;
            }
        }
        check_fields(&self.fields)?;
        ensure(self.actions.len() <= 32, || "more than 32 actions".into())?;
        for (name, action) in &self.actions {
            check_name("action", name)?;
            let length = action.summary.chars().count();
            ensure((1..=200).contains(&length), || {
                format!("action {name}: the summary needs 1 to 200 characters")
            })?;
            check_fields(&action.fields)
                .map_err(|e| crate::ConfigError(format!("action {name}: {e}")))?;
        }
        ensure(self.metrics.len() <= 32, || "more than 32 metrics".into())?;
        for (name, metric) in &self.metrics {
            check_name("metric", name)?;
            let length = metric.summary.chars().count();
            ensure((1..=200).contains(&length), || {
                format!("metric {name}: the summary needs 1 to 200 characters")
            })?;
            ensure(is_pointer(&metric.at), || {
                format!("metric {name}: {:?} is not a JSON Pointer such as \"/total\"", metric.at)
            })?;
        }
        let counts =
            [self.services.len(), self.folders.len(), self.secrets.len(), self.listeners.len()];
        ensure(counts.iter().all(|n| *n <= 32), || {
            "more than 32 services, folders, secrets or listeners".into()
        })?;
        for (role, need) in self.services.iter().chain(&self.listeners) {
            check_name("role", role)?;
            check_name("protocol", &need.protocol)?;
        }
        self.folders.keys().chain(self.secrets.keys()).try_for_each(|r| check_name("role", r))?;
        Ok(())
    }
}

fn check_fields(fields: &BTreeMap<String, Field>) -> Result<()> {
    ensure(fields.len() <= 64, || "more than 64 fields".into())?;
    for (name, field) in fields {
        check_name("field", name)?;
        field.validate().map_err(|e| crate::ConfigError(format!("field {name}: {e}")))?;
    }
    Ok(())
}

fn is_pointer(text: &str) -> bool {
    let escapes = text.split('~').skip(1).all(|rest| rest.starts_with(['0', '1']));
    text.len() <= 256 && (text.is_empty() || text.starts_with('/')) && escapes
}

/// The program must be a plain relative path inside the package.
fn check_entry(entry: &str) -> Result<()> {
    let inside = !entry.is_empty()
        && !entry.contains(['\0', '\\'])
        && entry.split('/').all(|part| !matches!(part, "" | "." | ".."));
    ensure(inside, || format!("run.entry {entry:?} must be a relative path inside the package"))
}

pub fn parse_release(text: &str) -> Option<(u32, u32, u32)> {
    let mut parts = text.split('.').map(|p| {
        let digits = (1..=6).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| p.parse().ok()).flatten()
    });
    let release = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(release)
}

impl Field {
    fn validate(&self) -> Result<()> {
        match self {
            Field::Int { min, max, .. } => {
                ensure(INT_RANGE.contains(min) && INT_RANGE.contains(max) && min <= max, || {
                    "min and max must be 32-bit integers with min <= max".into()
                })?;
            }
            Field::Bool { .. } => {}
            Field::Choice { options, .. } => {
                let distinct: BTreeSet<_> = options.iter().collect();
                ensure(
                    distinct.len() == options.len() && (1..=64).contains(&options.len()),
                    || "options must be 1 to 64 distinct names".into(),
                )?;
                options.iter().try_for_each(|o| check_name("option", o))?;
            }
            Field::Text { max_length, .. } => {
                ensure((1..=4096).contains(max_length), || "maxLength must be in 1..=4096".into())?;
            }
        }
        self.check(&self.default()).map_err(|e| crate::ConfigError(format!("default: {e}")))
    }

    pub fn default(&self) -> Value {
        match self {
            Field::Int { default, .. } => (*default).into(),
            Field::Bool { default, .. } => (*default).into(),
            Field::Choice { default, .. } | Field::Text { default, .. } => default.clone().into(),
        }
    }

    /// Whether a value may be assigned. Types are never converted.
    pub fn check(&self, value: &Value) -> Result<()> {
        let ok = match self {
            Field::Int { min, max, .. } => {
                value.as_i64().is_some_and(|n| (*min..=*max).contains(&n))
            }
            Field::Bool { .. } => value.is_boolean(),
            Field::Choice { options, .. } => {
                value.as_str().is_some_and(|s| options.iter().any(|o| o == s))
            }
            Field::Text { max_length, .. } => {
                value.as_str().is_some_and(|s| s.chars().count() as u64 <= *max_length)
            }
        };
        if ok {
            return Ok(());
        }
        fail(match self {
            Field::Int { min, max, .. } => format!("{value} is not an integer in {min}..={max}"),
            Field::Bool { .. } => format!("{value} is not true or false"),
            Field::Choice { options, .. } => {
                format!("{value} is not one of {}", options.join(", "))
            }
            Field::Text { max_length, .. } => {
                format!("the value is not a string of at most {max_length} characters")
            }
        })
    }
}
