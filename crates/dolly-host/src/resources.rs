//! Limits for what the processes of one module use together.
//!
//! The kernel enforces them if the worker was given a *control group* of its
//! own, which the manager arranges with systemd. Not every system hands out
//! every kind of limit. What the kernel does not enforce is measured twice a
//! second instead, and a module that uses more is ended. A limit that can be
//! neither enforced nor measured is refused before anything starts.

use crate::{HostError, Result, fail};
use dolly_config::deploy::ProcessLimits;
use serde::Serialize;
use std::collections::BTreeSet;
use std::fs;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How often limits are measured that the kernel does not enforce.
pub const MEASURE_EVERY: Duration = Duration::from_millis(500);
/// Length of the periods in which processor time is granted.
const PERIOD_MICROS: u64 = 100_000;

/// A directory in the control group file system that belongs to this worker.
#[derive(Debug, Clone)]
pub struct Groups {
    root: PathBuf,
    controllers: BTreeSet<String>,
}

/// The control group of one module.
#[derive(Debug, Clone)]
pub struct Group {
    path: PathBuf,
}

fn note<T>(path: &Path, result: std::io::Result<T>) -> Result<T> {
    result.map_err(|e| HostError(format!("control group {}: {e}", path.display())))
}

fn words(path: &Path) -> BTreeSet<String> {
    let text = fs::read_to_string(path).unwrap_or_default();
    text.split_whitespace().map(String::from).collect()
}

impl Groups {
    /// Takes over the group this process is in, if systemd says that it was
    /// handed over. Groups made by somebody else are never touched.
    pub fn take() -> Result<Option<Groups>> {
        let own = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        let Some(own) = own.lines().find_map(|l| l.strip_prefix("0::/")) else { return Ok(None) };
        let root = Path::new("/sys/fs/cgroup").join(own);
        let mut mark = [0u8; 8];
        match rustix::fs::getxattr(&root, "user.delegate", &mut mark[..]) {
            Ok(1) if mark[0] == b'1' => {}
            _ => return Ok(None),
        }
        // A group with subgroups must not contain processes itself.
        let worker = root.join("worker");
        note(&worker, fs::create_dir(&worker))?;
        note(&worker, fs::write(worker.join("cgroup.procs"), "0"))?;
        let mut controllers = words(&root.join("cgroup.controllers"));
        controllers.retain(|c| matches!(c.as_str(), "memory" | "pids" | "cpu"));
        for controller in controllers.clone() {
            if fs::write(root.join("cgroup.subtree_control"), format!("+{controller}")).is_err() {
                controllers.remove(&controller);
            }
        }
        Ok(Some(Groups { root, controllers }))
    }

    /// Creates the group of a module, or takes the one of its last process.
    pub fn module(&self, name: &str, limits: &ProcessLimits) -> Result<Group> {
        let path = self.root.join(format!("module-{name}"));
        if !path.exists() {
            note(&path, fs::create_dir(&path))?;
        }
        let set = |file: &str, value: String| note(&path, fs::write(path.join(file), value));
        if self.controllers.contains("memory") {
            let bytes = limits.memory_mb.map_or("max".into(), |mb| (mb << 20).to_string());
            set("memory.max", bytes)?;
            // Not one of its processes at random, but all of them.
            set("memory.oom.group", "1".into())?;
            let _ = fs::write(path.join("memory.swap.max"), "0");
        }
        if self.controllers.contains("pids") {
            set("pids.max", limits.processes.map_or("max".into(), |n| (n + OVERHEAD).to_string()))?;
        }
        if self.controllers.contains("cpu") {
            let quota =
                limits.cpu_percent.map_or("max".into(), |p| (p * PERIOD_MICROS / 100).to_string());
            set("cpu.max", format!("{quota} {PERIOD_MICROS}"))?;
        }
        Ok(Group { path })
    }
}

/// Processes of bubblewrap itself: one outside and one inside.
const OVERHEAD: u64 = 2;

impl Group {
    /// A process that writes "0" to this descriptor joins the group.
    pub fn entrance(&self) -> Result<OwnedFd> {
        let file = self.path.join("cgroup.procs");
        note(&self.path, fs::OpenOptions::new().write(true).open(file).map(OwnedFd::from))
    }

    /// Ends every process in the group.
    pub fn kill(&self) {
        let _ = fs::write(self.path.join("cgroup.kill"), "1");
    }

    pub fn is_empty(&self) -> bool {
        let events = fs::read_to_string(self.path.join("cgroup.events")).unwrap_or_default();
        events.lines().any(|l| l == "populated 0")
    }

    /// How often the kernel ended the module because of the memory limit.
    fn out_of_memory(&self) -> u64 {
        let events = fs::read_to_string(self.path.join("memory.events")).unwrap_or_default();
        let count = events.lines().find_map(|l| l.strip_prefix("oom_kill "));
        count.and_then(|n| n.parse().ok()).unwrap_or(0)
    }
}

/// Checks that all limits can be kept, before anything starts.
pub fn check(groups: Option<&Groups>, limits: &ProcessLimits) -> Result<()> {
    let processor = groups.is_some_and(|g| g.controllers.contains("cpu"));
    if limits.cpu_percent.is_some() && !processor {
        return fail(
            "cpuPercent cannot be enforced here: it needs an instance that the manager started \
             with systemd, and a system that lets users limit processor time",
        );
    }
    Ok(())
}

/// What the processes of a module use at one moment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub memory_bytes: u64,
    pub processes: u64,
    /// Processor time of the processes that exist now.
    pub cpu_ms: u64,
}

/// Watches the limits of one running module.
pub struct Watch {
    pub main: i32,
    pub limits: ProcessLimits,
    pub group: Option<Group>,
    pub out_of_memory_before: u64,
    /// The module's own directories.
    pub directories: Vec<PathBuf>,
}

impl Watch {
    pub fn new(
        main: i32,
        limits: ProcessLimits,
        group: Option<Group>,
        directories: Vec<PathBuf>,
    ) -> Watch {
        let out_of_memory_before = group.as_ref().map_or(0, Group::out_of_memory);
        Watch { main, limits, group, out_of_memory_before, directories }
    }

    pub fn is_needed(&self) -> bool {
        self.limits.memory_mb.or(self.limits.processes).or(self.limits.disk_mb).is_some()
    }

    /// Which limit is exceeded now, in words.
    pub fn exceeded(&self) -> Option<String> {
        let usage = usage(self.main);
        let memory = usage.memory_bytes >> 20;
        if let Some(limit) = self.limits.memory_mb.filter(|l| memory > *l) {
            return Some(format!("uses {memory} MB of memory, the limit is {limit}"));
        }
        let processes = usage.processes.saturating_sub(OVERHEAD);
        if let Some(limit) = self.limits.processes.filter(|l| processes > *l) {
            return Some(format!("has {processes} processes, the limit is {limit}"));
        }
        let limit = self.limits.disk_mb?;
        let bytes: u64 = self.directories.iter().map(|d| size(d, limit << 20)).sum();
        (bytes > limit << 20).then(|| format!("its files exceed the limit of {limit} MB"))
    }

    /// Why the kernel ended the module, if it was a limit.
    pub fn verdict(&self) -> Option<String> {
        let kills = self.group.as_ref()?.out_of_memory();
        (kills > self.out_of_memory_before).then(|| "exceeded its memory limit".into())
    }
}

/// Bytes on the device, counted until they exceed `enough`.
fn size(directory: &Path, enough: u64) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut total = 0;
    let mut pending = vec![directory.to_path_buf()];
    while let Some(path) = pending.pop() {
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            total += meta.blocks() * 512;
            if meta.is_dir() {
                pending.push(entry.path());
            }
            if total > enough {
                return total;
            }
        }
    }
    total
}

/// A process and everything it started that is still connected to it.
pub fn family(main: i32) -> Vec<i32> {
    let mut found = vec![main];
    let mut next = 0;
    while let Some(pid) = found.get(next).copied() {
        next += 1;
        let threads = fs::read_dir(format!("/proc/{pid}/task")).into_iter().flatten().flatten();
        for thread in threads {
            let children = fs::read_to_string(thread.path().join("children")).unwrap_or_default();
            found.extend(children.split_whitespace().filter_map(|c| c.parse::<i32>().ok()));
        }
    }
    found
}

pub fn usage(main: i32) -> Usage {
    let mut usage = Usage::default();
    let tick = rustix::param::clock_ticks_per_second().max(1);
    for pid in family(main) {
        let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else { continue };
        let kilobytes = |name: &str| -> u64 {
            let line = status.lines().find_map(|l| l.strip_prefix(name));
            line.and_then(|l| l.split_whitespace().next()?.parse().ok()).unwrap_or(0)
        };
        // Not what is only mapped from files: it is shared with others.
        let own = kilobytes("RssAnon:") + kilobytes("RssShmem:") + kilobytes("VmSwap:");
        usage.memory_bytes += own << 10;
        usage.processes += 1;
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let fields = stat.rsplit_once(')').map_or("", |(_, rest)| rest);
        let ticks: u64 =
            fields.split_whitespace().skip(11).take(2).filter_map(|t| t.parse::<u64>().ok()).sum();
        usage.cpu_ms += ticks * 1000 / tick;
    }
    usage
}
