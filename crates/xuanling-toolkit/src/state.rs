//! Caller-owned toolkit state (0.12.0).
//!
//! Earlier releases kept the filesystem mutation lock, the ChangeSet registry,
//! process sessions, `fs_list` snapshots and the artifact store location in
//! process-wide statics, with the artifact store configured from environment
//! variables. A library embedder could neither isolate two hosts in one
//! process nor configure the store without mutating its own environment.
//!
//! [`ToolkitState`] now owns all of that. The caller creates one, keeps it for
//! as long as ChangeSet ids, session ids and list cursors must stay valid, and
//! hands it to every [`crate::InvocationContext`]. Cloning is cheap (one
//! `Arc`); clones share the same state.
//!
//! Invariants that only hold *within* one state:
//! - guarded mutations (`expected_sha256` preimage checks through the atomic
//!   replacement) are serialized by the state's mutation lock; two distinct
//!   states in one process do not exclude each other;
//! - ChangeSet ids, session ids and list snapshot cursors are only resolvable
//!   through the state that issued them.
//!
//! The toolkit reads no environment variable to configure this state. The MCP
//! binary maps its documented `XUANLING_*` variables onto [`ToolkitConfig`].

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::error::{ToolError, ToolErrorCode};
use crate::fs::change::ChangeSetStore;
use crate::fs::stat_list::ListSnapshotStore;
use crate::process::artifact::ArtifactStoreConfig;
use crate::process::session::SessionStore;

/// Default lifetime of an `fs_list` snapshot cursor.
pub const DEFAULT_LIST_SNAPSHOT_TTL: Duration = Duration::from_secs(300);

/// Default bound on a process call's output drains after its process tree
/// was terminated (see [`ToolkitConfig::process_cleanup_timeout`]).
pub const DEFAULT_PROCESS_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Construction-time configuration for a [`ToolkitState`].
#[derive(Clone, Debug)]
pub struct ToolkitConfig {
    /// Where overflowing process output is spilled. Required: the toolkit has
    /// no implicit artifact directory.
    pub artifacts: ArtifactStoreConfig,
    /// Lifetime of `fs_list` snapshot cursors.
    pub list_snapshot_ttl: Duration,
    /// How long `process_run`, `process_pipeline` and `session_exec` keep
    /// draining output after the call's process tree was terminated (on
    /// timeout, cancellation, or once the direct child exited). A descendant
    /// that escaped the containment unit can hold an inherited pipe open
    /// forever; at this deadline the toolkit stops reading, returns the output
    /// captured so far and attaches a `drain_deadline_exceeded` cleanup report.
    /// Must be non-zero.
    pub process_cleanup_timeout: Duration,
}

impl ToolkitConfig {
    /// Configuration with the given artifact root and default retention,
    /// quarantine, quota (unlimited), list snapshot TTL and process cleanup
    /// timeout.
    pub fn new(artifact_root: impl Into<PathBuf>) -> Self {
        Self {
            artifacts: ArtifactStoreConfig::new(artifact_root),
            list_snapshot_ttl: DEFAULT_LIST_SNAPSHOT_TTL,
            process_cleanup_timeout: DEFAULT_PROCESS_CLEANUP_TIMEOUT,
        }
    }

    /// Reject configurations the toolkit cannot honor. A zero
    /// `process_cleanup_timeout` would discard all output of every process
    /// call, so it is invalid rather than "no deadline".
    pub fn validate(&self) -> Result<(), ToolError> {
        if self.process_cleanup_timeout.is_zero() {
            return Err(ToolError::new(
                ToolErrorCode::InvalidInput,
                "toolkit.config",
                "process_cleanup_timeout must be greater than zero",
            )
            .with_details(serde_json::json!({
                "field": "process_cleanup_timeout",
                "reason": "zero_duration",
            })));
        }
        Ok(())
    }
}

/// Shared, caller-owned toolkit state. See the module documentation.
#[derive(Clone)]
pub struct ToolkitState {
    inner: Arc<Inner>,
}

struct Inner {
    mutation: Mutex<()>,
    changesets: ChangeSetStore,
    sessions: SessionStore,
    list_snapshots: ListSnapshotStore,
    artifacts: ArtifactStoreConfig,
    process_cleanup_timeout: Duration,
}

impl ToolkitState {
    /// Create a state from a valid configuration.
    ///
    /// # Panics
    ///
    /// Panics when [`ToolkitConfig::validate`] rejects `config`. Use
    /// [`ToolkitState::try_new`] for configuration that comes from outside
    /// the program.
    pub fn new(config: ToolkitConfig) -> Self {
        match Self::try_new(config) {
            Ok(state) => state,
            Err(error) => panic!("invalid ToolkitConfig: {}", error.message),
        }
    }

    /// Create a state, rejecting an invalid configuration.
    pub fn try_new(config: ToolkitConfig) -> Result<Self, ToolError> {
        config.validate()?;
        Ok(Self {
            inner: Arc::new(Inner {
                mutation: Mutex::new(()),
                changesets: ChangeSetStore::default(),
                sessions: SessionStore::default(),
                list_snapshots: ListSnapshotStore::new(config.list_snapshot_ttl),
                artifacts: config.artifacts,
                process_cleanup_timeout: config.process_cleanup_timeout,
            }),
        })
    }

    /// The artifact store configuration this state was created with.
    pub fn artifact_config(&self) -> &ArtifactStoreConfig {
        &self.inner.artifacts
    }

    /// The process cleanup deadline this state was created with.
    pub fn process_cleanup_timeout(&self) -> Duration {
        self.inner.process_cleanup_timeout
    }

    /// `true` when both handles refer to the same underlying state.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Serialize guarded filesystem mutations that share this state.
    ///
    /// `expected_sha256` is a preimage contract. Holding this lock from the
    /// preimage read through the atomic replacement makes that contract linear
    /// for concurrent calls sharing the state. It does not coordinate with
    /// unrelated processes that write the same path outside this toolkit.
    pub(crate) fn mutation_lock(&self) -> MutexGuard<'_, ()> {
        self.inner
            .mutation
            .lock()
            .expect("filesystem mutation lock poisoned")
    }

    pub(crate) fn changesets(&self) -> &ChangeSetStore {
        &self.inner.changesets
    }

    pub(crate) fn sessions(&self) -> &SessionStore {
        &self.inner.sessions
    }

    pub(crate) fn list_snapshots(&self) -> &ListSnapshotStore {
        &self.inner.list_snapshots
    }
}

impl std::fmt::Debug for ToolkitState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolkitState")
            .field("artifacts", &self.inner.artifacts)
            .finish_non_exhaustive()
    }
}
