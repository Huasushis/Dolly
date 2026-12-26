//! Deployment files: what the modules of one instance may use on this machine.
//!
//! A package names what it needs by *role*. Only this file says what the role
//! stands for, so nothing outside a module's own directories is accessible
//! without an entry here. Addresses are those the worker process can reach.
//!
//! Checking a file proves that it is consistent, not that a service answers.

use crate::manifest::Manifest;
use crate::{ConfigError, Library, Plan, Result, check_format, check_name, ensure, fail};
use dolly_wire::start::ServiceAddress;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};

type ByRole<T> = BTreeMap<String, T>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deployment {
    pub format: u64,
    /// Where the worker runs.
    #[serde(default)]
    pub zone: Zone,
    /// Container networks the worker is attached to.
    #[serde(default)]
    pub networks: Vec<String>,
    #[serde(default)]
    pub services: BTreeMap<String, Service>,
    /// Module name, then role, then service name.
    #[serde(default)]
    pub bindings: BTreeMap<String, ByRole<String>>,
    /// Module name, then role, then an existing folder.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub folders: BTreeMap<String, ByRole<PathBuf>>,
    /// Module name, then role, then a file that contains the secret. Never the
    /// secret itself.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secrets: BTreeMap<String, ByRole<PathBuf>>,
    /// Module name, then role, then the address to accept connections at.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub listeners: BTreeMap<String, ByRole<Listener>>,
    /// Modules that may use the network of this machine without restriction.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub network: BTreeSet<String>,
    /// By module name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub limits: BTreeMap<String, ProcessLimits>,
}

/// Where a module accepts connections. Other machines can only connect if
/// `host` is an address of this machine that they can reach.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Listener {
    pub host: IpAddr,
    /// 0 lets the system choose.
    pub port: u16,
}

/// What all processes of one module may use together.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ProcessLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processes: Option<u64>,
    /// 100 is one processor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<u64>,
    /// Size of the module's own files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_mb: Option<u64>,
}

/// Everything outside its own directories that one module may use.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Grants {
    pub services: ByRole<ServiceAddress>,
    pub folders: ByRole<Folder>,
    /// Files that contain the secrets.
    pub secrets: ByRole<PathBuf>,
    pub listeners: ByRole<Listener>,
    pub network: bool,
    pub limits: ProcessLimits,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Folder {
    pub path: PathBuf,
    pub write: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Zone {
    #[default]
    Host,
    Container,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "kind", rename_all = "lowercase")]
pub enum Service {
    /// Same machine, or same container.
    Loopback { protocol: String, host: String, port: u16, timeout_ms: u64 },
    /// A container port published on this machine's loopback address.
    Published { protocol: String, host: String, port: u16, timeout_ms: u64 },
    /// Another container on a shared network, by service name and inner port.
    Compose { protocol: String, network: String, host: String, port: u16, timeout_ms: u64 },
    /// A listener on the machine that runs the container.
    Gateway { protocol: String, host: String, port: u16, timeout_ms: u64 },
    /// Another machine, by name or address.
    Remote { protocol: String, host: String, port: u16, timeout_ms: u64 },
    /// A Unix domain socket in a directory reserved for such services.
    Unix { protocol: String, path: String, timeout_ms: u64 },
}

impl Default for Deployment {
    fn default() -> Self {
        Deployment {
            format: 1,
            zone: Zone::Host,
            networks: Vec::new(),
            services: BTreeMap::new(),
            bindings: BTreeMap::new(),
            folders: BTreeMap::new(),
            secrets: BTreeMap::new(),
            listeners: BTreeMap::new(),
            network: BTreeSet::new(),
            limits: BTreeMap::new(),
        }
    }
}

/// What each module may use, by module name.
pub type Bindings = BTreeMap<String, Grants>;

/// Entries for roles that the package does not have are mistakes; roles that
/// are required but have no entry are reported before anything starts.
fn check_roles<N, G>(
    kind: &str,
    module: &str,
    needs: &ByRole<N>,
    required: impl Fn(&N) -> bool,
    given: &ByRole<G>,
) -> Result<()> {
    if let Some(role) = given.keys().find(|r| !needs.contains_key(*r)) {
        return fail(format!("module {module} has no {kind} role {role:?}"));
    }
    match needs.iter().find(|(role, need)| required(need) && !given.contains_key(*role)) {
        Some((role, _)) => fail(format!("module {module} requires a {kind} for {role:?}")),
        None => Ok(()),
    }
}

/// Absolute and without `..`, so that it means the same everywhere.
fn check_path(path: &Path) -> Result<()> {
    let plain = path.is_absolute()
        && path.components().all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
    ensure(plain, || format!("{} must be an absolute path without \"..\"", path.display()))
}

impl ProcessLimits {
    fn validate(&self) -> Result<()> {
        let ranges = [
            ("memoryMb", self.memory_mb, 16, 1 << 24),
            ("processes", self.processes, 1, 1 << 20),
            ("cpuPercent", self.cpu_percent, 1, 100_000),
            ("diskMb", self.disk_mb, 1, 1 << 24),
        ];
        for (name, value, low, high) in ranges {
            ensure(value.is_none_or(|v| (low..=high).contains(&v)), || {
                format!("{name} must be in {low}..={high}")
            })?;
        }
        Ok(())
    }
}

impl Deployment {
    /// What every module of the plan may use. A module never learns about
    /// anything that was given to another one.
    pub fn bind(&self, plan: &Plan, library: &Library) -> Result<Bindings> {
        check_format(self.format)?;
        ensure(self.networks.len() <= 16, || "more than 16 networks".into())?;
        for (i, network) in self.networks.iter().enumerate() {
            check_name("network", network)?;
            ensure(!self.networks[..i].contains(network), || {
                format!("network {network} is listed twice")
            })?;
        }
        ensure(self.zone == Zone::Container || self.networks.is_empty(), || {
            "container networks need zone \"container\"".into()
        })?;
        let mut addresses = BTreeMap::new();
        for (name, service) in &self.services {
            check_name("service", name)?;
            let address =
                self.address(service).map_err(|e| ConfigError(format!("service {name}: {e}")))?;
            addresses.insert(name.as_str(), address);
        }
        let named = [
            ("bindings", self.bindings.keys().collect::<Vec<_>>()),
            ("folders", self.folders.keys().collect()),
            ("secrets", self.secrets.keys().collect()),
            ("listeners", self.listeners.keys().collect()),
            ("network", self.network.iter().collect()),
            ("limits", self.limits.keys().collect()),
        ];
        for (section, modules) in named {
            if let Some(name) = modules.into_iter().find(|n| !plan.modules.contains_key(*n)) {
                return fail(format!("{section} name an unknown module {name:?}"));
            }
        }
        let mut result = Bindings::new();
        for (name, module) in &plan.modules {
            let needs = &library.find(&module.package, Some(&module.release))?.manifest;
            result.insert(name.clone(), self.grants(name, needs, &addresses)?);
        }
        Ok(result)
    }

    fn grants(
        &self,
        name: &str,
        needs: &Manifest,
        addresses: &BTreeMap<&str, ServiceAddress>,
    ) -> Result<Grants> {
        let in_module = |e: ConfigError| ConfigError(format!("module {name}: {e}"));
        let bound = self.bindings.get(name).cloned().unwrap_or_default();
        check_roles("service", name, &needs.services, |n| n.required, &bound)?;
        let mut services = BTreeMap::new();
        for (role, target) in bound {
            let Some(address) = addresses.get(target.as_str()) else {
                return fail(format!(
                    "module {name}: {role} is bound to unknown service {target:?}"
                ));
            };
            let wanted = &needs.services[&role].protocol;
            ensure(address.protocol == *wanted, || {
                format!(
                    "module {name}: {role} speaks {wanted}, service {target} speaks {}",
                    address.protocol
                )
            })?;
            services.insert(role, address.clone());
        }
        let given = self.folders.get(name).cloned().unwrap_or_default();
        check_roles("folder", name, &needs.folders, |n| n.required, &given)?;
        let mut folders = BTreeMap::new();
        for (role, path) in given {
            check_path(&path).map_err(in_module)?;
            let write = needs.folders[&role].write;
            folders.insert(role, Folder { path, write });
        }
        let secrets = self.secrets.get(name).cloned().unwrap_or_default();
        check_roles("secret", name, &needs.secrets, |n| n.required, &secrets)?;
        secrets.values().try_for_each(|p| check_path(p)).map_err(in_module)?;
        let listeners = self.listeners.get(name).cloned().unwrap_or_default();
        check_roles("listener", name, &needs.listeners, |n| n.required, &listeners)?;
        let network = self.network.contains(name);
        ensure(needs.network || !network, || {
            format!("module {name} does not ask for unrestricted network access")
        })?;
        ensure(network || !needs.network, || {
            format!(
                "module {name} requires unrestricted network access; \
                 list it under \"network\" to allow this"
            )
        })?;
        let limits = self.limits.get(name).cloned().unwrap_or_default();
        limits.validate().map_err(in_module)?;
        Ok(Grants { services, folders, secrets, listeners, network, limits })
    }

    fn address(&self, service: &Service) -> Result<ServiceAddress> {
        let network = |protocol: &str, host: &str, port: u16, timeout_ms: u64| {
            check_name("protocol", protocol)?;
            ensure(port != 0, || "port must be in 1..=65535".into())?;
            check_timeout(timeout_ms)?;
            Ok(ServiceAddress {
                host: Some(host.to_string()),
                port: Some(port),
                path: None,
                protocol: protocol.to_string(),
                timeout_ms,
            })
        };
        let loopback = |host: &str| {
            ensure(matches!(host, "127.0.0.1" | "::1"), || {
                "host must be 127.0.0.1 or ::1; names such as localhost are ambiguous".into()
            })
        };
        match service {
            Service::Loopback { protocol, host, port, timeout_ms } => {
                loopback(host)?;
                network(protocol, host, *port, *timeout_ms)
            }
            Service::Published { protocol, host, port, timeout_ms } => {
                loopback(host)?;
                ensure(self.zone == Zone::Host, || {
                    "a published port is reachable from the machine, not from inside a container"
                        .into()
                })?;
                network(protocol, host, *port, *timeout_ms)
            }
            Service::Compose { protocol, network: joined, host, port, timeout_ms } => {
                ensure(self.zone == Zone::Container && self.networks.contains(joined), || {
                    format!("the module processes must run in a container on network {joined:?}")
                })?;
                let label = host.len() <= 63
                    && host
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                    && host.starts_with(|c: char| c.is_ascii_lowercase())
                    && !host.ends_with('-');
                ensure(label && host != "localhost", || {
                    "host must be a single service name, not an address".into()
                })?;
                network(protocol, host, *port, *timeout_ms)
            }
            Service::Gateway { protocol, host, port, timeout_ms } => {
                ensure(self.zone == Zone::Container && host == "host.docker.internal", || {
                    "a gateway needs zone \"container\" and host host.docker.internal".into()
                })?;
                network(protocol, host, *port, *timeout_ms)
            }
            Service::Remote { protocol, host, port, timeout_ms } => {
                let name = host.len() <= 253
                    && host.split('.').all(|part| {
                        (1..=63).contains(&part.len())
                            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    });
                let local = host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
                    || host.eq_ignore_ascii_case("localhost");
                ensure((name || host.parse::<IpAddr>().is_ok()) && !local, || {
                    "host must be the name or address of another machine".into()
                })?;
                network(protocol, host, *port, *timeout_ms)
            }
            Service::Unix { protocol, path, timeout_ms } => {
                check_name("protocol", protocol)?;
                check_socket_path(path)?;
                check_timeout(*timeout_ms)?;
                Ok(ServiceAddress {
                    host: None,
                    port: None,
                    path: Some(path.clone()),
                    protocol: protocol.clone(),
                    timeout_ms: *timeout_ms,
                })
            }
        }
    }
}

fn check_timeout(ms: u64) -> Result<()> {
    ensure((10..=60_000).contains(&ms), || "timeout_ms must be in 10..=60000".into())
}

/// Sockets must be in a directory set aside for this purpose, so that a file
/// cannot point a module at the control socket of another program.
fn check_socket_path(path: &str) -> Result<()> {
    let own = path.strip_prefix("/run/user/").and_then(|p| p.split_once('/'));
    let rest = match own {
        Some((uid, rest)) if uid.bytes().all(|b| b.is_ascii_digit()) => {
            rest.strip_prefix("dolly-services/")
        }
        _ => path.strip_prefix("/run/dolly-services/"),
    };
    let plain = |part: &str| {
        !matches!(part, "" | "." | "..")
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    };
    ensure(path.len() <= 100 && rest.is_some_and(|r| r.split('/').all(plain)), || {
        "path must be inside /run/dolly-services or /run/user/UID/dolly-services".into()
    })
}
