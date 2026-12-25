//! Framing: a 4-byte unsigned big-endian length, then exactly that many bytes
//! holding one JSON object. No byte order mark, no line breaks between frames.

use serde_json::Value;
use std::fmt;

/// Largest frame body, in bytes.
pub const MAX_FRAME: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    /// The length prefix is zero or above [`MAX_FRAME`].
    Length(u64),
    Json(dolly_json::JsonError),
    /// The body is valid JSON but not an object.
    NotAnObject,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameError::Length(n) => write!(f, "frame length {n} is not in 1..={MAX_FRAME}"),
            FrameError::Json(e) => e.fmt(f),
            FrameError::NotAnObject => write!(f, "frame body is not a JSON object"),
        }
    }
}

impl std::error::Error for FrameError {}

/// Encodes one frame. Fails only if the body is too long.
pub fn encode(value: &Value) -> Result<Vec<u8>, FrameError> {
    let mut frame = vec![0; 4];
    serde_json::to_writer(&mut frame, value).expect("a JSON value always serializes");
    let body = frame.len() - 4;
    if body > MAX_FRAME {
        return Err(FrameError::Length(body as u64));
    }
    frame[..4].copy_from_slice(&(body as u32).to_be_bytes());
    Ok(frame)
}

/// Reassembles frames from pieces of any size.
///
/// After an error the stream position is unknown: close the connection.
#[derive(Debug, Default)]
pub struct Decoder {
    buffer: Vec<u8>,
    start: usize,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        if self.start > 0 {
            self.buffer.drain(..self.start);
            self.start = 0;
        }
        self.buffer.extend_from_slice(bytes);
    }

    /// The next complete frame, or `None` if more bytes are needed. The length
    /// is checked as soon as it is known, before the body arrives.
    pub fn next_frame(&mut self) -> Result<Option<Value>, FrameError> {
        let waiting = &self.buffer[self.start..];
        let Some((prefix, rest)) = waiting.split_first_chunk::<4>() else {
            return Ok(None);
        };
        let length = u32::from_be_bytes(*prefix) as usize;
        if length == 0 || length > MAX_FRAME {
            return Err(FrameError::Length(length as u64));
        }
        let Some(body) = rest.get(..length) else {
            return Ok(None);
        };
        let value = dolly_json::parse(body).map_err(FrameError::Json)?;
        self.start += 4 + length;
        if value.is_object() { Ok(Some(value)) } else { Err(FrameError::NotAnObject) }
    }

    /// Whether the stream may end here without cutting a frame in half.
    pub fn is_empty(&self) -> bool {
        self.start == self.buffer.len()
    }
}
