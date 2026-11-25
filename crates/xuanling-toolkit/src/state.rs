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

use crate::fs::change::ChangeSetStore;
use crate::fs::stat_list::ListSnapshotStore;
use crate::process::artifact::ArtifactStoreConfig;
use crate::process::session::SessionStore;

/// Default lifetime of an `fs_list` snapshot cursor.
pub const DEFAULT_LIST_SNAPSHOT_TTL: Duration = Duration::from_secs(300);

/// Construction-time configuration for a [`ToolkitState`].
#[derive(Clone, Debug)]
pub struct ToolkitConfig {
    /// Where overflowing process output is spilled. Required: the toolkit has
    /// no implicit artifact directory.
    pub artifacts: ArtifactStoreConfig,
    /// Lifetime of `fs_list` snapshot cursors.
    pub list_snapshot_ttl: Duration,
}

impl ToolkitConfig {
    /// Configuration with the given artifact root and default retention,
    /// quarantine, quota (unlimited) and list snapshot TTL.
    pub fn new(artifact_root: impl Into<PathBuf>) -> Self {
        Self {
            artifacts: ArtifactStoreConfig::new(artifact_root),
            list_snapshot_ttl: DEFAULT_LIST_SNAPSHOT_TTL,
        }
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
}

impl ToolkitState {
    pub fn new(config: ToolkitConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                mutation: Mutex::new(()),
                changesets: ChangeSetStore::default(),
                sessions: SessionStore::default(),
                list_snapshots: ListSnapshotStore::new(config.list_snapshot_ttl),
                artifacts: config.artifacts,
            }),
        }
    }

    /// The artifact store configuration this state was created with.
    pub fn artifact_config(&self) -> &ArtifactStoreConfig {
        &self.inner.artifacts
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
