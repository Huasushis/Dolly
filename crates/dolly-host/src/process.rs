//! Starting and ending module processes.
//!
//! Each module gets its own session and process group, no terminal, a small
//! environment, its data directory as working directory, and pipes for the
//! protocol. It is killed when the host dies.
//!
//! This confines well-behaved programs. It is not a sandbox: a module runs
//! with the rights of the user and can open files and connections itself.

use crate::{HostError, Result, fail};
use dolly_config::Installed;
use dolly_config::manifest::Runtime;
use dolly_wire::start::{CONFIG_FD, MAX_CONFIG, StartConfig};
use rustix::fs::{MemfdFlags, Mode, OFlags, SealFlags};
use rustix::process::{Pid, Resource, Rlimit, Signal};
use std::collections::BTreeSet;
use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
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

fn find_program(name: &str) -> Result<PathBuf> {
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

/// A read-only descriptor with the startup configuration. The data exists only
/// in memory and cannot be changed by anyone, including this process.
fn config_descriptor(config: &StartConfig) -> Result<OwnedFd> {
    let text = serde_json::to_vec(config).expect("a configuration serializes");
    if text.len() > MAX_CONFIG {
        return fail(format!("the startup configuration exceeds {MAX_CONFIG} bytes"));
    }
    let build = || -> std::io::Result<OwnedFd> {
        let flags = MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING;
        let mut file = std::fs::File::from(rustix::fs::memfd_create("dolly-config", flags)?);
        file.write_all(&text)?;
        let seals = SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL;
        rustix::fs::fcntl_add_seals(&file, seals)?;
        let again = format!("/proc/self/fd/{}", file.as_raw_fd());
        Ok(rustix::fs::open(again, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())?)
    };
    build().map_err(|e| HostError(format!("cannot pass the startup configuration: {e}")))
}

/// Starts a module. Must be called on a thread that lives as long as the
/// module should: the parent-death signal refers to the starting thread.
pub fn spawn(
    package: &Installed,
    config: &StartConfig,
    data: &Path,
    cache: &Path,
) -> Result<Child> {
    let run = &package.manifest.run;
    let entry = package.directory.canonicalize().unwrap_or_default().join(&run.entry);
    let mut command = match run.runtime {
        Runtime::Python => {
            let mut c = Command::new(find_program("python3")?);
            // No bytecode files in the package, no packages from the home directory.
            c.args(["-B", "-s"]).arg(&entry);
            c
        }
        Runtime::Node => {
            let mut c = Command::new(find_program("node")?);
            c.arg(&entry);
            c
        }
        Runtime::Native => Command::new(&entry),
    };
    let descriptor = config_descriptor(config)?;
    let number = descriptor.as_raw_fd();
    command
        .current_dir(data)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("LANG", "C.UTF-8")
        .env("HOME", data)
        .env("TMPDIR", cache)
        .env(CONFIG_FD, number.to_string())
        .env(MODULE_ID, &config.mid)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let host = rustix::process::getpid();
    // SAFETY: the closure runs between fork and exec and only makes system
    // calls; it does not allocate or take locks.
    unsafe {
        command.pre_exec(move || {
            rustix::process::setsid()?;
            rustix::process::set_parent_process_death_signal(Some(Signal::KILL))?;
            if rustix::process::getppid() != Some(host) {
                return Err(std::io::Error::from_raw_os_error(3)); // the host is already gone
            }
            rustix::thread::set_no_new_privs(true)?;
            let none = Rlimit { current: Some(0), maximum: Some(0) };
            rustix::process::setrlimit(Resource::Core, none)?;
            let descriptor = rustix::fd::BorrowedFd::borrow_raw(number);
            rustix::io::fcntl_setfd(descriptor, rustix::io::FdFlags::empty())?;
            Ok(())
        });
    }
    let program = entry.display();
    let child = command.spawn().map_err(|e| HostError(format!("cannot start {program}: {e}")))?;
    if let Some(pid) = child.id() {
        MAIN_PROCESSES.lock().expect("no panic while held").insert(pid as i32);
    }
    Ok(child)
}

/// Asks the main process to end. The child must not have been waited for.
pub fn terminate(child: &Child) {
    if let Some(pid) = child.id().and_then(|p| Pid::from_raw(p as i32)) {
        let _ = rustix::process::kill_process(pid, Signal::TERM);
    }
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
