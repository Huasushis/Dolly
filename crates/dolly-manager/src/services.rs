//! Runs workers as services of systemd.
//!
//! Every worker becomes a service of the user, named after its instance. That
//! has three effects. The worker does not depend on the terminal or service the
//! manager runs in. Systemd puts all its processes into a *control group*, a
//! set that no process can leave, so it can be seen for certain whether one of
//! them still exists. And the worker may divide this group among its modules,
//! to limit what each of them uses.
//!
//! Systemd never restarts a worker. That is decided by the manager alone.

use dolly_host::{HostError, Result, fail};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

const SLICE: &str = "dolly.slice";
const PATIENCE: Duration = Duration::from_secs(20);
/// How long a worker may take to stop its modules when systemd ends it, for
/// example because the machine is shut down.
const STOP_SECONDS: u32 = 60;

pub struct Services {
    /// Directory of the slice in the control group file system.
    slice: PathBuf,
}

async fn output(command: &mut Command) -> Result<String> {
    let name = command.as_std().get_program().to_string_lossy().into_owned();
    command.stdin(Stdio::null()).kill_on_drop(true);
    let done = tokio::time::timeout(PATIENCE, command.output())
        .await
        .map_err(|_| HostError(format!("{name} did not answer")))?
        .map_err(|e| HostError(format!("cannot run {name}: {e}")))?;
    if !done.status.success() {
        return fail(format!("{name}: {}", String::from_utf8_lossy(&done.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&done.stdout).trim().to_string())
}

async fn property(unit: Option<&str>, name: &str) -> Result<String> {
    let mut command = Command::new("systemctl");
    command.args(["--user", "show", "--value", "--property", name]).args(unit);
    output(&mut command).await
}

fn unit(iid: &str) -> String {
    let plain = |c: char| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' };
    format!("dolly-{}.service", iid.chars().map(plain).collect::<String>())
}

impl Services {
    /// Fails with the reason if this user has no systemd to start services.
    pub async fn find() -> Result<Services> {
        let group = property(None, "ControlGroup").await?;
        let root = Path::new("/sys/fs/cgroup").join(group.trim_start_matches('/'));
        if group.is_empty() || !root.join("cgroup.events").exists() {
            return fail("the control groups of systemd are not visible");
        }
        output(Command::new("systemd-run").arg("--version")).await?;
        Ok(Services { slice: root.join(SLICE) })
    }

    /// Whether a process of the last run still exists, whatever became of its
    /// parents.
    pub fn has_processes(&self, iid: &str) -> bool {
        let events = self.slice.join(unit(iid)).join("cgroup.events");
        let text = std::fs::read_to_string(events).unwrap_or_default();
        text.lines().any(|l| l == "populated 1")
    }

    /// Waits until systemd has forgotten the last run. Also notices a start
    /// that another manager requested and that has not happened yet.
    pub async fn is_free(&self, iid: &str) -> Result<bool> {
        for _ in 0..40 {
            if property(Some(&unit(iid)), "LoadState").await? == "not-found" {
                return Ok(true);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(false)
    }

    /// Returns when the program was started, not when it is ready.
    pub async fn start(
        &self,
        iid: &str,
        command: &std::process::Command,
        log: &Path,
    ) -> Result<()> {
        let mut run = Command::new("systemd-run");
        run.args(["--user", "--quiet", "--collect", "--service-type=exec"]);
        run.arg(format!("--slice={SLICE}")).arg(format!("--unit={}", unit(iid)));
        run.arg(format!("--description=Dolly instance {iid}"));
        let mut output_file = OsString::from("append:");
        output_file.push(log);
        for stream in ["StandardOutput", "StandardError"] {
            let mut setting = OsString::from(format!("{stream}="));
            setting.push(&output_file);
            run.arg("-p").arg(setting);
        }
        for setting in [
            "Restart=no",
            "Delegate=yes",
            // The worker stops its modules itself. What is left when it has
            // ended is killed.
            "KillMode=mixed",
            // A module that uses too much memory ends, not the worker.
            "OOMPolicy=continue",
            &format!("TimeoutStopSec={STOP_SECONDS}"),
        ] {
            run.arg("-p").arg(setting);
        }
        // The rest of the environment is that of the user's services.
        for name in ["PATH", "LANG"] {
            if let Some(value) = std::env::var_os(name) {
                let mut setting = OsString::from(format!("--setenv={name}="));
                setting.push(value);
                run.arg(setting);
            }
        }
        run.arg("--").arg(command.get_program());
        for argument in command.get_args() {
            // Systemd replaces variables in arguments. A doubled sign stays one.
            let Some(text) = argument.to_str() else {
                return fail(format!("{} is not valid text", argument.display()));
            };
            run.arg(text.replace('$', "$$"));
        }
        output(&mut run).await.map(drop)
    }
}
