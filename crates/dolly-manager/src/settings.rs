//! `manager.json`: decisions about the manager itself, not about instances.

use dolly_host::{Result, fail};
use serde::Deserialize;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Settings {
    pub format: u64,
    #[serde(default)]
    pub start_with: StartWith,
    #[serde(default)]
    pub restarts: Restarts,
    #[serde(default)]
    pub keep: Keep,
    /// The web console. Off if absent.
    #[serde(default)]
    pub web: Option<Web>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Web {
    #[serde(default = "Web::listen")]
    pub listen: SocketAddr,
    /// A session ends after this time, whether it is used or not.
    #[serde(default = "Web::session_hours")]
    pub session_hours: u64,
}

impl Web {
    fn listen() -> SocketAddr {
        (Ipv4Addr::LOCALHOST, 7117).into()
    }

    fn session_hours() -> u64 {
        12
    }
}

/// How workers are started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StartWith {
    /// With systemd where that is possible, otherwise as plain processes.
    #[default]
    Auto,
    Systemd,
    Processes,
}

/// When an instance that ends unexpectedly is not started again.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase", default)]
pub struct Restarts {
    pub failures: usize,
    pub within_seconds: u64,
}

impl Default for Restarts {
    fn default() -> Self {
        Restarts { failures: 3, within_seconds: 60 }
    }
}

/// How long the manager remembers.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase", default)]
pub struct Keep {
    pub events: i64,
    /// Repeating an operation is safe for this long.
    pub operation_days: i64,
    /// Time between seeing a plan and carrying it out.
    pub plan_minutes: i64,
}

impl Default for Keep {
    fn default() -> Self {
        Keep { events: 10_000, operation_days: 30, plan_minutes: 15 }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            format: 1,
            start_with: StartWith::Auto,
            restarts: Restarts::default(),
            keep: Keep::default(),
            web: None,
        }
    }
}

impl Settings {
    /// The file is optional.
    pub fn read(home: &Path) -> Result<Settings> {
        let file = home.join("manager.json");
        if !file.exists() {
            return Ok(Settings::default());
        }
        let settings: Settings = dolly_config::read(&file)?;
        let wrong = |what: &str| fail(format!("{}: {what}", file.display()));
        let Settings { format, restarts, keep, web, .. } = &settings;
        if *format != 1 {
            return wrong("\"format\" must be 1");
        }
        if !(1..=100).contains(&restarts.failures)
            || !(1..=86_400).contains(&restarts.within_seconds)
        {
            return wrong("\"restarts\" permits 1 to 100 failures within 1 to 86400 seconds");
        }
        if !(100..=1_000_000).contains(&keep.events)
            || !(1..=3650).contains(&keep.operation_days)
            || !(1..=1440).contains(&keep.plan_minutes)
        {
            return wrong(
                "\"keep\" permits 100 to 1000000 events, 1 to 3650 days for operations and \
                 1 to 1440 minutes for plans",
            );
        }
        if let Some(web) = web {
            // Whoever can reach it can try to get in, and the connection is
            // not encrypted. Reach it from elsewhere through a tunnel.
            if !web.listen.ip().is_loopback() {
                return wrong(
                    "\"web.listen\" must be an address of this machine, 127.0.0.1 or ::1",
                );
            }
            if !(1..=720).contains(&web.session_hours) {
                return wrong("\"web.sessionHours\" permits 1 to 720");
            }
        }
        Ok(settings)
    }
}
