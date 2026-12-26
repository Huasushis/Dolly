//! Runs one Dolly instance.
//!
//! An instance is a private directory with its own identity, configuration and
//! data. The **worker** is the process that currently runs it: it holds the
//! directory lock, owns the database and starts one process per module.
//!
//! ```text
//! module process ⇄ session ─ commit ─→ ┐
//! module process ⇄ session ─ commit ─→ ├ writer thread ─→ SQLite
//!                     ↑                │   (two fair queues)
//!                     └──── view ──────┘
//! ```
//!
//! Linux only: it relies on `flock`, sealed memory files, parent-death signals
//! and child subreaping.

pub mod activity;
pub mod client;
pub mod confine;
pub mod control;
pub mod engine;
pub mod forward;
pub mod grants;
pub mod instance;
mod logs;
pub mod process;
pub mod resources;
pub mod session;
pub mod supervisor;
pub mod testing;
pub mod worker;

use std::fmt;

/// A failure to set up or run an instance, phrased for the operator.
#[derive(Debug)]
pub struct HostError(pub String);

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HostError {}

impl From<dolly_config::ConfigError> for HostError {
    fn from(e: dolly_config::ConfigError) -> Self {
        HostError(e.0)
    }
}

impl From<dolly_store::StoreError> for HostError {
    fn from(e: dolly_store::StoreError) -> Self {
        HostError(e.to_string())
    }
}

impl From<engine::Stopped> for HostError {
    fn from(_: engine::Stopped) -> Self {
        HostError("the writer thread has stopped".into())
    }
}

pub type Result<T> = std::result::Result<T, HostError>;

pub fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(HostError(message.into()))
}

/// A random identifier: a prefix and 128 random bits in hexadecimal.
pub fn new_id(prefix: &str) -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the operating system provides random numbers");
    bytes.iter().fold(prefix.to_string(), |id, b| id + &format!("{b:02x}"))
}
