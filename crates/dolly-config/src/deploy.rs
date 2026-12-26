//! Deployment files: which service a module role is connected to, as an
//! address that is valid **from inside the module process**.
//!
//! Checking a file proves that it is consistent, not that a service answers.

use crate::{ConfigError, Library, Plan, Result, check_format, check_name, ensure, fail};
use dolly_wire::start::ServiceAddress;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deployment {
    pub format: u64,
    /// Where the module processes run.
    pub zone: Zone,
    /// Container networks the module processes are attached to.
    pub networks: Vec<String>,
    pub services: BTreeMap<String, Service>,
    /// Module name, then role, then service name.
    pub bindings: BTreeMap<String, BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Zone {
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
        }
    }
}

pub type Bindings = BTreeMap<String, BTreeMap<String, ServiceAddress>>;

impl Deployment {
    /// Addresses for every module of the plan. Modules without a binding get
    /// an empty map; a module never learns about another module's services.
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
        if let Some(name) = self.bindings.keys().find(|n| !plan.modules.contains_key(*n)) {
            return fail(format!("bindings name an unknown module {name:?}"));
        }
        let mut result = Bindings::new();
        for (name, module) in &plan.modules {
            let needs = &library.find(&module.package, Some(&module.release))?.manifest.services;
            let empty = BTreeMap::new();
            let given = self.bindings.get(name).unwrap_or(&empty);
            if let Some(role) = given.keys().find(|r| !needs.contains_key(*r)) {
                return fail(format!("module {name} has no service role {role:?}"));
            }
            let mut bound = BTreeMap::new();
            for (role, need) in needs {
                let Some(target) = given.get(role) else {
                    ensure(!need.required, || {
                        format!("module {name} requires a service for {role:?}")
                    })?;
                    continue;
                };
                let Some(address) = addresses.get(target.as_str()) else {
                    return fail(format!(
                        "module {name}: {role} is bound to unknown service {target:?}"
                    ));
                };
                ensure(address.protocol == need.protocol, || {
                    format!(
                        "module {name}: {role} speaks {}, service {target} speaks {}",
                        need.protocol, address.protocol
                    )
                })?;
                bound.insert(role.clone(), address.clone());
            }
            result.insert(name.clone(), bound);
        }
        Ok(result)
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
