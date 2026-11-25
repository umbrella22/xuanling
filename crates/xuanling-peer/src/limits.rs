//! Size, per-sender rate and inbox capacity limits (contract C-03).
//!
//! Pure functions over the replayed log view. The caller supplies `now`, so
//! the rate window is computed from durable `received` records (it survives
//! restarts) and tests never depend on the wall clock.

use time::{Duration, OffsetDateTime};

use crate::config::Limits;
use crate::error::{ErrorCode, PeerError, Result};
use crate::mailbox::View;

/// `MESSAGE_TOO_LARGE{limit, actual}` when `actual` exceeds the limit.
pub fn check_size(actual: usize, limits: &Limits) -> Result<()> {
    if actual > limits.max_message_bytes {
        Err(too_large(limits.max_message_bytes, actual))
    } else {
        Ok(())
    }
}

pub fn too_large(limit: usize, actual: usize) -> PeerError {
    PeerError::new(
        ErrorCode::MessageTooLarge,
        format!("message is {actual} bytes; the limit is {limit}"),
    )
    .with("limit", limit as u64)
    .with("actual", actual as u64)
}

/// Rate window for `from`, then inbox capacity.
pub fn check_inbound(view: &View, from: &str, limits: &Limits, now: OffsetDateTime) -> Result<()> {
    let rate = limits.rate_per_sender;
    let window = Duration::seconds(rate.window_secs as i64);
    let start = now - window;
    let recent: Vec<OffsetDateTime> = view
        .received_times_from(from)
        .filter(|at| *at > start)
        .collect();
    if recent.len() >= rate.count as usize {
        let oldest = recent.iter().min().copied().unwrap_or(now);
        let wait = ((oldest + window) - now).as_seconds_f64().ceil().max(1.0) as u64;
        return Err(PeerError::new(
            ErrorCode::RateLimited,
            format!(
                "sender `{from}` exceeded {} messages per {} s",
                rate.count, rate.window_secs
            ),
        )
        .with("retry_after_secs", wait)
        .with("limit", rate.count)
        .with("window_secs", rate.window_secs));
    }
    if view.unacked_count() >= limits.inbox_capacity {
        return Err(PeerError::new(
            ErrorCode::InboxFull,
            "inbox is full; the recipient must acknowledge messages first",
        )
        .with("capacity", limits.inbox_capacity as u64));
    }
    Ok(())
}
