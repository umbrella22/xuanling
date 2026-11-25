//! Invocation context shared by every toolkit operation (plan §4.3).
//!
//! The toolkit has no global state; per-call inputs travel in an
//! [`InvocationContext`], and cross-call state (locks, ChangeSets, sessions,
//! list snapshots, artifact store) lives in the caller-owned
//! [`crate::ToolkitState`] every context carries. The most important field is the [`Cancellation`]
//! handle: the MCP server maps client `notifications/cancelled` onto it, and
//! long-running filesystem/process/database operations must observe it at
//! iteration boundaries (plan §4.3, §13).
//!
//! The toolkit deliberately does NOT define a server-side default timeout.
//! Operations run until completion, I/O failure, or cancellation. Mapping an
//! OS/database "busy" into a synthetic timeout is forbidden (plan §4.3, §13).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::capability::{FilesystemScope, PathAccess};
use crate::error::ToolError;
use crate::path::PathContext;
use crate::state::ToolkitState;

/// Observable cancellation for one toolkit invocation.
///
/// The trait lets the toolkit observe cancellation without depending on a
/// specific runtime token type. The MCP server adapts `rmcp`'s
/// `CancellationToken` (from `RequestContext.ct`) onto this trait; tests use
/// [`NoCancellation`] or a manual [`ManualCancellation`].
///
/// Implementations only need to provide [`is_cancelled`]; the polling future is
/// supplied by [`InvocationContext::cancellation_blocking`] (which owns an
/// `Arc<dyn Cancellation>` and can poll it safely).
///
/// [`is_cancelled`]: Cancellation::is_cancelled
pub trait Cancellation: Send + Sync {
    /// Returns `true` once the operation should stop.
    fn is_cancelled(&self) -> bool;

    /// An event-driven future that completes on cancellation, when the
    /// implementation has one. `None` (the default) makes
    /// [`InvocationContext::cancellation_blocking`] fall back to polling
    /// [`is_cancelled`](Cancellation::is_cancelled) every 25ms.
    fn cancelled_future(&self) -> Option<CancelFuture> {
        None
    }
}

/// `tokio_util::sync::CancellationToken` is a first-class cancellation handle
/// (feature `tokio-util`): waits wake on cancel instead of polling.
#[cfg(feature = "tokio-util")]
impl Cancellation for tokio_util::sync::CancellationToken {
    #[inline]
    fn is_cancelled(&self) -> bool {
        tokio_util::sync::CancellationToken::is_cancelled(self)
    }

    fn cancelled_future(&self) -> Option<CancelFuture> {
        Some(Box::pin(self.clone().cancelled_owned()))
    }
}

/// Never-cancelling handle, used by default and by tests that don't care.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoCancellation;

impl Cancellation for NoCancellation {
    #[inline]
    fn is_cancelled(&self) -> bool {
        false
    }
}

/// Test/CLI handle that can be flipped manually from another task.
#[derive(Clone, Default)]
pub struct ManualCancellation {
    flag: Arc<AtomicBool>,
}

impl ManualCancellation {
    pub fn new() -> Self {
        Self::default()
    }

    /// Flip the flag so all clones report `is_cancelled == true`.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
    }
}

impl Cancellation for ManualCancellation {
    #[inline]
    fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }
}

/// Per-invocation inputs: cancellation handle, path resolution context, and
/// the optional convenience default namespace for memory tools.
///
/// `base_dir` is a *resolution context only* (plan §4.1): relative paths
/// resolve against it, but the toolkit never rejects absolute paths or parent
/// traversal "escaping" it. It is NOT a sandbox root, trust root, or policy
/// boundary.
#[derive(Clone)]
pub struct InvocationContext {
    cancellation: Arc<dyn Cancellation>,
    pub path_context: PathContext,
    filesystem_scope: FilesystemScope,
    state: ToolkitState,
    /// Optional convenience default namespace for memory operations. A request
    /// may always override it; it is never a security boundary.
    pub default_namespace: Option<String>,
}

/// A boxed future returned by [`InvocationContext::cancellation_blocking`].
pub type CancelFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

impl InvocationContext {
    /// A context bound to `state` with an explicit filesystem scope (0.12.0:
    /// the scope has no default). ChangeSet ids, session ids and list cursors
    /// issued through this context are only resolvable through contexts
    /// sharing the same state.
    pub fn new(
        path_context: PathContext,
        filesystem_scope: FilesystemScope,
        state: ToolkitState,
    ) -> Self {
        Self {
            cancellation: Arc::new(NoCancellation),
            path_context,
            filesystem_scope,
            state,
            default_namespace: None,
        }
    }

    pub fn with_cancellation(mut self, cancellation: Arc<dyn Cancellation>) -> Self {
        self.cancellation = cancellation;
        self
    }

    /// Observe a `tokio_util` [`CancellationToken`](tokio_util::sync::CancellationToken)
    /// (feature `tokio-util`). Equivalent to
    /// `with_cancellation(Arc::new(token))`.
    #[cfg(feature = "tokio-util")]
    pub fn with_cancellation_token(self, token: tokio_util::sync::CancellationToken) -> Self {
        self.with_cancellation(Arc::new(token))
    }

    pub fn with_default_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.default_namespace = Some(namespace.into());
        self
    }

    pub fn with_filesystem_scope(mut self, scope: FilesystemScope) -> Self {
        self.filesystem_scope = scope;
        self
    }

    pub fn filesystem_scope(&self) -> &FilesystemScope {
        &self.filesystem_scope
    }

    /// The caller-owned toolkit state this invocation operates on.
    pub fn state(&self) -> &ToolkitState {
        &self.state
    }

    pub fn resolve_path(
        &self,
        path: &std::path::Path,
        request_base: Option<&std::path::Path>,
        access: PathAccess,
        operation: &str,
    ) -> Result<std::path::PathBuf, ToolError> {
        // A request-level base is itself relative to the invocation context.
        // In workspace mode, an existing base alias is then frozen to its
        // physical directory before joining a relative target. This gives a
        // base locator different semantics from the actual target: target
        // symlinks remain lexical and are checked by `FilesystemScope`.
        //
        // The default context base needs the same treatment for CLI
        // `--base-dir` aliases. Do not validate it for an absolute target,
        // however: an absolute target does not use that resolution context.
        let lexical_base = if let Some(base) = request_base {
            Some(self.path_context.resolve(base, None))
        } else if path.is_relative() {
            Some(self.path_context.base_dir.clone())
        } else {
            None
        };
        let effective_base = lexical_base
            .as_deref()
            .map(|base| self.filesystem_scope.resolve_base(base, operation))
            .transpose()?;
        let candidate = self.path_context.resolve(path, effective_base.as_deref());
        self.filesystem_scope
            .validate(&candidate, access, operation)
    }

    /// Reference to the cancellation handle for this invocation.
    pub fn cancellation(&self) -> Arc<dyn Cancellation> {
        Arc::clone(&self.cancellation)
    }

    /// A future that completes when this invocation is cancelled. Used by
    /// long-running tools (`process_run`, recursive traversals) to race against
    /// cancellation in `tokio::select!`.
    ///
    /// Uses the handle's [`Cancellation::cancelled_future`] when it has one
    /// (a `CancellationToken` wakes immediately); otherwise polls
    /// `is_cancelled` every 25ms.
    pub fn cancellation_blocking(&self) -> CancelFuture {
        if let Some(future) = self.cancellation.cancelled_future() {
            return future;
        }
        let token = Arc::clone(&self.cancellation);
        Box::pin(async move {
            while !token.is_cancelled() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
    }
}
