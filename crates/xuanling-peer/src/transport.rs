//! Loopback transport, sender flow and the M2 seams (contracts C-05, C-11).
//!
//! `Transport` delivers one frame and returns the peer's `Reply`; `PeerAuth`
//! decides whether a sender is acceptable. M1 ships `LoopbackTransport` and
//! `LoopbackTrust` (loopback address and a registered name); M2 replaces them
//! with authenticated implementations without touching the daemon or `send`.

use std::io::Write;
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::time::Duration;

use serde::Serialize;

use crate::config::{Peers, check_loopback};
use crate::control;
use crate::error::{ErrorCode, PeerError, Result};
use crate::log::{DeliveryStatus, Event};
use crate::mailbox::Mailbox;
use crate::schema::{Draft, Message, validate_message_id};
use crate::wire::{self, FrameError, MAX_REPLY_BYTES, Reply, ReplyStatus};

/// Connect, read and write timeout of one delivery.
pub const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Deliver one encoded frame to a peer address.
pub trait Transport: Send + Sync {
    fn deliver(&self, addr: SocketAddr, frame: &[u8]) -> Result<Reply>;
}

/// Decide whether a frame from `remote` claiming to be `from` is acceptable.
pub trait PeerAuth: Send + Sync {
    fn authorize(&self, remote: SocketAddr, from: &str, peers: &Peers) -> Result<()>;
}

/// M1 trust: the connection is loopback and the sender name is registered.
/// Any local process can claim a registered name; M2 adds signatures.
#[derive(Debug, Clone, Copy, Default)]
pub struct LoopbackTrust;

impl PeerAuth for LoopbackTrust {
    fn authorize(&self, remote: SocketAddr, from: &str, peers: &Peers) -> Result<()> {
        check_loopback(remote)?;
        if peers.contains(from) {
            Ok(())
        } else {
            Err(
                PeerError::new(ErrorCode::UnknownPeer, "sender is not a registered peer")
                    .with("peer", from),
            )
        }
    }
}

/// Plain TCP to a loopback address, one frame per connection.
#[derive(Debug, Clone, Copy)]
pub struct LoopbackTransport {
    pub timeout: Duration,
}

impl Default for LoopbackTransport {
    fn default() -> Self {
        Self {
            timeout: IO_TIMEOUT,
        }
    }
}

impl Transport for LoopbackTransport {
    fn deliver(&self, addr: SocketAddr, frame: &[u8]) -> Result<Reply> {
        check_loopback(addr)?;
        let mut stream = TcpStream::connect_timeout(&addr, self.timeout)
            .map_err(|error| io_error(addr, &error))?;
        let _ = stream.set_nodelay(true);
        stream
            .set_read_timeout(Some(self.timeout))
            .and_then(|()| stream.set_write_timeout(Some(self.timeout)))
            .map_err(|error| io_error(addr, &error))?;
        let written = stream.write_all(frame).and_then(|()| stream.flush());
        let _ = stream.shutdown(Shutdown::Write);
        match wire::read_frame(&mut stream, MAX_REPLY_BYTES) {
            Ok(payload) => Reply::decode(&payload),
            Err(FrameError::TooLarge { .. }) => Err(PeerError::new(
                ErrorCode::ProtocolError,
                "peer reply exceeds the reply limit",
            )),
            Err(FrameError::Io(error)) => {
                Err(io_error(addr, written.as_ref().err().unwrap_or(&error)))
            }
        }
    }
}

/// What `send` reports on success.
#[derive(Debug, Clone, Serialize)]
pub struct SendOutcome {
    pub id: String,
    pub to: String,
    /// `delivered`, or `duplicate_ok` when the peer already had this id.
    pub status: &'static str,
    pub retry: bool,
}

/// Stop check, recipient lookup, validation, `outgoing`, delivery, `delivery`.
pub fn send(mailbox: &Mailbox, draft: Draft, transport: &dyn Transport) -> Result<SendOutcome> {
    control::ensure_running(mailbox.dir())?;
    let addr = mailbox.peers()?.resolve(&draft.to)?;
    let message = mailbox.compose(draft)?;
    mailbox.log().append(Event::Outgoing {
        message: message.clone(),
    })?;
    deliver(mailbox, &message, addr, transport, false)
}

/// Deliver an already logged outgoing message again (same id).
pub fn retry(mailbox: &Mailbox, id: &str, transport: &dyn Transport) -> Result<SendOutcome> {
    validate_message_id("id", id).map_err(|_| {
        PeerError::invalid_argument("id must be a lowercase hyphenated UUID v7").with("field", "id")
    })?;
    control::ensure_running(mailbox.dir())?;
    let message = mailbox
        .view()?
        .outgoing(id)
        .map(|entry| entry.message.clone())
        .ok_or_else(|| {
            PeerError::new(ErrorCode::NotFound, "no such outgoing message").with("id", id)
        })?;
    let addr = mailbox.peers()?.resolve(&message.to)?;
    deliver(mailbox, &message, addr, transport, true)
}

fn deliver(
    mailbox: &Mailbox,
    message: &Message,
    addr: SocketAddr,
    transport: &dyn Transport,
    retry: bool,
) -> Result<SendOutcome> {
    let result = wire::encode_request(message).and_then(|frame| transport.deliver(addr, &frame));
    let (status, code, outcome) = match result {
        Ok(reply) => match reply.status {
            ReplyStatus::Accepted => (DeliveryStatus::Delivered, None, Ok("delivered")),
            ReplyStatus::DuplicateOk => (
                DeliveryStatus::Delivered,
                Some(ErrorCode::DuplicateOk),
                Ok("duplicate_ok"),
            ),
            ReplyStatus::Rejected => {
                let error = reply.into_error(&message.to);
                (DeliveryStatus::Rejected, Some(error.code), Err(error))
            }
        },
        Err(error)
            if matches!(
                error.code,
                ErrorCode::PeerUnreachable | ErrorCode::Timeout | ErrorCode::NotLoopback
            ) =>
        {
            (DeliveryStatus::Unreachable, Some(error.code), Err(error))
        }
        Err(error) => (DeliveryStatus::Rejected, Some(error.code), Err(error)),
    };
    let logged = mailbox.log().append(Event::Delivery {
        id: message.id.clone(),
        to: message.to.clone(),
        status,
        code,
    });
    match outcome {
        Ok(status) => {
            logged?;
            Ok(SendOutcome {
                id: message.id.clone(),
                to: message.to.clone(),
                status,
                retry,
            })
        }
        Err(error) => Err(error.with("id", message.id.clone())),
    }
}

fn io_error(addr: SocketAddr, error: &std::io::Error) -> PeerError {
    use std::io::ErrorKind;
    let (code, what) = match error.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => {
            (ErrorCode::Timeout, "did not answer in time")
        }
        _ => (ErrorCode::PeerUnreachable, "is unreachable"),
    };
    PeerError::new(code, format!("peer at {addr} {what}: {error}")).with("addr", addr.to_string())
}
