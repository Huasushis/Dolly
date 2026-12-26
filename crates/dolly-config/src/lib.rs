//! The three documents that describe an instance, each with its own author.
//!
//! * A **package manifest** ([`manifest`]) is written by the module author: how
//!   to start the program, its ports, parameters and the services it needs.
//! * An **instance template** ([`template`]) is written by whoever designs the
//!   instance: which modules exist, their parameters and connections.
//! * A **deployment file** ([`deploy`]) is written by whoever runs it: where
//!   the needed services are reachable from the module processes.
//!
//! Moving an instance to another machine changes only the last one.

use serde::de::DeserializeOwned;
use std::fmt;
use std::io::Read;
use std::path::Path;

pub mod component;
pub mod deploy;
pub mod library;
pub mod manifest;
pub mod template;

pub use component::{Component, ComponentCopy};
pub use deploy::Deployment;
pub use library::{Installed, Library};
pub use manifest::Manifest;
pub use template::{Plan, ResolvedModule, Template};

/// Largest manifest, template or deployment file, in bytes.
pub const MAX_DOCUMENT: u64 = 262_144;

/// Longest label, in characters.
pub const MAX_LABEL: usize = 80;

/// A problem in a document, phrased for the person who wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

pub type Result<T> = std::result::Result<T, ConfigError>;

pub(crate) fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(ConfigError(message.into()))
}

pub(crate) fn ensure(ok: bool, message: impl FnOnce() -> String) -> Result<()> {
    if ok { Ok(()) } else { fail(message()) }
}

/// Reads a JSON document with the size limit and strict syntax.
pub fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let shown = path.display();
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_DOCUMENT + 1).read_to_end(&mut bytes))
        .map_err(|e| ConfigError(format!("{shown}: {e}")))?;
    ensure(bytes.len() as u64 <= MAX_DOCUMENT, || {
        format!("{shown}: larger than {MAX_DOCUMENT} bytes")
    })?;
    parse(&bytes).map_err(|e| ConfigError(format!("{shown}: {e}")))
}

pub fn parse<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    let value = dolly_json::parse(bytes).map_err(|e| ConfigError(e.to_string()))?;
    serde_json::from_value(value).map_err(|e| ConfigError(e.to_string()))
}

pub(crate) fn check_name(what: &str, name: &str) -> Result<()> {
    ensure(dolly_graph::is_name(name), || {
        format!("{what} {name:?} must be a letter followed by up to 62 letters, digits, '_' or '-'")
    })
}

pub(crate) fn check_format(format: u64) -> Result<()> {
    ensure(format == 1, || format!("format {format} is not supported, expected 1"))
}

/// Labels are shown to people. They may repeat, but must be visible and must
/// not contain characters that reorder or hide surrounding text.
pub fn check_label(label: &str) -> Result<()> {
    let hidden = |c: char| {
        c.is_control()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{feff}')
    };
    let ok = !label.trim().is_empty()
        && label.chars().count() <= MAX_LABEL
        && !label.chars().any(hidden);
    ensure(ok, || format!("label {label:?} must be 1 to {MAX_LABEL} printable characters"))
}
