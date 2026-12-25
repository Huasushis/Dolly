//! What travels between the Dolly host and a module process.
//!
//! * [`frame`] — length-prefixed JSON objects on a byte stream;
//! * [`message`] — the dictionary that modules exchange, and how a reader that
//!   does not know every format still sees the rest of it;
//! * [`protocol`] — requests, responses and error codes, version 1;
//! * [`start`] — the configuration a module process reads once at startup.
//!
//! `docs/protocol.md` is the normative description. This crate performs no
//! input or output.

pub mod frame;
pub mod message;
pub mod protocol;
pub mod start;

pub use message::{Message, View};
pub use protocol::{ErrorCode, Rejection};

/// Largest encoded message (the `value` of a `send`), in bytes.
pub const MAX_VALUE: usize = 262_144;
/// Largest encoded private state, in bytes.
pub const MAX_STATE: usize = 262_144;
/// Most keys in one message.
pub const MAX_KEYS: usize = 512;
