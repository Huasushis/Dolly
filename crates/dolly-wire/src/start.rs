//! Startup configuration of a module process.
//!
//! The host passes one JSON object through an inherited, read-only file
//! descriptor whose number is in the environment variable [`CONFIG_FD`]. It
//! contains only what concerns this module and does not change while the
//! process lives.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const CONFIG_FD: &str = "DOLLY_CONFIG_FD";
/// Largest startup configuration, in bytes.
pub const MAX_CONFIG: usize = 262_144;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartConfig {
    /// Version of this structure: 1.
    pub format: u64,
    /// Name of the module in the instance template.
    pub module: String,
    /// Identity of this installed copy. Survives restarts; a cloned instance
    /// gets different ones.
    pub mid: String,
    pub package: String,
    pub release: String,
    /// Version of the private state layout the package declares.
    pub state_format: u64,
    /// Version of the instance configuration the values come from.
    pub cfg: u64,
    /// `resident`, or `on-demand` if the process may end when it has no work.
    pub start: String,
    /// Which of the module's own ports are connected to anything.
    pub connected: Connected,
    /// Identity of this run of the host. All modules started by one host
    /// process see the same value; it changes when the host restarts.
    pub run: String,
    /// Effective parameters: package defaults, then instance defaults, then
    /// the module's own settings.
    pub values: BTreeMap<String, Value>,
    /// Names of the actions the package declares. The program must be able to
    /// carry out each of them.
    #[serde(default)]
    pub actions: Vec<String>,
    /// Services bound to this module, by role. Unbound optional roles are absent.
    pub services: BTreeMap<String, ServiceAddress>,
    /// Folders given to this module, by role, as absolute paths.
    #[serde(default)]
    pub folders: BTreeMap<String, String>,
    /// Secrets given to this module, by role: numbers of open descriptors to
    /// read them from.
    #[serde(default)]
    pub secrets: BTreeMap<String, i32>,
    /// Sockets that already accept connections, by role.
    #[serde(default)]
    pub listeners: BTreeMap<String, Listening>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Listening {
    /// Number of the open descriptor.
    pub fd: i32,
    pub protocol: String,
    /// The address others can connect to.
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Connected {
    #[serde(rename = "in")]
    pub inputs: Vec<String>,
    #[serde(rename = "out")]
    pub outputs: Vec<String>,
}

/// Where to reach a service, seen from the module process.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceAddress {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub port: Option<u16>,
    /// A Unix domain socket, instead of `host` and `port`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub path: Option<String>,
    pub protocol: String,
    pub timeout_ms: u64,
}
