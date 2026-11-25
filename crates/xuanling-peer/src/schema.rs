//! Message schema `xuanling.peer.message/1` (contract C-01).
//!
//! Parsing never echoes input values into errors: an error names the offending
//! field and a fixed reason, so a hostile body or title can not leak into
//! diagnostics. The body is opaque text and is never parsed or rewritten.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::error::{ErrorCode, PeerError, Result};

/// Wire schema identifier of a version-1 message.
pub const MESSAGE_SCHEMA: &str = "xuanling.peer.message/1";

/// Longest accepted identity name, in bytes.
pub const MAX_NAME_LEN: usize = 64;
/// Longest accepted title, in characters.
pub const MAX_TITLE_CHARS: usize = 256;
/// Most references one message may carry.
pub const MAX_REFS: usize = 64;
/// Longest accepted reference, in characters.
pub const MAX_REF_CHARS: usize = 1024;

const FIELDS: [&str; 10] = [
    "schema",
    "id",
    "from",
    "to",
    "kind",
    "title",
    "body",
    "refs",
    "created_at",
    "in_reply_to",
];

/// What a message is for. Receiving any kind only stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Handoff,
    Note,
    Question,
    Status,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Handoff => "handoff",
            Self::Note => "note",
            Self::Question => "question",
            Self::Status => "status",
        }
    }

    /// Parse a wire/CLI spelling; unknown kinds are `INVALID_MESSAGE{field: kind}`.
    pub fn parse(text: &str) -> Result<Self> {
        match text {
            "handoff" => Ok(Self::Handoff),
            "note" => Ok(Self::Note),
            "question" => Ok(Self::Question),
            "status" => Ok(Self::Status),
            _ => Err(PeerError::invalid_message(
                "kind",
                "must be one of handoff, note, question, status",
            )),
        }
    }
}

/// One mailbox message. `body` is opaque.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub schema: String,
    pub id: String,
    pub from: String,
    pub to: String,
    pub kind: Kind,
    pub title: String,
    pub body: String,
    pub refs: Vec<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
}

/// Inputs for [`Message::new`].
#[derive(Debug, Clone, Default)]
pub struct Draft {
    pub from: String,
    pub to: String,
    pub kind: Option<Kind>,
    pub title: String,
    pub body: String,
    pub refs: Vec<String>,
    pub in_reply_to: Option<String>,
}

impl Message {
    /// Build a fresh message with a UUID v7 id and a UTC timestamp.
    pub fn new(draft: Draft) -> Result<Self> {
        let kind = draft
            .kind
            .ok_or_else(|| PeerError::invalid_message("kind", "is required"))?;
        let message = Self {
            schema: MESSAGE_SCHEMA.to_string(),
            id: Uuid::now_v7().to_string(),
            from: draft.from,
            to: draft.to,
            kind,
            title: draft.title,
            body: draft.body,
            refs: draft.refs,
            created_at: now_rfc3339(),
            in_reply_to: draft.in_reply_to,
        };
        message.validate()?;
        Ok(message)
    }

    /// Check every field constraint of C-01.
    pub fn validate(&self) -> Result<()> {
        if self.schema != MESSAGE_SCHEMA {
            return Err(unsupported_schema());
        }
        validate_message_id("id", &self.id)?;
        validate_name("from", &self.from)?;
        validate_name("to", &self.to)?;
        validate_title(&self.title)?;
        if self.refs.len() > MAX_REFS {
            return Err(PeerError::invalid_message("refs", "too many references"));
        }
        for reference in &self.refs {
            if reference.trim().is_empty() || reference.chars().count() > MAX_REF_CHARS {
                return Err(PeerError::invalid_message(
                    "refs",
                    "references must be non-empty and at most 1024 characters",
                ));
            }
        }
        validate_timestamp("created_at", &self.created_at)?;
        if let Some(parent) = &self.in_reply_to {
            validate_message_id("in_reply_to", parent)?;
        }
        Ok(())
    }

    /// Parse and validate one message from JSON text.
    pub fn from_json(text: &str) -> Result<Self> {
        let value: Value = serde_json::from_str(text).map_err(|error| {
            PeerError::invalid_message("$", "not a well-formed JSON document")
                .with("line", error.line())
                .with("column", error.column())
        })?;
        Self::from_value(value)
    }

    /// Validate a decoded JSON value field by field, without echoing values.
    pub fn from_value(value: Value) -> Result<Self> {
        let Value::Object(mut object) = value else {
            return Err(PeerError::invalid_message("$", "must be a JSON object"));
        };
        match object.get("schema") {
            None => return Err(PeerError::invalid_message("schema", "is required")),
            Some(Value::String(schema)) if schema == MESSAGE_SCHEMA => {}
            Some(_) => return Err(unsupported_schema()),
        }
        if let Some(key) = object.keys().find(|key| !FIELDS.contains(&key.as_str())) {
            return Err(PeerError::invalid_message(
                &printable_field(key),
                "unknown field",
            ));
        }
        let schema = take_string(&mut object, "schema")?;
        let id = take_string(&mut object, "id")?;
        let from = take_string(&mut object, "from")?;
        let to = take_string(&mut object, "to")?;
        let kind = Kind::parse(&take_string(&mut object, "kind")?)?;
        let title = take_string(&mut object, "title")?;
        let body = take_string(&mut object, "body")?;
        let refs = match object.remove("refs") {
            Some(Value::Array(items)) => items
                .into_iter()
                .map(|item| match item {
                    Value::String(text) => Ok(text),
                    _ => Err(PeerError::invalid_message(
                        "refs",
                        "must be an array of strings",
                    )),
                })
                .collect::<Result<Vec<_>>>()?,
            Some(_) => {
                return Err(PeerError::invalid_message(
                    "refs",
                    "must be an array of strings",
                ));
            }
            None => return Err(PeerError::invalid_message("refs", "is required")),
        };
        let created_at = take_string(&mut object, "created_at")?;
        let in_reply_to = match object.remove("in_reply_to") {
            None => None,
            Some(Value::String(text)) => Some(text),
            Some(_) => {
                return Err(PeerError::invalid_message(
                    "in_reply_to",
                    "must be a string when present",
                ));
            }
        };
        let message = Self {
            schema,
            id,
            from,
            to,
            kind,
            title,
            body,
            refs,
            created_at,
            in_reply_to,
        };
        message.validate()?;
        Ok(message)
    }

    /// Canonical JSON (sorted keys, compact) used for hashing and dedupe.
    pub fn to_canonical_json(&self) -> String {
        canonical_json(&self.to_value())
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Number of bytes of the canonical encoding (the size limits apply to this).
    pub fn canonical_len(&self) -> usize {
        self.to_canonical_json().len()
    }
}

/// Canonical JSON: compact, object keys sorted by byte order, standard escapes.
pub fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(object) => {
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_string(key, out);
                out.push(':');
                write_canonical(&object[key.as_str()], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        Value::String(text) => write_string(text, out),
        other => out.push_str(&other.to_string()),
    }
}

fn write_string(text: &str, out: &mut String) {
    out.push_str(&Value::String(text.to_string()).to_string());
}

/// Identity names: 1..=64 bytes of `[A-Za-z0-9._-]`.
pub fn validate_name(field: &str, name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(PeerError::invalid_message(field, "must not be empty"));
    }
    if name.len() > MAX_NAME_LEN
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(PeerError::invalid_message(
            field,
            "must be 1-64 characters of A-Z a-z 0-9 . _ -",
        ));
    }
    Ok(())
}

/// Message ids: lowercase hyphenated UUID version 7.
pub fn validate_message_id(field: &str, id: &str) -> Result<()> {
    match Uuid::parse_str(id) {
        Ok(uuid) if uuid.get_version_num() == 7 && uuid.to_string() == id => Ok(()),
        _ => Err(PeerError::invalid_message(
            field,
            "must be a lowercase hyphenated UUID v7",
        )),
    }
}

fn validate_title(title: &str) -> Result<()> {
    if title.trim().is_empty() {
        return Err(PeerError::invalid_message("title", "must not be empty"));
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(PeerError::invalid_message(
            "title",
            "must be at most 256 characters",
        ));
    }
    Ok(())
}

fn validate_timestamp(field: &str, text: &str) -> Result<()> {
    match OffsetDateTime::parse(text, &Rfc3339) {
        Ok(at) if at.offset().is_utc() && text.ends_with('Z') => Ok(()),
        _ => Err(PeerError::invalid_message(
            field,
            "must be an RFC 3339 UTC timestamp ending in Z",
        )),
    }
}

/// Current UTC time as RFC 3339 with millisecond precision.
pub fn now_rfc3339() -> String {
    format_rfc3339(OffsetDateTime::now_utc())
}

pub fn format_rfc3339(at: OffsetDateTime) -> String {
    let at = at
        .replace_nanosecond(u32::from(at.millisecond()) * 1_000_000)
        .unwrap_or(at)
        .to_offset(time::UtcOffset::UTC);
    at.format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

fn take_string(object: &mut Map<String, Value>, field: &str) -> Result<String> {
    match object.remove(field) {
        Some(Value::String(text)) => Ok(text),
        Some(_) => Err(PeerError::invalid_message(field, "must be a string")),
        None => Err(PeerError::invalid_message(field, "is required")),
    }
}

fn unsupported_schema() -> PeerError {
    PeerError::new(
        ErrorCode::UnsupportedSchema,
        format!("only schema `{MESSAGE_SCHEMA}` is supported"),
    )
    .with("supported", MESSAGE_SCHEMA)
}

/// Field names are echoed only when they look like identifiers.
fn printable_field(key: &str) -> String {
    let identifier = !key.is_empty()
        && key.len() <= 32
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    if identifier {
        key.to_string()
    } else {
        "<non-identifier>".to_string()
    }
}
