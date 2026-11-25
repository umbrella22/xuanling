//! xuanling-peer: a loopback mailbox that lets attended agents exchange
//! questions, notes, status and handoff documents.
//!
//! Every inbound message is untrusted data. Receiving, listing, reading or
//! displaying a message only appends to the local hash-chained log and writes
//! output; nothing here ever executes message content.

pub mod config;
pub mod control;
pub mod daemon;
pub mod datadir;
pub mod error;
pub mod hook;
pub mod limits;
pub mod log;
pub mod mailbox;
pub mod mcp;
pub mod notify;
pub mod schema;
pub mod transport;
pub mod wire;

pub use error::{ErrorCode, PeerError};
