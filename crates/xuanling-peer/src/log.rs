//! Hash-chained append-only log (contract C-02).
//!
//! `log.jsonl` holds one canonical JSON `Record` per line:
//! `hash = sha256(canonical({seq, prev, at, event}))`, `prev` of the first
//! record is 64 zeros. `head.json` anchors the last `{seq, hash}`.
//!
//! The log is the only source of truth; every view is replayed from it.
//! Corruption is reported, never repaired: writers refuse to append to a log
//! that does not verify, and nothing here truncates or deletes data. The one
//! tolerated inconsistency is `head_lag` (the log is exactly one record ahead
//! of `head.json`, the crash window between the log fsync and the head
//! rename); the next locked append rewrites the head.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::datadir::{DataDir, DirLock, sync_dir, write_atomic};
use crate::error::{ErrorCode, PeerError, Result};
use crate::schema::{Message, canonical_json, now_rfc3339};

/// `prev` of the first record: 64 zeros.
pub const GENESIS_PREV: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// Warning reported by `verify` when the log is one record ahead of the head.
pub const HEAD_LAG: &str = "head_lag";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    Delivered,
    Unreachable,
    Rejected,
}

/// One audited fact. Bodies only ever appear inside `Outgoing`/`Received`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Initialized {
        name: String,
    },
    PeerAdded {
        name: String,
        addr: String,
    },
    Outgoing {
        message: Message,
    },
    Delivery {
        id: String,
        to: String,
        status: DeliveryStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<ErrorCode>,
    },
    Received {
        message: Message,
    },
    RejectedInbound {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        code: ErrorCode,
        /// Frame size in bytes (the declared size when the frame was not read).
        size: u64,
        /// SHA-256 of the frame bytes; absent when the frame was not read.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
    },
    Read {
        id: String,
    },
    Acked {
        id: String,
    },
    Stopped {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Resumed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub seq: u64,
    pub prev: String,
    pub at: String,
    pub event: Event,
    pub hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Head {
    pub seq: u64,
    pub hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyReport {
    pub ok: bool,
    pub records: u64,
    pub head: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Result of a full scan: records plus the head comparison.
#[derive(Debug, Clone)]
struct Scan {
    records: Vec<Record>,
    warnings: Vec<String>,
}

impl Scan {
    fn last_hash(&self) -> &str {
        self.records
            .last()
            .map_or(GENESIS_PREV, |record| record.hash.as_str())
    }
}

#[derive(Debug, Clone)]
pub struct LogStore {
    dir: DataDir,
}

impl LogStore {
    pub fn open(dir: DataDir) -> Result<Self> {
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &DataDir {
        &self.dir
    }

    /// Lock the directory and append one event stamped with the current time.
    pub fn append(&self, event: Event) -> Result<Record> {
        self.append_at(event, &now_rfc3339())
    }

    /// Lock the directory and append one event with an explicit timestamp.
    pub fn append_at(&self, event: Event, at: &str) -> Result<Record> {
        let lock = self.dir.lock()?;
        self.append_locked(&lock, event, at)
    }

    /// Append while the caller already holds the directory lock.
    ///
    /// The whole log is verified first; a corrupt log is never appended to.
    pub fn append_locked(&self, _lock: &DirLock, event: Event, at: &str) -> Result<Record> {
        let scan = self.scan(true)?;
        let seq = scan.records.len() as u64 + 1;
        let prev = scan.last_hash().to_string();
        let hash = record_hash(seq, &prev, at, &event);
        let record = Record {
            seq,
            prev,
            at: at.to_string(),
            event,
            hash,
        };
        let mut line = record_line(&record);
        line.push('\n');

        let path = self.dir.log_path();
        let created = !path.exists();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|error| PeerError::storage("open log", &error))?;
        file.write_all(line.as_bytes())
            .map_err(|error| PeerError::storage("append log", &error))?;
        file.sync_data()
            .map_err(|error| PeerError::storage("sync log", &error))?;
        if created {
            sync_dir(self.dir.root())?;
        }
        self.write_head(&Head {
            seq: record.seq,
            hash: record.hash.clone(),
        })?;
        Ok(record)
    }

    /// Verify every line and the head anchor.
    ///
    /// Readers take the directory lock too, so a concurrent append can never
    /// be observed half-written or with a head that is ahead of the log.
    pub fn verify(&self) -> Result<VerifyReport> {
        let _lock = self.dir.lock()?;
        let scan = self.scan(true)?;
        Ok(VerifyReport {
            ok: true,
            records: scan.records.len() as u64,
            head: scan.last_hash().to_string(),
            warnings: scan.warnings,
        })
    }

    /// All records after a full verification (including the head anchor).
    pub fn records(&self) -> Result<Vec<Record>> {
        let _lock = self.dir.lock()?;
        Ok(self.scan(true)?.records)
    }

    /// Records read while the caller already holds the directory lock.
    pub fn records_locked(&self, _lock: &DirLock) -> Result<Vec<Record>> {
        Ok(self.scan(true)?.records)
    }

    /// The last record hash, or the genesis value for an empty log.
    pub fn head_hash(&self) -> Result<String> {
        let _lock = self.dir.lock()?;
        Ok(self.scan(true)?.last_hash().to_string())
    }

    fn write_head(&self, head: &Head) -> Result<()> {
        let value = serde_json::to_value(head).unwrap_or(Value::Null);
        let mut text = canonical_json(&value);
        text.push('\n');
        write_atomic(&self.dir.head_path(), text.as_bytes())
    }

    fn read_head(&self) -> Result<Head> {
        match std::fs::read_to_string(self.dir.head_path()) {
            Ok(text) => serde_json::from_str(&text).map_err(|_| corrupt("head_unreadable", 0)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Head {
                seq: 0,
                hash: GENESIS_PREV.to_string(),
            }),
            Err(error) => Err(PeerError::storage("read head", &error)),
        }
    }

    fn scan(&self, check_head: bool) -> Result<Scan> {
        // Callers hold the directory lock.
        let bytes = match std::fs::read(self.dir.log_path()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(PeerError::storage("read log", &error)),
        };
        let complete = match bytes.iter().rposition(|byte| *byte == b'\n') {
            Some(index) => index + 1,
            None => 0,
        };
        let complete_lines = bytes[..complete]
            .iter()
            .filter(|byte| **byte == b'\n')
            .count() as u64;
        if complete < bytes.len() {
            return Err(corrupt("torn_tail", complete_lines + 1));
        }

        let mut records = Vec::with_capacity(complete_lines as usize);
        let mut prev = GENESIS_PREV.to_string();
        for (index, raw) in bytes[..complete]
            .split(|byte| *byte == b'\n')
            .take(complete_lines as usize)
            .enumerate()
        {
            let expected = index as u64 + 1;
            let record = parse_line(raw).ok_or_else(|| corrupt("non_canonical", expected))?;
            if record.seq != expected {
                return Err(corrupt("seq_gap", expected));
            }
            if record.prev != prev {
                return Err(corrupt("prev_mismatch", expected));
            }
            if record.hash != record_hash(record.seq, &record.prev, &record.at, &record.event) {
                return Err(corrupt("hash_mismatch", expected));
            }
            prev = record.hash.clone();
            records.push(record);
        }

        let mut warnings = Vec::new();
        if check_head {
            let head = self.read_head()?;
            let count = records.len() as u64;
            let anchored = |seq: u64| -> &str {
                if seq == 0 {
                    GENESIS_PREV
                } else {
                    records[(seq - 1) as usize].hash.as_str()
                }
            };
            if head.seq > count {
                return Err(corrupt("truncated", head.seq));
            }
            if head.hash != anchored(head.seq) {
                return Err(corrupt("hash_mismatch", head.seq));
            }
            if head.seq + 1 == count {
                warnings.push(HEAD_LAG.to_string());
            } else if head.seq + 1 < count {
                return Err(corrupt("seq_gap", head.seq + 1));
            }
        }
        Ok(Scan { records, warnings })
    }
}

/// `sha256(canonical({seq, prev, at, event}))` as lowercase hex.
pub fn record_hash(seq: u64, prev: &str, at: &str, event: &Event) -> String {
    let preimage = json!({
        "seq": seq,
        "prev": prev,
        "at": at,
        "event": serde_json::to_value(event).unwrap_or(Value::Null),
    });
    sha256_hex(canonical_json(&preimage).as_bytes())
}

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest.iter() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn record_line(record: &Record) -> String {
    canonical_json(&serde_json::to_value(record).unwrap_or(Value::Null))
}

/// A line is valid only if it decodes to a `Record` whose canonical
/// re-encoding is byte-identical (catches whitespace, key order, dropped or
/// unknown fields).
fn parse_line(raw: &[u8]) -> Option<Record> {
    let text = std::str::from_utf8(raw).ok()?;
    let record: Record = serde_json::from_str(text).ok()?;
    (record_line(&record) == text).then_some(record)
}

fn corrupt(kind: &str, seq: u64) -> PeerError {
    PeerError::new(
        ErrorCode::LogCorrupt,
        format!("log failed verification: {kind} at seq {seq}"),
    )
    .with("kind", kind)
    .with("seq", seq)
}
