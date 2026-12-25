//! A message is a non-empty dictionary of independent entries.
//!
//! `data` holds the values. `type` may name the format of an entry, and `alt`
//! may add a plain-text description. A reader declares which formats it
//! understands. Entries in other formats are reported as missing instead of
//! making the whole message unreadable, so new formats can be introduced
//! without changing existing readers.

use crate::{MAX_KEYS, MAX_VALUE};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub const TEXT: &str = "text";
pub const JSON: &str = "json";

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    data: Map<String, Value>,
    formats: BTreeMap<String, String>,
    alt: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageError {
    /// Not an object with `data` and optional `type` and `alt`.
    Shape,
    /// `data` is empty or has an empty key.
    EmptyKey,
    /// `type` or `alt` mentions a key that `data` does not have.
    UnknownKey(String),
    /// A format name or description is not a non-empty string.
    Annotation(String),
    /// Declared `text`, but the value is not a string.
    NotText(String),
    TooLarge,
}

impl fmt::Display for MessageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MessageError::Shape => {
                write!(f, "a message is an object with \"data\" and optional \"type\" and \"alt\"")
            }
            MessageError::EmptyKey => {
                write!(f, "\"data\" needs at least one entry and no empty key")
            }
            MessageError::UnknownKey(k) => write!(f, "{k:?} is annotated but not in \"data\""),
            MessageError::Annotation(k) => {
                write!(f, "\"type\" and \"alt\" of {k:?} must be non-empty strings")
            }
            MessageError::NotText(k) => write!(f, "{k:?} is declared text but is not a string"),
            MessageError::TooLarge => {
                write!(f, "a message is limited to {MAX_KEYS} entries and {MAX_VALUE} bytes")
            }
        }
    }
}

impl std::error::Error for MessageError {}

/// What one input port may see of a message.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct View {
    /// Entries in a format the reader understands.
    pub data: Map<String, Value>,
    /// Format of every entry in `data`.
    pub formats: BTreeMap<String, String>,
    /// Descriptions, if the reader understands text. Present even when the
    /// original is readable.
    pub alt: BTreeMap<String, String>,
    /// Entries that exist but whose format the reader does not understand.
    pub missing: Vec<String>,
}

fn default_format(value: &Value) -> &'static str {
    if value.is_string() { TEXT } else { JSON }
}

impl Message {
    pub fn from_value(value: Value) -> Result<Message, MessageError> {
        let Value::Object(mut fields) = value else {
            return Err(MessageError::Shape);
        };
        let Some(Value::Object(data)) = fields.remove("data") else {
            return Err(MessageError::Shape);
        };
        let formats = annotations(fields.remove("type"), &data)?;
        let alt = annotations(fields.remove("alt"), &data)?;
        if !fields.is_empty() {
            return Err(MessageError::Shape);
        }
        if data.is_empty() || data.contains_key("") {
            return Err(MessageError::EmptyKey);
        }
        for (key, format) in &formats {
            if format == TEXT && !data[key].is_string() {
                return Err(MessageError::NotText(key.clone()));
            }
        }
        if data.len() > MAX_KEYS {
            return Err(MessageError::TooLarge);
        }
        Ok(Message { data, formats, alt })
    }

    /// The canonical object. Empty `type` and `alt` are left out, so messages
    /// that mean the same have the same encoding.
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("data".into(), Value::Object(self.data.clone()));
        for (name, entries) in [("type", &self.formats), ("alt", &self.alt)] {
            if !entries.is_empty() {
                out.insert(name.into(), strings(entries));
            }
        }
        Value::Object(out)
    }

    /// Compact encoding, or an error if it exceeds [`MAX_VALUE`].
    pub fn encode(&self) -> Result<String, MessageError> {
        let text = dolly_json::canonical(&self.to_value());
        if text.len() > MAX_VALUE { Err(MessageError::TooLarge) } else { Ok(text) }
    }

    pub fn data(&self) -> &Map<String, Value> {
        &self.data
    }

    pub fn format_of(&self, key: &str) -> Option<&str> {
        let value = self.data.get(key)?;
        Some(self.formats.get(key).map_or_else(|| default_format(value), String::as_str))
    }

    /// Every format used by an original entry. Descriptions do not count.
    pub fn formats(&self) -> BTreeSet<&str> {
        self.data.keys().filter_map(|k| self.format_of(k)).collect()
    }

    /// What a reader that understands `accepted` sees.
    pub fn view(&self, accepted: &BTreeSet<String>) -> View {
        let mut view = View::default();
        for (key, value) in &self.data {
            let format = self.format_of(key).expect("key comes from data");
            if accepted.contains(format) {
                view.data.insert(key.clone(), value.clone());
                view.formats.insert(key.clone(), format.to_string());
            } else {
                view.missing.push(key.clone());
            }
        }
        if accepted.contains(TEXT) {
            view.alt.clone_from(&self.alt);
        }
        view
    }
}

impl View {
    pub fn to_fields(&self) -> Map<String, Value> {
        let mut out = Map::new();
        out.insert("data".into(), Value::Object(self.data.clone()));
        out.insert("type".into(), strings(&self.formats));
        out.insert("alt".into(), strings(&self.alt));
        out.insert("missing".into(), self.missing.clone().into());
        out
    }
}

fn strings(entries: &BTreeMap<String, String>) -> Value {
    Value::Object(entries.iter().map(|(k, v)| (k.clone(), v.clone().into())).collect())
}

fn annotations(
    field: Option<Value>,
    data: &Map<String, Value>,
) -> Result<BTreeMap<String, String>, MessageError> {
    let entries = match field {
        None => return Ok(BTreeMap::new()),
        Some(Value::Object(entries)) => entries,
        Some(_) => return Err(MessageError::Shape),
    };
    let mut out = BTreeMap::new();
    for (key, value) in entries {
        if !data.contains_key(&key) {
            return Err(MessageError::UnknownKey(key));
        }
        match value {
            Value::String(s) if !s.is_empty() => out.insert(key, s),
            _ => return Err(MessageError::Annotation(key)),
        };
    }
    Ok(out)
}
