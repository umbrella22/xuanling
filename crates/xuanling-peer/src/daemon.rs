//! `serve`: receive frames on a loopback address (contracts C-03, C-04, C-05).
//!
//! Receiving only ever appends a `received` or `rejected_inbound` record and
//! answers with a typed reply. Message content is never interpreted, and no
//! process is created here. The stop switch is re-read for every frame and
//! again under the directory lock; while stopped nothing is persisted.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use time::OffsetDateTime;
use tokio::sync::Semaphore;

use crate::config::{Limits, require_loopback};
use crate::control::{self, stopped_error};
use crate::datadir::DirLock;
use crate::error::{ErrorCode, PeerError, Result};
use crate::limits::{check_inbound, too_large};
use crate::log::{Event, sha256_hex};
use crate::mailbox::{Mailbox, View};
use crate::schema::{Message, format_rfc3339, now_rfc3339};
use crate::transport::{IO_TIMEOUT, LoopbackTrust, PeerAuth};
use crate::wire::{self, Reply};

/// Connections handled at the same time; further ones wait to be accepted.
pub const MAX_CONNECTIONS: usize = 16;
const DRAIN_LIMIT: usize = 1 << 20;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Called after a message is durably received (sender, kind and title only
/// are used by the optional notification).
pub type ReceivedHook = Arc<dyn Fn(&Message) + Send + Sync>;

pub struct Daemon {
    mailbox: Mailbox,
    auth: Arc<dyn PeerAuth>,
    on_received: Option<ReceivedHook>,
}

impl Daemon {
    pub fn new(mailbox: Mailbox) -> Self {
        Self {
            mailbox,
            auth: Arc::new(LoopbackTrust),
            on_received: None,
        }
    }

    pub fn with_auth(mut self, auth: Arc<dyn PeerAuth>) -> Self {
        self.auth = auth;
        self
    }

    pub fn on_received(mut self, hook: ReceivedHook) -> Self {
        self.on_received = Some(hook);
        self
    }

    pub fn name(&self) -> &str {
        self.mailbox.name()
    }

    /// Handle one connection: one frame in, one reply out.
    pub fn handle_connection(&self, mut stream: TcpStream, remote: SocketAddr) {
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        let Some((reply, unread)) = self.respond(&mut stream, remote) else {
            return;
        };
        if let Ok(frame) = reply.encode() {
            let _ = stream.write_all(&frame);
            let _ = stream.flush();
        }
        eprintln!(
            "{}",
            json!({"event": "frame", "status": reply.status, "code": reply.code})
        );
        let _ = stream.shutdown(Shutdown::Write);
        if unread {
            drain(&mut stream);
        }
    }

    /// The reply and whether the payload was left unread.
    fn respond(&self, stream: &mut TcpStream, remote: SocketAddr) -> Option<(Reply, bool)> {
        let declared = wire::read_header(stream).ok()? as usize;
        if let Some(reply) = self.stopped_reply() {
            return Some((reply, true));
        }
        let limits = match self.mailbox.limits() {
            Ok(limits) => limits,
            Err(error) => return Some((Reply::rejected(&error), true)),
        };
        let limit = wire::frame_limit(limits.max_message_bytes);
        if declared > limit {
            let reply = self.reject(
                None,
                too_large(limit, declared),
                (None, None),
                declared as u64,
                None,
            );
            return Some((reply, true));
        }
        if declared == 0 {
            let error = PeerError::invalid_message("$", "empty frame");
            let reply = self.reject(None, error, (None, None), 0, Some(sha256_hex(&[])));
            return Some((reply, false));
        }
        let payload = wire::read_payload(stream, declared).ok()?;
        Some((self.handle_frame(remote, &payload, &limits), false))
    }

    /// Decide one complete frame payload.
    pub fn handle_frame(&self, remote: SocketAddr, payload: &[u8], limits: &Limits) -> Reply {
        let size = payload.len() as u64;
        let sha = Some(sha256_hex(payload));
        let message = match wire::decode_request(payload) {
            Ok(message) => message,
            Err(error) => {
                return self.reject(None, error, wire::peek_identity(payload), size, sha);
            }
        };
        let who = (Some(message.id.clone()), Some(message.from.clone()));
        let len = message.canonical_len();
        if len > limits.max_message_bytes {
            return self.reject(
                None,
                too_large(limits.max_message_bytes, len),
                who,
                size,
                sha,
            );
        }
        if message.to != self.mailbox.name() {
            let error = PeerError::new(
                ErrorCode::WrongRecipient,
                "message is addressed to a different mailbox",
            )
            .with("to", message.to.clone());
            return self.reject(None, error, who, size, sha);
        }
        let peers = match self.mailbox.peers() {
            Ok(peers) => peers,
            Err(error) => return self.reject(None, error, who, size, sha),
        };
        if let Err(error) = self.auth.authorize(remote, &message.from, &peers) {
            return self.reject(None, error, who, size, sha);
        }

        let lock = match self.mailbox.dir().lock() {
            Ok(lock) => lock,
            Err(error) => return Reply::rejected(&error),
        };
        if let Some(reply) = self.stopped_reply() {
            return reply;
        }
        let records = match self.mailbox.log().records_locked(&lock) {
            Ok(records) => records,
            Err(error) => return Reply::rejected(&error),
        };
        let view = View::from_records(&records);
        if let Some(existing) = view.incoming(&message.id) {
            if existing.message == message {
                return Reply::duplicate();
            }
            let error = PeerError::new(
                ErrorCode::IdConflict,
                "a different message with this id was already received",
            );
            return self.reject(Some(&lock), error, who, size, sha);
        }
        let now = OffsetDateTime::now_utc();
        if let Err(error) = check_inbound(&view, &message.from, limits, now) {
            return self.reject(Some(&lock), error, who, size, sha);
        }
        let event = Event::Received {
            message: message.clone(),
        };
        match self
            .mailbox
            .log()
            .append_locked(&lock, event, &format_rfc3339(now))
        {
            Ok(_) => {
                drop(lock);
                if let Some(hook) = &self.on_received {
                    hook(&message);
                }
                Reply::accepted()
            }
            Err(error) => Reply::rejected(&error),
        }
    }

    fn stopped_reply(&self) -> Option<Reply> {
        match control::state(self.mailbox.dir()) {
            Ok(Some(state)) => Some(Reply::rejected(&stopped_error(&state))),
            Ok(None) => None,
            Err(error) => Some(Reply::rejected(&error)),
        }
    }

    /// Reply with `error` and record the rejection's metadata (never the body).
    /// Nothing is recorded while stopped; recording is best effort.
    fn reject(
        &self,
        lock: Option<&DirLock>,
        error: PeerError,
        (id, from): (Option<String>, Option<String>),
        size: u64,
        sha256: Option<String>,
    ) -> Reply {
        if let Some(reply) = self.stopped_reply() {
            return reply;
        }
        let event = Event::RejectedInbound {
            id,
            from,
            code: error.code,
            size,
            sha256,
        };
        let log = self.mailbox.log();
        let at = now_rfc3339();
        let _ = match lock {
            Some(lock) => log.append_locked(lock, event, &at),
            None => log.append_at(event, &at),
        };
        Reply::rejected(&error)
    }
}

/// Bind a loopback listener (`NOT_LOOPBACK` for anything else).
pub fn bind(listen: &str) -> Result<TcpListener> {
    let addr = require_loopback(listen)?;
    TcpListener::bind(addr).map_err(|error| {
        PeerError::invalid_argument(format!("cannot listen on {addr}: {error}"))
            .with("addr", addr.to_string())
    })
}

/// Accept connections until the future is dropped.
pub async fn run(daemon: Arc<Daemon>, listener: TcpListener) -> Result<()> {
    listener
        .set_nonblocking(true)
        .map_err(|error| PeerError::storage("configure listener", &error))?;
    let listener = tokio::net::TcpListener::from_std(listener)
        .map_err(|error| PeerError::storage("register listener", &error))?;
    let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let Ok(permit) = permits.clone().acquire_owned().await else {
            return Ok(());
        };
        let (stream, remote) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                eprintln!(
                    "{}",
                    json!({"event": "accept_error", "error": error.to_string()})
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let daemon = daemon.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if let Ok(stream) = stream.into_std()
                && stream.set_nonblocking(false).is_ok()
            {
                daemon.handle_connection(stream, remote);
            }
        });
    }
}

/// Read and discard what the peer still sends, so closing does not reset the
/// connection before the reply is read. Bounded in bytes and time.
fn drain(stream: &mut TcpStream) {
    let _ = stream.set_read_timeout(Some(DRAIN_TIMEOUT));
    let mut buffer = [0u8; 8192];
    let mut total = 0;
    while total < DRAIN_LIMIT {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => total += read,
        }
    }
}
