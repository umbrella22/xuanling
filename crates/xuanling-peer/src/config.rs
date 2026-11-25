//! Configuration, identity and peer registry files of one data directory.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::datadir::{DataDir, write_atomic};
use crate::error::{ErrorCode, PeerError, Result};
use crate::schema::validate_name;

pub const CONFIG_SCHEMA: &str = "xuanling.peer.config/1";
pub const IDENTITY_SCHEMA: &str = "xuanling.peer.identity/1";
pub const PEERS_SCHEMA: &str = "xuanling.peer.peers/1";
/// Upper bound for `max_message_bytes`, whatever `config.json` says.
pub const MAX_MESSAGE_BYTES_CEILING: usize = 16 * 1024 * 1024;
/// Upper bound for the rate window (one week).
pub const MAX_WINDOW_SECS: u64 = 7 * 24 * 60 * 60;

fn config_schema() -> String {
    CONFIG_SCHEMA.to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimit {
    pub count: u32,
    pub window_secs: u64,
}

/// `config.json`; every field is optional and defaults to the M1 limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    #[serde(default = "config_schema")]
    pub schema: String,
    pub max_message_bytes: usize,
    pub rate_per_sender: RateLimit,
    /// Received messages that are not yet acknowledged.
    pub inbox_capacity: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            schema: config_schema(),
            max_message_bytes: 65_536,
            rate_per_sender: RateLimit {
                count: 30,
                window_secs: 60,
            },
            inbox_capacity: 1000,
        }
    }
}

impl Limits {
    /// Load `config.json`, or the defaults when it is absent.
    pub fn load(dir: &DataDir) -> Result<Self> {
        let limits: Self = read_json(&dir.config_path(), "config.json")?.unwrap_or_default();
        limits.validate()?;
        Ok(limits)
    }

    pub fn save(&self, dir: &DataDir) -> Result<()> {
        self.validate()?;
        write_json(&dir.config_path(), self)
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema != CONFIG_SCHEMA {
            return Err(PeerError::new(
                ErrorCode::UnsupportedSchema,
                "config.json has an unsupported schema",
            )
            .with("supported", CONFIG_SCHEMA));
        }
        if self.max_message_bytes == 0 || self.max_message_bytes > MAX_MESSAGE_BYTES_CEILING {
            return Err(invalid_config("max_message_bytes"));
        }
        if self.rate_per_sender.count == 0
            || self.rate_per_sender.window_secs == 0
            || self.rate_per_sender.window_secs > MAX_WINDOW_SECS
        {
            return Err(invalid_config("rate_per_sender"));
        }
        if self.inbox_capacity == 0 {
            return Err(invalid_config("inbox_capacity"));
        }
        Ok(())
    }
}

/// `identity.json`: the name this mailbox sends as and accepts mail for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub schema: String,
    pub name: String,
}

impl Identity {
    pub fn new(name: &str) -> Result<Self> {
        check_name("name", name)?;
        Ok(Self {
            schema: IDENTITY_SCHEMA.to_string(),
            name: name.to_string(),
        })
    }

    pub fn load(dir: &DataDir) -> Result<Self> {
        let identity: Self =
            read_json(&dir.identity_path(), "identity.json")?.ok_or_else(|| {
                PeerError::new(
                    ErrorCode::NotInitialized,
                    "data directory is not initialized; run `xuanling-peer init`",
                )
            })?;
        if identity.schema != IDENTITY_SCHEMA {
            return Err(PeerError::new(
                ErrorCode::UnsupportedSchema,
                "identity.json has an unsupported schema",
            ));
        }
        check_name("name", &identity.name)?;
        Ok(identity)
    }
}

/// `peers.json`: registered peer names and their loopback addresses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Peers {
    pub schema: String,
    pub peers: BTreeMap<String, String>,
}

impl Default for Peers {
    fn default() -> Self {
        Self {
            schema: PEERS_SCHEMA.to_string(),
            peers: BTreeMap::new(),
        }
    }
}

impl Peers {
    pub fn load(dir: &DataDir) -> Result<Self> {
        let peers: Self = read_json(&dir.peers_path(), "peers.json")?.unwrap_or_default();
        if peers.schema != PEERS_SCHEMA {
            return Err(PeerError::new(
                ErrorCode::UnsupportedSchema,
                "peers.json has an unsupported schema",
            ));
        }
        Ok(peers)
    }

    pub fn save(&self, dir: &DataDir) -> Result<()> {
        write_json(&dir.peers_path(), self)
    }

    /// Register or replace a peer; the address must be loopback in M1.
    pub fn insert(&mut self, name: &str, addr: &str) -> Result<SocketAddr> {
        check_name("name", name)?;
        let addr = require_loopback(addr)?;
        self.peers.insert(name.to_string(), addr.to_string());
        Ok(addr)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.peers.contains_key(name)
    }

    /// Address of a registered peer (`UNKNOWN_PEER` otherwise).
    pub fn resolve(&self, name: &str) -> Result<SocketAddr> {
        check_name("to", name)?;
        let addr = self.peers.get(name).ok_or_else(|| {
            PeerError::new(
                ErrorCode::UnknownPeer,
                format!("peer `{name}` is not registered; run `xuanling-peer peers add`"),
            )
            .with("peer", name)
        })?;
        require_loopback(addr)
    }
}

/// Parse `IP:port` and require a loopback IP (no name resolution).
pub fn require_loopback(addr: &str) -> Result<SocketAddr> {
    let parsed: SocketAddr = addr.parse().map_err(|_| {
        PeerError::invalid_argument("address must be IP:port, e.g. 127.0.0.1:47811")
            .with("field", "addr")
    })?;
    check_loopback(parsed)
}

pub fn check_loopback(addr: SocketAddr) -> Result<SocketAddr> {
    if addr.ip().is_loopback() {
        Ok(addr)
    } else {
        Err(PeerError::new(
            ErrorCode::NotLoopback,
            "M1 only uses loopback addresses (127.0.0.0/8 or ::1)",
        )
        .with("addr", addr.to_string()))
    }
}

fn check_name(field: &str, name: &str) -> Result<()> {
    validate_name(field, name).map_err(|_| {
        PeerError::invalid_argument(format!(
            "`{field}` must be 1-64 characters of A-Z a-z 0-9 . _ -"
        ))
        .with("field", field)
    })
}

fn invalid_config(field: &str) -> PeerError {
    PeerError::invalid_argument(format!("config.json field `{field}` is out of range"))
        .with("field", field)
}

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path, label: &str) -> Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|_| {
            PeerError::invalid_argument(format!("{label} is not valid")).with("file", label)
        }),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(PeerError::storage(&format!("read {label}"), &error)),
    }
}

pub(crate) fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut text = serde_json::to_string_pretty(value)
        .map_err(|error| PeerError::new(ErrorCode::StorageError, error.to_string()))?;
    text.push('\n');
    write_atomic(path, text.as_bytes())
}
