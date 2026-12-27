//! The directory of an instance: creation, locking, identity, configuration.
//!
//! ```text
//! ROOT/instance.json          identity, written once
//! ROOT/state/local.db         all data and the configuration, see dolly-store
//! ROOT/state/modules/ID/data  working directory of one module
//! ROOT/state/cache/ID         temporary files of one module, may be deleted
//! ROOT/state/logs/            diagnostic output of the modules
//! ROOT/run/worker.sock        control socket of the running worker
//! ```
//!
//! The lock is held on the directory itself, so renaming files inside cannot
//! release it. The identity file records which directory it belongs to. A
//! copied directory is therefore not mistaken for the original; use `clone`
//! to make a second instance and `adopt` after moving one.

use crate::activity::{self, Formats};
use crate::{HostError, Result, fail, new_id};
use dolly_config::deploy::{Bindings, Grants};
use dolly_config::manifest::Metric;
use dolly_config::{Deployment, Library, Plan, ResolvedModule, Template, check_label};
use dolly_graph::{Difference, Graph, Hub};
use dolly_store::{Change, Limits, Operation, Store};
use dolly_wire::start::Connected;
use rustix::fs::{FlockOperation, Mode, OFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

const IDENTITY_FILE: &str = "instance.json";

/// File system identifier and inode number, as text because both may exceed
/// the integers that JSON represents exactly.
type Place = String;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub format: u64,
    /// This instance.
    pub iid: String,
    /// Its data. Differs from `iid` so that data can be told from its owner.
    pub volume: String,
    root: Place,
    state: Place,
}

/// What is stored as the configuration of an instance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Configuration {
    pub template: Template,
    pub modules: BTreeMap<String, ResolvedModule>,
    pub members: BTreeMap<String, Member>,
}

/// The installed copy of a module: its identity and its data directory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Member {
    pub mid: String,
    directory: Place,
}

/// An instance directory that this process has locked.
#[derive(Debug)]
pub struct Instance {
    pub root: PathBuf,
    pub identity: Identity,
    _lock: DirectoryLock,
}

/// Which installed files were used to prepare a plan, by module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageVersion {
    pub package: String,
    pub release: String,
    pub digest: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Comparison<T> {
    pub before: T,
    pub after: T,
}

impl<T: PartialEq> Comparison<T> {
    fn changed(before: T, after: T) -> Option<Self> {
        (before != after).then_some(Self { before, after })
    }
}

/// The difference between the current and a proposed configuration.
#[derive(Debug, Clone, Serialize)]
pub struct Proposal {
    /// Configuration version the comparison is based on.
    pub base: u64,
    pub packages: BTreeMap<String, PackageVersion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<Comparison<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limits: Option<Comparison<Limits>>,
    /// Modules whose parameters, release or label change.
    pub modules: Vec<String>,
    /// Those of them that change to another package release.
    pub releases: Vec<String>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    /// Existing modules that need a new process if the instance is running.
    pub replaced: Vec<String>,
    /// Changed connections, if any.
    pub connections: Option<Difference>,
    /// Outputs that accept nothing for a moment while the connections change.
    pub closed: Vec<String>,
    /// Waiting messages that have to be consumed before the connections change.
    pub obstacles: Vec<String>,
    /// Modules that may use something else outside their own directories.
    pub grants: BTreeMap<String, GrantChange>,
    #[serde(skip)]
    pub(crate) plan: Plan,
    #[serde(skip)]
    template: Template,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GrantChange {
    /// Absent for a new module.
    pub before: Option<Grants>,
    pub after: Grants,
}

/// Compares what modules were given with what they will be given.
pub fn changed_grants(before: &Bindings, after: &Bindings) -> BTreeMap<String, GrantChange> {
    let mut changed = BTreeMap::new();
    for (name, after) in after {
        let before = before.get(name).cloned();
        if before.clone().unwrap_or_default() != *after {
            changed.insert(name.clone(), GrantChange { before, after: after.clone() });
        }
    }
    changed
}

impl Proposal {
    pub fn is_empty(&self) -> bool {
        self.label.is_none()
            && self.limits.is_none()
            && self.modules.is_empty()
            && self.added.is_empty()
            && self.removed.is_empty()
            && self.connections.is_none()
            && self.grants.is_empty()
    }

    /// Compares what the modules may use, for an instance that is not running.
    pub fn compare_grants(
        &mut self,
        store: &Store,
        library: &Library,
        before: &Deployment,
        after: &Deployment,
    ) -> Result<()> {
        let current = Configuration::read(store)?;
        let old = current.template.compile(library, store.graph().rev, &current.modules);
        // The old deployment may never have fitted. Then nothing was given.
        let before = old.and_then(|plan| before.bind(&plan, library)).unwrap_or_default();
        self.grants = changed_grants(&before, &after.bind(&self.plan, library)?);
        Ok(())
    }
}

fn io<T>(path: &Path, result: std::io::Result<T>) -> Result<T> {
    result.map_err(|e| HostError(format!("{}: {e}", path.display())))
}

fn sync(path: &Path) -> Result<()> {
    io(path, fs::File::open(path).and_then(|f| f.sync_all()))
}

fn make_directory(path: &Path) -> Result<()> {
    io(path, fs::DirBuilder::new().mode(0o700).create(path))
}

/// Checks that `path` is a directory only its owner can use, and identifies it.
/// The file system identifier is used instead of the device number, because
/// device numbers may change when the machine restarts.
fn place(path: &Path) -> Result<Place> {
    let meta = io(path, fs::symlink_metadata(path))?;
    let private = meta.is_dir()
        && meta.uid() == rustix::process::geteuid().as_raw()
        && meta.mode() & 0o077 == 0;
    if !private {
        return fail(format!("{}: must be a directory accessible only to you", path.display()));
    }
    let system = io(path, rustix::fs::statvfs(path).map_err(Into::into))?;
    Ok(format!("{:016x}-{}", system.f_fsid, meta.ino()))
}

/// Replaces a file so that readers see the old or the new content.
fn replace(path: &Path, content: &[u8]) -> Result<()> {
    let temporary = path.with_extension("new");
    let write = || -> std::io::Result<()> {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(content)?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    };
    io(path, write())?;
    sync(path.parent().expect("a file has a directory"))
}

impl Configuration {
    pub fn read(store: &Store) -> Result<Configuration> {
        serde_json::from_value(store.configuration().clone())
            .map_err(|e| HostError(format!("the stored configuration is not readable: {e}")))
    }

    fn write(&self) -> Value {
        serde_json::to_value(self).expect("a configuration serializes")
    }

    /// The actions that the packages of the modules declare.
    pub fn actions(&self, library: &Library) -> Value {
        let mut offered = serde_json::Map::new();
        for (name, module) in &self.modules {
            let package = library.find(&module.package, Some(&module.release));
            let actions = package.map(|p| json!(p.manifest.actions)).unwrap_or_default();
            offered.insert(name.clone(), actions);
        }
        Value::Object(offered)
    }

    /// The metrics that the package of a module declares.
    pub fn metrics(&self, library: &Library, name: &str) -> BTreeMap<String, Metric> {
        let module = self.modules.get(name);
        let package = module.and_then(|m| library.find(&m.package, Some(&m.release)).ok());
        package.map(|p| p.manifest.metrics.clone()).unwrap_or_default()
    }

    pub fn identities(&self) -> BTreeMap<String, String> {
        self.members.iter().map(|(name, m)| (name.clone(), m.mid.clone())).collect()
    }
}

pub fn data_directory(root: &Path, mid: &str) -> PathBuf {
    root.join("state/modules").join(mid).join("data")
}

pub(crate) fn prepare_cache(root: &Path, mid: &str) -> Result<()> {
    let path = root.join("state/cache").join(mid);
    io(&path, fs::DirBuilder::new().recursive(true).mode(0o700).create(&path))
}

fn add_member(root: &Path) -> Result<Member> {
    let mid = new_id("m");
    let directory = data_directory(root, &mid);
    prepare_cache(root, &mid)?;
    let parent = directory.parent().expect("has a parent").to_path_buf();
    make_directory(&parent)?;
    make_directory(&directory)?;
    sync(&parent)?;
    sync(parent.parent().expect("has a parent"))?;
    Ok(Member { mid, directory: place(&directory)? })
}

/// Creates a new instance in a directory that must not exist yet.
pub fn init(root: &Path, template: &Template, library: &Library) -> Result<Value> {
    let plan = template.compile(library, 1, &BTreeMap::new())?;
    make_directory(root)?;
    let built = build(root, template, &plan);
    if built.is_err() {
        // Nothing has used the directory yet, and this call created it.
        let _ = fs::remove_dir_all(root);
    }
    built
}

fn build(root: &Path, template: &Template, plan: &Plan) -> Result<Value> {
    for directory in ["state", "state/modules", "state/cache", "state/logs", "run"] {
        make_directory(&root.join(directory))?;
    }
    let mut members = BTreeMap::new();
    for name in plan.modules.keys() {
        members.insert(name.clone(), add_member(root)?);
    }
    let configuration =
        Configuration { template: template.clone(), modules: plan.modules.clone(), members };
    let store = Store::create(
        &root.join("state/local.db"),
        &plan.graph,
        &plan.limits,
        &configuration.identities(),
        &configuration.write(),
    )?;
    drop(store);
    sync(&root.join("state"))?;
    let identity = Identity {
        format: 1,
        iid: new_id("i"),
        volume: new_id("d"),
        root: place(root)?,
        state: place(&root.join("state"))?,
    };
    // Written last: a directory without it is not an instance.
    replace(&root.join(IDENTITY_FILE), &serde_json::to_vec_pretty(&identity).expect("serializes"))?;
    if let Some(parent) = root.canonicalize().ok().as_deref().and_then(Path::parent) {
        sync(parent)?;
    }
    Ok(json!({
        "iid": identity.iid, "cfg": 1, "label": template.label,
        "modules": configuration.members.iter().map(|(n, m)| (n.clone(), json!(m.mid)))
            .collect::<serde_json::Map<_, _>>(),
    }))
}

/// Creates a new instance with the same template. Identities, data, waiting
/// messages and service bindings are not copied.
pub fn clone(source: &Path, target: &Path, label: &str, library: &Library) -> Result<Value> {
    check_label(label)?;
    let template = {
        let source = Instance::open(source)?;
        let configuration = Configuration::read(&source.store()?)?;
        // Keep the exact releases, or a copy could behave differently.
        configuration.template.pinned(&configuration.modules)
    };
    init(target, &Template { label: label.to_string(), ..template }, library)
}

/// Accepts a directory that was moved to a new place. The caller confirms
/// that the original no longer exists; otherwise two instances would claim the
/// same identity.
pub fn adopt(root: &Path) -> Result<Identity> {
    let (mut identity, lock) = lock(root)?;
    let instance = Instance { root: root.to_path_buf(), identity: identity.clone(), _lock: lock };
    let mut store = Store::open_offline(&root.join("state/local.db"))?;
    let mut configuration = Configuration::read(&store)?;
    for member in configuration.members.values_mut() {
        member.directory = place(&data_directory(root, &member.mid))?;
    }
    let change = Change::Configure {
        base: store.cfg(),
        configuration: configuration.write(),
        limits: store.limits().clone(),
    };
    store.control(None, &change, Value::Null)?;
    drop(store);
    identity.root = place(root)?;
    identity.state = place(&root.join("state"))?;
    replace(&root.join(IDENTITY_FILE), &serde_json::to_vec_pretty(&identity).expect("serializes"))?;
    drop(instance);
    Ok(identity)
}

/// Error text for a directory that another process has locked.
pub const IN_USE: &str = "the instance is in use by another process";

/// A lock on a directory that the kernel releases when this process ends.
///
/// Closing the descriptor is not enough to release it early: a child process
/// that another thread is just creating has a copy of the descriptor for a
/// moment. Unlocking applies to all copies.
#[derive(Debug)]
struct DirectoryLock(OwnedFd);

impl DirectoryLock {
    /// `None` if another process holds a lock that excludes this one.
    fn take(root: &Path, operation: FlockOperation) -> Result<Option<DirectoryLock>> {
        let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::RDONLY | OFlags::CLOEXEC;
        let directory = rustix::fs::open(root, flags, Mode::empty());
        let directory = io(root, directory.map_err(Into::into))?;
        match rustix::fs::flock(&directory, operation) {
            Ok(()) => Ok(Some(DirectoryLock(directory))),
            Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
            Err(e) => io(root, Err(e.into())),
        }
    }
}

impl Drop for DirectoryLock {
    fn drop(&mut self) {
        let _ = rustix::fs::flock(&self.0, FlockOperation::Unlock);
    }
}

fn lock(root: &Path) -> Result<(Identity, DirectoryLock)> {
    place(root)?;
    match DirectoryLock::take(root, FlockOperation::NonBlockingLockExclusive)? {
        Some(lock) => Ok((read_identity(root)?, lock)),
        None => fail(format!("{}: {IN_USE}", root.display())),
    }
}

/// Whether no process has locked the directory at this moment.
pub fn is_free(root: &Path) -> Result<bool> {
    Ok(DirectoryLock::take(root, FlockOperation::NonBlockingLockShared)?.is_some())
}

/// Reads the identity without locking, for looking up a registered instance.
pub fn read_identity(root: &Path) -> Result<Identity> {
    let file = root.join(IDENTITY_FILE);
    if !file.exists() {
        return fail(format!("{} is not a Dolly instance", root.display()));
    }
    let identity: Identity = dolly_config::read(&file)?;
    if identity.format != 1 {
        return fail(format!("{}: unsupported format {}", file.display(), identity.format));
    }
    Ok(identity)
}

impl Instance {
    /// Locks an instance and checks that the directory is the registered one.
    pub fn open(root: &Path) -> Result<Instance> {
        let (identity, lock) = lock(root)?;
        if identity.root != place(root)? || identity.state != place(&root.join("state"))? {
            return fail(format!(
                "{}: this is a copy, or it was moved. Use `dolly clone` for a second instance, \
                 or `dolly adopt` if the original is gone",
                root.display()
            ));
        }
        Ok(Instance { root: root.to_path_buf(), identity, _lock: lock })
    }

    /// Like [`open`](Self::open), but waits a moment if the directory is in
    /// use: the previous run may be about to end, or a manager may be looking.
    pub fn open_soon(root: &Path) -> Result<Instance> {
        for _ in 0..50 {
            match Instance::open(root) {
                Err(e) if e.0.ends_with(IN_USE) => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                other => return other,
            }
        }
        Instance::open(root)
    }

    /// Opens the database and checks that every module directory is in place.
    pub fn store(&self) -> Result<Store> {
        let store = Store::open_offline(&self.root.join("state/local.db"))?;
        let configuration = Configuration::read(&store)?;
        for (name, member) in &configuration.members {
            let directory = data_directory(&self.root, &member.mid);
            if place(&directory)? != member.directory {
                return fail(format!("module {name}: {} was replaced", directory.display()));
            }
        }
        Ok(store)
    }

    pub fn summary(&self) -> Result<Value> {
        let store = self.store()?;
        let configuration = Configuration::read(&store)?;
        let labels = configuration.template.labels();
        let mut modules = serde_json::Map::new();
        for (name, resolved) in &configuration.modules {
            let s = store.snapshot(name)?;
            let state: Value = serde_json::from_str(&s.state)
                .map_err(|e| HostError(format!("the state of {name} is damaged: {e}")))?;
            let entry = json!({
                "mid": configuration.members[name].mid,
                "label": labels.get(name),
                "package": resolved.package, "release": resolved.release, "values": resolved.values,
                "gen": s.generation, "v": s.version, "paused": s.paused, "state": state,
            });
            modules.insert(name.clone(), entry);
        }
        Ok(json!({
            "iid": self.identity.iid, "label": configuration.template.label, "cfg": store.cfg(),
            "rev": store.graph().rev, "modules": modules, "levels": store.levels()?,
        }))
    }
}

/// Compares a template with the current configuration without changing anything.
pub fn propose(store: &Store, template: &Template, library: &Library) -> Result<Proposal> {
    let current = Configuration::read(store)?;
    let old = store.graph();
    // Compiled as the next version of the connections, and only used as such
    // if the connections really differ.
    let mut plan = template.compile(library, old.rev + 1, &current.modules)?;
    plan.check_continuity(&current.modules)?;
    // Actions are saved with their completed arguments. An upgrade must
    // neither strand the first request nor reinterpret its saved values.
    for (name, action, values) in store.waiting_actions() {
        let Some(module) = plan.modules.get(name) else { continue };
        let package = library.find(&module.package, Some(&module.release))?;
        let compatible = package.manifest.actions.get(action).is_some_and(|declared| {
            let Some(fields) = values.as_object() else { return false };
            declared.fields.len() == fields.len()
                && declared
                    .fields
                    .iter()
                    .all(|(k, field)| fields.get(k).is_some_and(|v| field.check(v).is_ok()))
        });
        if !compatible {
            return fail(format!(
                "module {name} still has a waiting action {action} incompatible with the selected release"
            ));
        }
    }
    let difference =
        dolly_graph::compare(old, &plan.graph).map_err(|e| HostError(e.to_string()))?;
    let connections = (!difference.is_empty()).then_some(difference);
    let mut closed = Vec::new();
    if connections.is_none() {
        plan.graph = old.clone();
    } else {
        closed.extend(store.changed_outputs(&plan.graph)?);
    }
    let obstacles = store.obstacles_with_limits(&plan.graph, &plan.limits)?;
    let replaced = |name: &&String| {
        current.modules.get(*name).is_some_and(|module| {
            *module != plan.modules[*name] || connected(old, name) != connected(&plan.graph, name)
        })
    };
    let names = |a: &BTreeMap<String, ResolvedModule>, b: &BTreeMap<String, ResolvedModule>| {
        a.keys().filter(|n| !b.contains_key(*n)).cloned().collect::<Vec<_>>()
    };
    let (old_labels, new_labels) = (current.template.labels(), template.labels());
    let changed = |name: &&String| {
        current.modules.get(*name).is_some_and(|old| {
            *old != plan.modules[*name] || old_labels.get(*name) != new_labels.get(*name)
        })
    };
    let released = |name: &&String| {
        current.modules.get(*name).is_some_and(|old| old.digest != plan.modules[*name].digest)
    };
    Ok(Proposal {
        base: store.cfg(),
        label: Comparison::changed(current.template.label, template.label.clone()),
        limits: Comparison::changed(current.template.limits, plan.limits.clone()),
        packages: plan
            .modules
            .iter()
            .map(|(name, m)| {
                (
                    name.clone(),
                    PackageVersion {
                        package: m.package.clone(),
                        release: m.release.clone(),
                        digest: m.digest.clone(),
                    },
                )
            })
            .collect(),
        releases: plan.modules.keys().filter(released).cloned().collect(),
        modules: plan.modules.keys().filter(changed).cloned().collect(),
        added: names(&plan.modules, &current.modules),
        removed: names(&current.modules, &plan.modules),
        replaced: plan.modules.keys().filter(replaced).cloned().collect(),
        connections,
        closed,
        obstacles,
        grants: BTreeMap::new(),
        template: template.clone(),
        plan,
    })
}

/// Builds the store change that makes a proposal effective. Creates data
/// directories for added modules; until the change commits nothing refers to
/// them, so a failure in between leaves only empty directories behind.
pub fn change_for(
    root: &Path,
    store: &Store,
    proposal: &Proposal,
    discard: bool,
) -> Result<Change> {
    let current = Configuration::read(store)?;
    let mut members = BTreeMap::new();
    for name in proposal.plan.modules.keys() {
        let member = match current.members.get(name) {
            Some(member) => member.clone(),
            None => add_member(root)?,
        };
        members.insert(name.clone(), member);
    }
    let configuration = Configuration {
        template: proposal.template.clone(),
        modules: proposal.plan.modules.clone(),
        members,
    };
    let limits = proposal.plan.limits.clone();
    Ok(match &proposal.connections {
        None => {
            Change::Configure { base: proposal.base, configuration: configuration.write(), limits }
        }
        Some(_) => Change::Reconnect {
            base: proposal.base,
            limits,
            identities: configuration.identities(),
            configuration: configuration.write(),
            graph: Box::new(proposal.plan.graph.clone()),
            discard,
        },
    })
}

/// What the caller of [`apply`] has looked at and agrees to.
#[derive(Debug, Clone, Copy)]
pub struct Consent {
    /// Version of the configuration.
    pub base: u64,
    /// Connections change.
    pub connections: bool,
    /// Messages that have no place in the new connections are lost.
    pub discard: bool,
}

/// Changes a stopped instance.
pub fn apply(
    instance: &Instance,
    template: &Template,
    library: &Library,
    consent: Consent,
    operation: Option<&Operation>,
) -> Result<Value> {
    let Consent { base, connections, discard } = consent;
    let mut store = instance.store()?;
    if base != store.cfg() {
        return fail(format!("the configuration is at version {}, not {base}", store.cfg()));
    }
    let proposal = propose(&store, template, library)?;
    if let Some(difference) = &proposal.connections
        && !connections
    {
        return fail(format!(
            "this changes the connections (added {}, removed {}); review them and confirm with --connections",
            difference.added.len(),
            difference.removed.len()
        ));
    }
    let change = change_for(&instance.root, &store, &proposal, discard)?;
    let result = json!({
        "cfg": base + 1, "rev": proposal.plan.graph.rev, "added": proposal.added,
        "removed": proposal.removed, "replaced": proposal.replaced,
    });
    Ok(store.control(operation, &change, result)?.result)
}

/// The connections of an instance, with all components expanded. `formats`
/// contains the modules that have introduced themselves.
pub fn graph(
    cfg: u64,
    configuration: &Configuration,
    graph: &Graph,
    limits: &Limits,
    formats: &BTreeMap<String, Formats>,
) -> Value {
    let labels = configuration.template.labels();
    let modules = configuration.modules.iter().map(|(name, module)| {
        let ports = &graph.ports[name];
        let entry = json!({
            "label": labels.get(name), "package": module.package, "release": module.release,
            "in": ports.inputs, "out": ports.outputs, "values": module.values,
        });
        (name.clone(), entry)
    });
    let readable = activity::readable(graph, formats)
        .into_iter()
        .map(|(from, hub, to, how)| json!({"from": from, "hub": hub, "to": to, "formats": how}));
    json!({
        "cfg": cfg, "rev": graph.rev, "modules": modules.collect::<serde_json::Map<_, _>>(),
        "hubs": graph.hubs, "feedback": graph.feedback, "limits": limits, "formats": formats,
        "readable": readable.collect::<Vec<_>>(),
    })
}

/// The latest configurations of an instance, newest first.
pub fn history(store: &Store) -> Result<Value> {
    let one = |past: dolly_store::Past| json!({"cfg": past.cfg, "at": past.at, "label": past.configuration["template"]["label"]});
    Ok(store.history(None)?.into_iter().map(one).collect())
}

/// The template of an earlier configuration, with the package releases that
/// were used then. Applying it makes a new version that is equal to the old one.
pub fn past_template(store: &Store, cfg: u64) -> Result<Template> {
    let Some(past) = store.history(Some(cfg))?.pop() else {
        return fail(format!("configuration {cfg} is not kept any more, or never existed"));
    };
    let past: Configuration = serde_json::from_value(past.configuration)
        .map_err(|e| HostError(format!("configuration {cfg} is not readable: {e}")))?;
    Ok(past.template.pinned(&past.modules))
}

/// The ports of a module that appear in at least one hub.
pub(crate) fn connected(graph: &Graph, module: &str) -> Connected {
    let ports = &graph.ports[module];
    let used = |port: &&String, side: fn(&Hub) -> &Vec<String>| {
        let address = format!("{module}.{port}");
        graph.hubs.values().any(|h| side(h).contains(&address))
    };
    Connected {
        inputs: ports.inputs.iter().filter(|p| used(p, |h| &h.to)).cloned().collect(),
        outputs: ports.outputs.iter().filter(|p| used(p, |h| &h.from)).cloned().collect(),
    }
}
