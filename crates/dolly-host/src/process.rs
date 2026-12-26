//! Starting and ending module processes.
//!
//! Each module gets its own session and process group, no terminal, a small
//! environment, its data directory as working directory, and pipes for the
//! protocol. It is killed when the worker dies. Unless the operator decided
//! otherwise it is also confined, see [`crate::confine`].

use crate::confine::{self, View};
use crate::forward::{self, Forward, Inside, Reach};
use crate::resources::{Group, Groups, Watch};
use crate::{HostError, Result, fail};
use dolly_config::Installed;
use dolly_config::deploy::Grants;
use dolly_config::manifest::Runtime;
use dolly_wire::start::{CONFIG_FD, Listening, MAX_CONFIG, ServiceAddress, StartConfig};
use rustix::fs::{MemfdFlags, Mode, OFlags, SealFlags};
use rustix::process::{Pid, Resource, Rlimit, Signal};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe;
use tokio::process::{Child, Command};

/// Set for every module process, to find ones that outlived their host.
pub const MODULE_ID: &str = "DOLLY_MODULE_ID";

/// Main processes of running modules. Everything else that is a child of this
/// process was left behind by a module.
static MAIN_PROCESSES: Mutex<BTreeSet<i32>> = Mutex::new(BTreeSet::new());
static ADOPTS_ORPHANS: AtomicBool = AtomicBool::new(false);

/// Makes the kernel hand processes whose parent died to this process, so that
/// [`end_orphans`] can find and end them. For a process that does nothing but
/// run one instance: it will kill every child it did not start itself.
pub fn adopt_orphans() {
    let this = rustix::process::getpid();
    if rustix::process::set_child_subreaper(Some(this)).is_ok() {
        ADOPTS_ORPHANS.store(true, Ordering::Relaxed);
    }
}

pub fn find_program(name: &str) -> Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let candidates = std::env::split_paths(&path).filter(|d| d.is_absolute()).map(|d| d.join(name));
    let runnable = |p: &PathBuf| {
        p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    match candidates.into_iter().find(runnable) {
        Some(program) => Ok(program),
        None => fail(format!("{name} is not installed or not in PATH")),
    }
}

/// A read-only descriptor for data that exists only in memory and cannot be
/// changed by anyone, including this process.
fn sealed(data: &[u8]) -> Result<OwnedFd> {
    let build = || -> std::io::Result<OwnedFd> {
        let flags = MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING;
        let mut file = std::fs::File::from(rustix::fs::memfd_create("dolly", flags)?);
        file.write_all(data)?;
        let seals = SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL;
        rustix::fs::fcntl_add_seals(&file, seals)?;
        let again = format!("/proc/self/fd/{}", file.as_raw_fd());
        Ok(rustix::fs::open(again, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())?)
    };
    build().map_err(|e| HostError(format!("cannot pass data to the module: {e}")))
}

/// Largest file with a secret.
const MAX_SECRET: u64 = 65_536;

/// Reads a secret from a file that only its owner can read.
fn secret(path: &Path) -> Result<Vec<u8>> {
    let read = || -> std::io::Result<Option<Vec<u8>>> {
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let file = std::fs::File::from(rustix::fs::open(path, flags, Mode::empty())?);
        let meta = file.metadata()?;
        if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 || meta.len() > MAX_SECRET {
            return Ok(None);
        }
        let mut data = Vec::new();
        file.take(MAX_SECRET).read_to_end(&mut data)?;
        Ok(Some(data))
    };
    match read() {
        Ok(Some(data)) => Ok(data),
        Ok(None) => fail(format!(
            "{} must be a file of at most {MAX_SECRET} bytes that only you can read: \
             chmod 600",
            path.display()
        )),
        Err(e) => fail(format!("secret {}: {e}", path.display())),
    }
}

/// How modules are started, decided once per worker.
#[derive(Debug, Clone, Default)]
pub struct Method {
    /// Path of bubblewrap, or `None` to run modules with all rights of the user.
    pub confine: Option<PathBuf>,
    pub groups: Option<Groups>,
}

pub struct Launch<'a> {
    pub method: &'a Method,
    pub package: &'a Installed,
    /// Without the parts that depend on what the module was given.
    pub config: StartConfig,
    pub grants: &'a Grants,
    /// Sockets for connections from outside. They outlive a single process, so
    /// that connections wait while the module restarts.
    pub listeners: &'a BTreeMap<String, Arc<TcpListener>>,
    pub reach: &'a BTreeMap<String, Arc<Mutex<Reach>>>,
    pub data: &'a Path,
    pub cache: &'a Path,
}

/// A module process with everything that belongs to it.
pub struct Running {
    pub child: Child,
    pub watch: Watch,
    /// What was given to it, by role. For the log, which must not show them.
    pub secrets: BTreeMap<String, Vec<u8>>,
    /// The first process inside the confinement. When it has ended, the kernel
    /// has ended all others that were inside.
    inside: Option<(i32, OwnedFd)>,
    _forwards: Vec<Forward>,
    _sockets: Option<tempfile::TempDir>,
}

/// Something that may still be running although it was killed.
pub enum Remains {
    Process(OwnedFd),
    Group(Group),
}

impl Remains {
    pub fn is_gone(&self) -> bool {
        match self {
            // The descriptor becomes readable when the process has ended.
            Remains::Process(descriptor) => {
                let mut wanted =
                    [rustix::event::PollFd::new(descriptor, rustix::event::PollFlags::IN)];
                rustix::event::poll(&mut wanted, Some(&Default::default())).is_ok_and(|n| n > 0)
            }
            Remains::Group(group) => group.is_empty(),
        }
    }
}

impl Running {
    /// Asks the module's main process to end. The child must not have been
    /// waited for.
    pub fn terminate(&self) {
        let main = match &self.inside {
            // The first process inside belongs to bubblewrap.
            Some((first, _)) => crate::resources::family(*first).get(1).copied(),
            None => self.child.id().map(|p| p as i32),
        };
        if let Some(pid) = main.and_then(Pid::from_raw) {
            let _ = rustix::process::kill_process(pid, Signal::TERM);
        }
    }

    /// Kills everything and returns what had not ended after ten seconds.
    pub async fn end(mut self) -> Vec<Remains> {
        let pid = self.child.id();
        let _ = self.child.start_kill();
        if let Some((_, descriptor)) = &self.inside {
            let _ = rustix::process::pidfd_send_signal(descriptor, Signal::KILL);
        }
        if let Some(group) = &self.watch.group {
            group.kill();
        }
        let _ = tokio::time::timeout(Duration::from_secs(10), self.child.wait()).await;
        if let Some(pid) = pid {
            forget(pid);
        }
        let mut remains: Vec<Remains> =
            self.inside.take().map(|(_, d)| Remains::Process(d)).into_iter().collect();
        remains.extend(self.watch.group.take().map(Remains::Group));
        for round in 0..1000 {
            remains.retain(|r| !r.is_gone());
            if remains.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(if round < 20 { 1 } else { 10 })).await;
        }
        remains
    }
}

/// Addresses inside the confinement for the services of a module: the same as
/// outside where possible, and a loopback address of its own for each host.
fn inside_addresses(
    services: &BTreeMap<String, ServiceAddress>,
) -> (BTreeMap<String, ServiceAddress>, BTreeMap<String, IpAddr>, Vec<(String, SocketAddr)>) {
    let mut hosts: BTreeMap<String, IpAddr> = BTreeMap::new();
    let mut listening: Vec<(String, SocketAddr)> = Vec::new();
    let mut seen = BTreeMap::new();
    for (role, address) in services {
        let mut address = address.clone();
        if let (Some(host), Some(port)) = (&address.host, address.port) {
            let literal = host.parse::<IpAddr>().ok();
            let next = hosts.len() as u8 + 1;
            let ip = match literal {
                Some(ip) if ip.is_loopback() => ip,
                _ => *hosts.entry(host.clone()).or_insert(Ipv4Addr::new(127, 0, 1, next).into()),
            };
            if literal.is_some() {
                address.host = Some(ip.to_string());
            }
            let place = SocketAddr::new(ip, port);
            // Two roles may be bound to the same service.
            if !listening.iter().any(|(_, p)| *p == place) {
                listening.push((role.clone(), place));
            }
        } else {
            address.path = Some(format!("{}/{role}", confine::SERVICES));
        }
        seen.insert(role.clone(), address);
    }
    hosts.retain(|name, _| name.parse::<IpAddr>().is_err());
    (seen, hosts, listening)
}

/// Starts a module. Must be called on a thread that lives as long as the
/// module should: the parent-death signal refers to the starting thread.
pub async fn spawn(launch: Launch<'_>) -> Result<Running> {
    let Launch { method, package, mut config, grants, listeners, reach, data, cache } = launch;
    let run = &package.manifest.run;
    let files = package
        .directory
        .canonicalize()
        .map_err(|e| HostError(format!("{}: {e}", package.directory.display())))?;
    let interpreter = match run.runtime {
        Runtime::Python => Some(find_program("python3")?),
        Runtime::Node => Some(find_program("node")?),
        Runtime::Native => None,
    };
    let real = |p: &PathBuf| p.canonicalize().unwrap_or_else(|_| p.clone());
    let interpreter =
        if method.confine.is_some() { interpreter.as_ref().map(real) } else { interpreter };
    let confined = method.confine.is_some();
    let entry = if confined { PathBuf::from(confine::PACKAGE) } else { files.clone() };
    let entry = entry.join(&run.entry);
    let mut program: Vec<OsString> = Vec::new();
    if let Some(interpreter) = &interpreter {
        program.push(interpreter.into());
        if run.runtime == Runtime::Python {
            // No bytecode files in the package, no packages from the home directory.
            program.extend(["-B".into(), "-s".into()]);
        }
    }
    program.push(entry.into());

    // Descriptors that the module keeps, or that bubblewrap reads and closes.
    let mut passed: Vec<RawFd> = Vec::new();
    let mut owned: Vec<OwnedFd> = Vec::new();
    let mut pass = |descriptor: OwnedFd| -> RawFd {
        let number = descriptor.as_raw_fd();
        passed.push(number);
        owned.push(descriptor);
        number
    };
    let mut secrets = BTreeMap::new();
    for (role, path) in &grants.secrets {
        let contents = secret(path)?;
        config.secrets.insert(role.clone(), pass(sealed(&contents)?));
        secrets.insert(role.clone(), contents);
    }
    for (role, listener) in listeners {
        let copy = listener.try_clone().map_err(|e| HostError(format!("listener {role}: {e}")))?;
        let address = copy.local_addr().map_err(|e| HostError(format!("listener {role}: {e}")))?;
        let listening = Listening {
            fd: pass(copy.into()),
            protocol: package.manifest.listeners[role].protocol.clone(),
            host: address.ip().to_string(),
            port: address.port(),
        };
        config.listeners.insert(role.clone(), listening);
    }
    let mut hosts = BTreeMap::new();
    let mut inside = Vec::new();
    config.services = grants.services.clone();
    if confined && !grants.network {
        (config.services, hosts, inside) = inside_addresses(&grants.services);
    }
    for (role, folder) in &grants.folders {
        let path =
            if confined { Path::new(confine::FOLDERS).join(role) } else { folder.path.clone() };
        config.folders.insert(role.clone(), path.to_string_lossy().into_owned());
    }
    let text = serde_json::to_vec(&config).expect("a configuration serializes");
    if text.len() > MAX_CONFIG {
        return fail(format!("the startup configuration exceeds {MAX_CONFIG} bytes"));
    }
    let number = pass(sealed(&text)?);

    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut environment: Vec<(&str, OsString)> = vec![
        ("LANG", "C.UTF-8".into()),
        (CONFIG_FD, number.to_string().into()),
        (MODULE_ID, config.mid.clone().into()),
    ];
    let mut sockets = None;
    let mut forwards = Vec::new();
    let mut waiting = None;
    let mut command = match &method.confine {
        None => {
            let mut command = Command::new(&program[0]);
            command.args(&program[1..]).current_dir(data);
            environment.push(("PATH", path));
            environment.push(("HOME", data.into()));
            environment.push(("TMPDIR", cache.into()));
            command
        }
        Some(bubblewrap) => {
            let mut inner =
                std::env::split_paths("/usr/local/bin:/usr/bin:/bin").collect::<Vec<_>>();
            inner.extend(interpreter.as_ref().and_then(|p| p.parent()).map(PathBuf::from));
            let inner = std::env::join_paths(inner);
            let inner = inner.map_err(|e| HostError(format!("the interpreter's path: {e}")))?;
            environment.push(("PATH", inner));
            environment.push(("HOME", confine::DATA.into()));
            environment.push(("TMPDIR", "/tmp".into()));
            if config.services.values().any(|s| s.path.is_some()) && !grants.network {
                sockets = Some(unix_services(grants, reach, &mut forwards)?);
            }
            let view = View {
                interpreter: interpreter.as_deref(),
                package: &files,
                data,
                cache,
                services: sockets.as_ref().map(|d| d.path()),
                grants,
                hosts: &hosts,
                environment: &environment,
            };
            let mut arguments = confine::arguments(&view)?;
            for (place, content) in confine::replaced_settings(&view) {
                let number = pass(sealed(content.as_bytes())?).to_string();
                arguments.extend(["--ro-bind-data".into(), number.into(), place.into()]);
            }
            // Bubblewrap says which process is the first inside, and lets the
            // module start only when it is told to.
            let flags = rustix::pipe::PipeFlags::CLOEXEC;
            let pipe = || {
                rustix::pipe::pipe_with(flags)
                    .map_err(|e| HostError(format!("cannot create a pipe: {e}")))
            };
            let (report, reporting) = pipe()?;
            let (hold, release) = pipe()?;
            let filter = sealed(&confine::system_call_filter(grants.network))?;
            for (option, descriptor) in
                [("--info-fd", reporting), ("--block-fd", hold), ("--seccomp", filter)]
            {
                arguments.extend([option.into(), pass(descriptor).to_string().into()]);
            }
            arguments.extend(["--remount-ro".into(), "/".into()]);
            waiting = Some((report, release));
            let mut command = Command::new(bubblewrap);
            command.arg("--args").arg(pass(sealed(&confine::joined(&arguments))?).to_string());
            command.arg("--").args(&program);
            command
        }
    };
    command
        .env_clear()
        .envs(environment)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let group = method.groups.as_ref().map(|g| g.module(&config.module, &grants.limits, confined));
    let group = group.transpose()?;
    let entrance = group.as_ref().map(Group::entrance).transpose()?;
    let entrance_number = entrance.as_ref().map(|d| d.as_raw_fd());
    let host = rustix::process::getpid();
    // SAFETY: the closure runs between fork and exec and only makes system
    // calls; it does not allocate or take locks.
    unsafe {
        command.pre_exec(move || {
            if let Some(entrance) = entrance_number {
                rustix::io::write(rustix::fd::BorrowedFd::borrow_raw(entrance), b"0")?;
            }
            rustix::process::setsid()?;
            rustix::process::set_parent_process_death_signal(Some(Signal::KILL))?;
            if rustix::process::getppid() != Some(host) {
                return Err(std::io::Error::from_raw_os_error(3)); // the host is already gone
            }
            rustix::thread::set_no_new_privs(true)?;
            let none = Rlimit { current: Some(0), maximum: Some(0) };
            rustix::process::setrlimit(Resource::Core, none)?;
            passed.iter().try_for_each(|d| confine::keep_open(*d))
        });
    }
    let shown = files.join(&run.entry);
    let mut child =
        command.spawn().map_err(|e| HostError(format!("cannot start {}: {e}", shown.display())))?;
    drop((command, owned, entrance));
    let main = child.id().unwrap_or_default() as i32;
    MAIN_PROCESSES.lock().expect("no panic while held").insert(main);
    let directories = vec![data.to_path_buf(), cache.to_path_buf()];
    let watch = Watch::new(main, grants.limits.clone(), group, directories, confined);
    let mut first = None;
    if let Some((report, release)) = waiting {
        match first_inside(report, &mut child).await {
            Ok(found) => first = Some(found),
            Err(e) => {
                forget(main as u32);
                return Err(e);
            }
        }
        let addresses: Vec<SocketAddr> = inside.iter().map(|(_, a)| *a).collect();
        let opened = confine::listen_inside(first.as_ref().expect("set above").0, &addresses)
            .map_err(|e| HostError(format!("cannot prepare the services: {e}")));
        let start = || -> Result<()> {
            for ((role, _), socket) in inside.iter().zip(opened?) {
                let target = grants.services[role].clone();
                let forward = forward::start(Inside::Tcp(socket), target, reach[role].clone());
                forwards.push(forward.map_err(|e| HostError(format!("service {role}: {e}")))?);
            }
            rustix::io::write(&release, b"!").map(drop).map_err(|e| HostError(e.to_string()))
        };
        if let Err(e) = start() {
            forget(main as u32);
            return Err(e);
        }
    }
    Ok(Running { child, watch, secrets, inside: first, _forwards: forwards, _sockets: sockets })
}

/// Sockets in a directory that the module sees as `/services`.
fn unix_services(
    grants: &Grants,
    reach: &BTreeMap<String, Arc<Mutex<Reach>>>,
    forwards: &mut Vec<Forward>,
) -> Result<tempfile::TempDir> {
    let mut run = || -> std::io::Result<tempfile::TempDir> {
        let directory = tempfile::Builder::new().prefix("dolly-services-").tempdir()?;
        for (role, address) in grants.services.iter().filter(|(_, a)| a.path.is_some()) {
            let socket = std::os::unix::net::UnixListener::bind(directory.path().join(role))?;
            let target = address.clone();
            forwards.push(forward::start(Inside::Unix(socket), target, reach[role].clone())?);
        }
        Ok(directory)
    };
    run().map_err(|e| HostError(format!("cannot prepare the services: {e}")))
}

/// Reads which process bubblewrap created. If it failed, its last words are
/// the reason.
async fn first_inside(report: OwnedFd, child: &mut Child) -> Result<(i32, OwnedFd)> {
    let read = async {
        let mut report = pipe::Receiver::from_owned_fd(report).ok()?;
        let mut text = String::new();
        while !text.contains('}') {
            let mut part = [0u8; 1024];
            let n = report.read(&mut part).await.ok().filter(|n| *n > 0)?;
            text.push_str(std::str::from_utf8(&part[..n]).ok()?);
        }
        let report: serde_json::Value = serde_json::from_str(&text).ok()?;
        let pid = Pid::from_raw(report["child-pid"].as_i64()? as i32)?;
        // It cannot have ended yet: it waits for permission to continue.
        let flags = rustix::process::PidfdFlags::empty();
        Some((pid.as_raw_nonzero().get(), rustix::process::pidfd_open(pid, flags).ok()?))
    };
    if let Ok(Some(found)) = tokio::time::timeout(Duration::from_secs(10), read).await {
        return Ok(found);
    }
    let _ = child.start_kill();
    let mut reason = Vec::new();
    if let Some(mut stderr) = child.stderr.take() {
        let all = stderr.read_to_end(&mut reason);
        let _ = tokio::time::timeout(Duration::from_secs(1), all).await;
    }
    let _ = child.wait().await;
    let reason = String::from_utf8_lossy(&reason);
    let reason = reason.trim().rsplit('\n').next().unwrap_or_default();
    fail(format!("the module cannot be confined: {reason}"))
}

/// Call after the main process has been waited for.
pub fn forget(pid: u32) {
    MAIN_PROCESSES.lock().expect("no panic while held").remove(&(pid as i32));
}

/// Ends processes that modules started and left behind. When a parent dies,
/// its children are handed to this process and are found in the next round,
/// so the whole tree is covered. Returns the ones that did not end in time.
pub async fn end_orphans() -> Vec<i32> {
    if !ADOPTS_ORPHANS.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let mut left = Vec::new();
    for round in 0..100 {
        left = children_of(rustix::process::getpid().as_raw_nonzero().get());
        let known = MAIN_PROCESSES.lock().expect("no panic while held").clone();
        left.retain(|pid| !known.contains(pid));
        if left.is_empty() {
            break;
        }
        for pid in left.iter().filter_map(|p| Pid::from_raw(*p)) {
            // Safe against reuse: a child keeps its number until it is waited for.
            let _ = rustix::process::kill_process(pid, Signal::KILL);
            let _ = rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::NOHANG);
        }
        tokio::time::sleep(Duration::from_millis(1 + round)).await;
    }
    left
}

fn processes() -> impl Iterator<Item = i32> {
    let entries = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    entries.filter_map(|e| e.file_name().to_str().and_then(|n| n.parse().ok()))
}

fn children_of(parent: i32) -> Vec<i32> {
    let is_child = |pid: &i32| {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { return false };
        // The name in parentheses may contain anything, so split after it.
        let fields = stat.rsplit_once(')').map_or("", |(_, rest)| rest);
        fields.split_whitespace().nth(1).and_then(|p| p.parse().ok()) == Some(parent)
    };
    processes().filter(is_child).collect()
}

/// Processes that belong to one of these modules, left over from an earlier
/// host. Their data must not be used by a second set of processes.
pub fn left_over(mids: &BTreeSet<String>) -> Vec<i32> {
    let prefix = format!("{MODULE_ID}=");
    let belongs = |pid: &i32| {
        // Only processes of the same user are readable, and only those matter.
        let Ok(environment) = std::fs::read(format!("/proc/{pid}/environ")) else { return false };
        environment.split(|b| *b == 0).any(|entry| {
            std::str::from_utf8(entry)
                .is_ok_and(|e| e.strip_prefix(&prefix).is_some_and(|mid| mids.contains(mid)))
        })
    };
    processes().filter(belongs).collect()
}

/// Ends what is left over from an earlier host and returns what remains. Only
/// for the owner of the instance's lock: then that host is certainly gone.
///
/// Normally the kernel has ended everything already. But bubblewrap has a
/// moment, before it starts the module, in which its inner process waits
/// forever if the outer one is killed.
pub async fn end_left_over(mids: &BTreeSet<String>) -> Vec<i32> {
    let mut left = left_over(mids);
    for round in 0..100 {
        if left.is_empty() {
            break;
        }
        if round >= 5 {
            for pid in left.iter().filter_map(|p| Pid::from_raw(*p)) {
                // The descriptor names one process, even if its number is used
                // again. So look once more who it is, now that it is held.
                let flags = rustix::process::PidfdFlags::empty();
                if let Ok(process) = rustix::process::pidfd_open(pid, flags)
                    && left_over(mids).contains(&pid.as_raw_nonzero().get())
                {
                    let _ = rustix::process::pidfd_send_signal(&process, Signal::KILL);
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        left = left_over(mids);
    }
    left
}
