//! Length-prefixed JSON frames between `send` and `serve`.
//!
//! A frame is a 4-byte big-endian length followed by that many bytes of JSON.
//! The receiver checks the declared length against its limit before it
//! allocates anything. Requests are `{"type":"deliver","message":{...}}`;
//! replies carry a status and, for rejections, a typed code. Replies never
//! carry message content.

use std::io::{self, Read};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::{ErrorCode, PeerError, Result};
use crate::hook::is_hidden;
use crate::schema::{Message, canonical_json, validate_message_id, validate_name};

pub const REQUEST_TYPE: &str = "deliver";
/// Bytes allowed on top of `max_message_bytes` for the request envelope.
pub const FRAME_OVERHEAD: usize = 4096;
/// Largest reply a sender accepts.
pub const MAX_REPLY_BYTES: usize = 64 * 1024;

const REMOTE_DETAIL_KEYS: [&str; 14] = [
    "limit",
    "actual",
    "retry_after_secs",
    "window_secs",
    "capacity",
    "field",
    "since",
    "reason",
    "peer",
    "to",
    "kind",
    "seq",
    "supported",
    "timeout_ms",
];

/// Largest frame a receiver reads for a given message limit.
pub fn frame_limit(max_message_bytes: usize) -> usize {
    max_message_bytes.saturating_add(FRAME_OVERHEAD)
}

pub fn encode_frame(payload: &[u8]) -> Result<Vec<u8>> {
    let len = u32::try_from(payload.len()).map_err(|_| {
        PeerError::new(ErrorCode::MessageTooLarge, "frame exceeds 4 GiB")
            .with("actual", payload.len() as u64)
    })?;
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(payload);
    Ok(frame)
}

pub fn encode_request(message: &Message) -> Result<Vec<u8>> {
    let payload = canonical_json(&json!({
        "type": REQUEST_TYPE,
        "message": message.to_value(),
    }));
    encode_frame(payload.as_bytes())
}

/// Decode and validate a request payload (the bytes after the header).
pub fn decode_request(payload: &[u8]) -> Result<Message> {
    let text = std::str::from_utf8(payload)
        .map_err(|_| PeerError::invalid_message("$", "frame is not UTF-8"))?;
    let value: Value = serde_json::from_str(text)
        .map_err(|_| PeerError::invalid_message("$", "frame is not a JSON document"))?;
    let Value::Object(mut object) = value else {
        return Err(PeerError::invalid_message(
            "$",
            "frame must be a JSON object",
        ));
    };
    if object.get("type").and_then(Value::as_str) != Some(REQUEST_TYPE) {
        return Err(PeerError::invalid_message("type", "must be `deliver`"));
    }
    if object.len() != 2 {
        return Err(PeerError::invalid_message("$", "unknown frame field"));
    }
    let message = object
        .remove("message")
        .ok_or_else(|| PeerError::invalid_message("message", "is required"))?;
    Message::from_value(message)
}

/// Sender id and name of a rejected frame, kept only when they are valid.
pub fn peek_identity(payload: &[u8]) -> (Option<String>, Option<String>) {
    let Ok(value) = serde_json::from_slice::<Value>(payload) else {
        return (None, None);
    };
    let message = value.get("message");
    let field = |name: &str| {
        message
            .and_then(|message| message.get(name))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let id = field("id").filter(|id| validate_message_id("id", id).is_ok());
    let from = field("from").filter(|from| validate_name("from", from).is_ok());
    (id, from)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyStatus {
    Accepted,
    DuplicateOk,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    pub status: ReplyStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub details: Map<String, Value>,
}

impl Reply {
    pub fn accepted() -> Self {
        Self {
            status: ReplyStatus::Accepted,
            code: None,
            message: None,
            details: Map::new(),
        }
    }

    pub fn duplicate() -> Self {
        Self {
            status: ReplyStatus::DuplicateOk,
            code: Some(ErrorCode::DuplicateOk),
            message: Some("message was already received".to_string()),
            details: Map::new(),
        }
    }

    pub fn rejected(error: &PeerError) -> Self {
        Self {
            status: ReplyStatus::Rejected,
            code: Some(error.code),
            message: Some(error.message.clone()),
            details: error.details.clone(),
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        let value = serde_json::to_value(self).unwrap_or(Value::Null);
        encode_frame(canonical_json(&value).as_bytes())
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        let reply: Self = serde_json::from_slice(payload)
            .map_err(|_| protocol_error("peer sent an unreadable reply"))?;
        if reply.status == ReplyStatus::Rejected && reply.code.is_none() {
            return Err(protocol_error("peer rejected the message without a code"));
        }
        Ok(reply)
    }

    /// The local error for a rejection, with peer-supplied text sanitized.
    pub fn into_error(self, peer: &str) -> PeerError {
        let code = self.code.unwrap_or(ErrorCode::ProtocolError);
        let text = self.message.as_deref().map(|text| clean(text, 200));
        let mut error = PeerError::new(
            code,
            match text {
                Some(text) => format!("peer `{peer}` rejected the message: {text}"),
                None => format!("peer `{peer}` rejected the message"),
            },
        );
        for key in REMOTE_DETAIL_KEYS {
            match self.details.get(key) {
                Some(Value::String(text)) => error = error.with(key, clean(text, 200)),
                Some(value @ (Value::Number(_) | Value::Bool(_))) => {
                    error = error.with(key, value.clone());
                }
                _ => {}
            }
        }
        error.with("peer", peer).with("remote", true)
    }
}

#[derive(Debug)]
pub enum FrameError {
    Io(io::Error),
    TooLarge { declared: u64, limit: usize },
}

pub fn read_header(reader: &mut impl Read) -> io::Result<u32> {
    let mut header = [0u8; 4];
    reader.read_exact(&mut header)?;
    Ok(u32::from_be_bytes(header))
}

/// Read exactly `len` bytes; callers check `len` against their limit first.
pub fn read_payload(reader: &mut impl Read, len: usize) -> io::Result<Vec<u8>> {
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    Ok(payload)
}

pub fn read_frame(
    reader: &mut impl Read,
    limit: usize,
) -> std::result::Result<Vec<u8>, FrameError> {
    let declared = read_header(reader).map_err(FrameError::Io)?;
    if declared as usize > limit {
        return Err(FrameError::TooLarge {
            declared: u64::from(declared),
            limit,
        });
    }
    read_payload(reader, declared as usize).map_err(FrameError::Io)
}

fn protocol_error(message: &str) -> PeerError {
    PeerError::new(ErrorCode::ProtocolError, message)
}

fn clean(text: &str, max: usize) -> String {
    let spaced: String = text
        .chars()
        .map(|c| if is_hidden(c) { ' ' } else { c })
        .collect();
    let collapsed = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{Draft, Kind};

    fn message(body: &str) -> Message {
        Message::new(Draft {
            from: "alice".into(),
            to: "bob".into(),
            kind: Some(Kind::Note),
            title: "t".into(),
            body: body.into(),
            refs: vec![],
            in_reply_to: None,
        })
        .expect("message")
    }

    #[test]
    fn wire_request_roundtrip() {
        let original = message("hello\n{\"x\":1}");
        let frame = encode_request(&original).expect("encode");
        let mut reader = frame.as_slice();
        let payload = read_frame(&mut reader, 1 << 20).expect("frame");
        assert_eq!(decode_request(&payload).expect("decode"), original);
    }

    #[test]
    fn wire_rejects_extra_fields_and_types() {
        let message = message("x");
        for value in [
            json!({"type": "deliver", "message": message.to_value(), "exec": "x"}),
            json!({"type": "exec", "message": message.to_value()}),
            json!([1, 2]),
        ] {
            let error = decode_request(value.to_string().as_bytes()).expect_err("rejected");
            assert_eq!(error.code, ErrorCode::InvalidMessage);
        }
    }

    #[test]
    fn wire_header_limit_checked_before_read() {
        let mut reader: &[u8] = &u32::MAX.to_be_bytes();
        match read_frame(&mut reader, 1024) {
            Err(FrameError::TooLarge { declared, limit }) => {
                assert_eq!(declared, u64::from(u32::MAX));
                assert_eq!(limit, 1024);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn wire_reply_sanitizes_remote_text() {
        let reply = Reply {
            status: ReplyStatus::Rejected,
            code: Some(ErrorCode::RateLimited),
            message: Some("slow\ndown\u{1b}[31m".into()),
            details: json!({"retry_after_secs": 3, "body": "leak", "reason": "a\nb"})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        };
        let frame = reply.encode().expect("encode");
        let decoded = Reply::decode(&frame[4..]).expect("decode");
        let error = decoded.into_error("bob");
        assert_eq!(error.code, ErrorCode::RateLimited);
        assert!(!error.message.contains('\n') && !error.message.contains('\u{1b}'));
        assert_eq!(error.details["retry_after_secs"], 3);
        assert_eq!(error.details["reason"], "a b");
        assert!(!error.details.contains_key("body"));
        assert_eq!(error.details["remote"], true);
    }
}
