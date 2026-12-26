//! Turns what a deployment file promises into something modules can be given,
//! and refuses entries that would undermine the confinement.

use crate::resources::{self, Groups};
use crate::supervisor::Services;
use crate::{HostError, Result, fail};
use dolly_config::deploy::{Bindings, Grants};
use std::collections::{BTreeMap, BTreeSet};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What one module gets for as long as the worker runs.
#[derive(Clone, Default)]
pub struct Prepared {
    pub grants: Grants,
    pub listeners: BTreeMap<String, Arc<TcpListener>>,
    pub reach: Services,
}

/// The system call filter disallows Unix sockets for confined modules that
/// share the host network, including sockets used to reach a named service.
pub(crate) fn check_services(bindings: &Bindings, confined: bool) -> Result<()> {
    for (module, grants) in bindings {
        if confined
            && grants.network
            && let Some((role, _)) = grants.services.iter().find(|(_, s)| s.path.is_some())
        {
            return fail(format!(
                "module {module} cannot use the Unix socket of service {role} while confined \
                 with unrestricted network access"
            ));
        }
    }
    Ok(())
}

/// `protected` are directories that belong to Dolly itself. What modules have
/// been given `before` is given again where nothing has changed, so that a
/// listener keeps the connections that wait at it.
pub fn prepare(
    bindings: Bindings,
    protected: &[&Path],
    groups: Option<&Groups>,
    before: &BTreeMap<String, Prepared>,
) -> Result<BTreeMap<String, Prepared>> {
    let protected: Vec<PathBuf> = protected.iter().filter_map(|p| p.canonicalize().ok()).collect();
    let mut paths: Vec<(&str, &Path, bool)> = Vec::new();
    for (module, grants) in &bindings {
        let in_module = |e: String| HostError(format!("module {module}: {e}"));
        resources::check(groups, &grants.limits).map_err(|e| in_module(e.0))?;
        for (role, folder) in &grants.folders {
            check_place(&folder.path, &protected)
                .map_err(|e| in_module(format!("folder {role}: {e}")))?;
            if !folder.path.is_dir() {
                return fail(format!("module {module}: {} is not a folder", folder.path.display()));
            }
            paths.push((module, &folder.path, folder.write));
        }
        for (role, path) in &grants.secrets {
            check_place(path, &[]).map_err(|e| in_module(format!("secret {role}: {e}")))?;
            paths.push((module, path, false));
        }
    }
    // Otherwise that module could put a link in the way, and the next start
    // would give the other one something that nobody intended.
    for (module, path, _) in &paths {
        let outer = paths.iter().find(|(other, outer, write)| {
            other != module && *write && path != outer && path.starts_with(outer)
        });
        if let Some((other, outer, _)) = outer {
            return fail(format!(
                "module {module} is given {}, which module {other} could replace because it may \
                 write to {}",
                path.display(),
                outer.display()
            ));
        }
    }
    let addresses = bindings.values().flat_map(|g| g.listeners.values()).filter(|l| l.port != 0);
    let mut seen = BTreeSet::new();
    if let Some(l) = addresses.map(|l| (l.host, l.port)).find(|l| !seen.insert(*l)) {
        return fail(format!("two listeners have the address {}", SocketAddr::from(l)));
    }
    let prepared = |(name, grants): (String, Grants)| {
        let prepared = one(&name, grants, before)?;
        Ok((name, prepared))
    };
    bindings.into_iter().map(prepared).collect()
}

fn check_place(path: &Path, protected: &[PathBuf]) -> std::result::Result<(), String> {
    let real = path.canonicalize().map_err(|e| format!("{}: {e}", path.display()))?;
    if real != path {
        return Err(format!("{} contains a link; write {}", path.display(), real.display()));
    }
    match protected.iter().find(|p| path.starts_with(p) || p.starts_with(path)) {
        Some(p) => Err(format!(
            "{} overlaps with {}, where Dolly keeps its own data",
            path.display(),
            p.display()
        )),
        None => Ok(()),
    }
}

fn one(module: &str, grants: Grants, before: &BTreeMap<String, Prepared>) -> Result<Prepared> {
    let own = before.get(module);
    let mut listeners = BTreeMap::new();
    for (role, wanted) in &grants.listeners {
        // Another module may have had the address until now.
        let open = own
            .filter(|p| p.grants.listeners.get(role) == Some(wanted))
            .map(|p| &p.listeners[role])
            .or_else(|| {
                let same = |p: &&Prepared| {
                    p.grants
                        .listeners
                        .iter()
                        .find(|(_, l)| *l == wanted)
                        .map(|(role, _)| role.clone())
                };
                let mut all = before.values().filter(|_| wanted.port != 0);
                all.find_map(|p| same(&p).map(|role| &p.listeners[&role]))
            });
        if let Some(open) = open {
            listeners.insert(role.clone(), open.clone());
            continue;
        }
        let address = SocketAddr::new(wanted.host, wanted.port);
        let listener = TcpListener::bind(address).map_err(|e| {
            HostError(format!("module {module}: listener {role} at {address}: {e}"))
        })?;
        listeners.insert(role.clone(), Arc::new(listener));
    }
    let known = |role: &String| own.and_then(|p| p.reach.get(role)).cloned().unwrap_or_default();
    let reach = grants.services.keys().map(|role| (role.clone(), known(role))).collect();
    Ok(Prepared { grants, listeners, reach })
}
