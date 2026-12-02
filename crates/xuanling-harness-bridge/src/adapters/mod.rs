//! Native worker adapters.
//!
//! Each adapter owns a fixed argv, a bounded protocol collector and a declared
//! non-interactive capability. Adapter configuration is trusted input: the
//! bridge never falls back to `PATH` guessing, never injects a budget or a task
//! deadline, and never proxies an approval prompt.

pub mod claude;
pub mod codex;
pub mod dsh;
pub mod zcode;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::collector::{Collector, Limits};
use crate::config::WorkerConfig;
use crate::error::{BridgeError, ErrorCode};
use crate::task::FrozenTask;

/// Declared capabilities shown by `harness_health`.
#[derive(Clone, Copy, Debug)]
pub struct AdapterCapabilities {
    /// The fixed invocation disables native session/transcript persistence.
    /// Unverified invocations must be rejected before task acceptance/spawn.
    pub native_session_persistence_disabled: bool,
    /// The supported invocation is a one-shot non-interactive CLI mode.
    pub non_interactive: bool,
    /// The adapter can recognize an explicit native request for approval/input.
    /// `false` means the bridge does not claim `NEEDS_INPUT` detection for it.
    pub needs_input: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NativeSessionPolicy {
    Disabled,
    IsolatedTemporary,
    Unsupported,
}

/// Native storage/continuation evidence is specific to an executable version
/// and target. A successful --version probe alone cannot qualify a new tuple.
#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct IsolationTuple {
    pub worker: &'static str,
    pub os: &'static str,
    pub arch: &'static str,
    pub version: &'static str,
}

pub(crate) const VERIFIED_ISOLATION: &[IsolationTuple] = &[
    IsolationTuple {
        worker: "codex",
        os: "macos",
        arch: "aarch64",
        version: "0.171.0",
    },
    IsolationTuple {
        worker: "codex",
        os: "macos",
        arch: "aarch64",
        version: "0.172.0",
    },
    IsolationTuple {
        worker: "codex",
        os: "macos",
        arch: "aarch64",
        version: "0.173.0",
    },
    IsolationTuple {
        worker: "dsh",
        os: "macos",
        arch: "aarch64",
        version: "0.2.2-rc.5",
    },
    IsolationTuple {
        worker: "zcode",
        os: "macos",
        arch: "aarch64",
        version: "0.18.0",
    },
    IsolationTuple {
        worker: "zcode",
        os: "macos",
        arch: "aarch64",
        version: "0.18.3",
    },
];

fn isolation_verified(worker: &str, version: &str) -> bool {
    VERIFIED_ISOLATION.iter().any(|row| {
        row.worker == worker
            && row.version == version
            && row.os == std::env::consts::OS
            && row.arch == std::env::consts::ARCH
    })
}

pub struct TurnContext<'a> {
    pub continuable: bool,
    pub resume_id: Option<&'a crate::session::NativeSessionId>,
    pub scratch_dir: Option<&'a std::path::Path>,
}

impl TurnContext<'_> {
    pub(crate) fn scratch(&self) -> Result<&std::path::Path, BridgeError> {
        self.scratch_dir
            .ok_or_else(|| BridgeError::internal("worker requires a private directory"))
    }
}

pub(crate) fn require_session_policy(
    adapter: &(impl Adapter + ?Sized),
    continuable: bool,
) -> Result<(), BridgeError> {
    if adapter.session_policy(continuable) == NativeSessionPolicy::Unsupported {
        if continuable && !adapter.has_continuation_entry() {
            return Err(BridgeError::invalid_request(format!(
                "adapter {} does not support continuable jobs",
                adapter.id()
            )));
        }
        return Err(BridgeError::new(
            ErrorCode::NativeSessionPersistenceUnsupported,
            format!(
                "adapter {} has no verified native session policy for this mode",
                adapter.id()
            ),
        ));
    }
    Ok(())
}

/// Fully resolved spawn plan for one accepted task.
#[derive(Debug)]
pub struct CommandPlan {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub stdin: Vec<u8>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
}

/// Give native launchers a job-local home, cache and temporary directory.
/// Explicit provider variables from the trusted allowlist remain available.
pub(crate) fn private_worker_env(scratch: &Path) -> Result<BTreeMap<String, String>, BridgeError> {
    let tmp = scratch.join("tmp");
    std::fs::create_dir_all(&tmp).map_err(|_| {
        BridgeError::new(
            ErrorCode::SpawnFailed,
            "could not create private worker temp directory",
        )
    })?;
    let mut env = BTreeMap::new();
    for (name, path) in [
        ("HOME", scratch.join("home")),
        ("USERPROFILE", scratch.join("home")),
        ("APPDATA", scratch.join("config")),
        ("LOCALAPPDATA", scratch.join("cache")),
        ("XDG_CONFIG_HOME", scratch.join("config")),
        ("XDG_DATA_HOME", scratch.join("data")),
        ("XDG_CACHE_HOME", scratch.join("cache")),
        ("XDG_STATE_HOME", scratch.join("state")),
        ("TMPDIR", tmp.clone()),
        ("TMP", tmp.clone()),
        ("TEMP", tmp),
    ] {
        env.insert(name.to_owned(), worker_path(&path)?);
    }
    std::fs::create_dir_all(scratch.join("home")).map_err(|_| {
        BridgeError::new(
            ErrorCode::SpawnFailed,
            "could not create private worker home",
        )
    })?;
    Ok(env)
}

pub(crate) fn worker_path(path: &Path) -> Result<String, BridgeError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| BridgeError::config("private worker path must be UTF-8"))
}

pub trait Adapter: Send + Sync {
    fn id(&self) -> &'static str;
    fn version(&self) -> &str;
    fn minimum_version(&self) -> &'static str;
    fn compatible(&self) -> bool;
    fn capabilities(&self) -> AdapterCapabilities;
    fn model(&self) -> Option<&str> {
        None
    }
    /// The resume invocation's native counters include usage from prior turns.
    fn cumulative_resume_usage(&self) -> bool {
        false
    }
    fn has_continuation_entry(&self) -> bool {
        false
    }
    fn session_policy(&self, continuable: bool) -> NativeSessionPolicy {
        if !continuable && self.capabilities().native_session_persistence_disabled {
            NativeSessionPolicy::Disabled
        } else {
            NativeSessionPolicy::Unsupported
        }
    }
    fn needs_scratch(&self, continuable: bool) -> bool {
        self.session_policy(continuable) == NativeSessionPolicy::IsolatedTemporary
    }
    fn plan_turn(
        &self,
        task: &FrozenTask,
        turn: &TurnContext<'_>,
    ) -> Result<CommandPlan, BridgeError> {
        require_session_policy(self, turn.continuable)?;
        self.plan(task)
    }
    fn plan(&self, task: &FrozenTask) -> Result<CommandPlan, BridgeError>;
    fn collector(&self, limits: Limits) -> Box<dyn Collector>;
    fn collector_for_turn(&self, limits: Limits, _continuable: bool) -> Box<dyn Collector> {
        self.collector(limits)
    }
}

pub(crate) fn build(worker: &WorkerConfig) -> Result<Arc<dyn Adapter>, BridgeError> {
    match worker {
        WorkerConfig::Codex(config) => Ok(Arc::new(codex::CodexAdapter::new(config)?)),
        WorkerConfig::Claude(config) => Ok(Arc::new(claude::ClaudeAdapter::new(config)?)),
        WorkerConfig::Dsh(config) => Ok(Arc::new(dsh::DshAdapter::new(config)?)),
        WorkerConfig::Zcode(config) => Ok(Arc::new(zcode::ZcodeAdapter::new(config)?)),
    }
}

/// The configuration-only admission decision shared with health.
pub(crate) fn require_submittable(
    id: &str,
    adapter: Option<&dyn Adapter>,
) -> Result<(), BridgeError> {
    require_submission(id, adapter, false)
}

pub(crate) fn require_submission(
    id: &str,
    adapter: Option<&dyn Adapter>,
    continuable: bool,
) -> Result<(), BridgeError> {
    let adapter = adapter.ok_or_else(|| {
        BridgeError::new(
            ErrorCode::AdapterUnavailable,
            format!("adapter is not configured: {id}"),
        )
    })?;
    if !adapter.compatible() {
        return Err(BridgeError::new(
            ErrorCode::IncompatibleCli,
            format!(
                "adapter {id} version {} is outside the supported range",
                adapter.version()
            ),
        ));
    }
    require_session_policy(adapter, continuable)
}

pub(crate) fn resolved_version(version: Option<&str>) -> Result<&str, BridgeError> {
    let version = version.ok_or_else(|| {
        BridgeError::config("adapter version must be resolved before building the runtime")
    })?;
    crate::doctor::version_token(version)
        .ok_or_else(|| BridgeError::config("adapter version must contain a semantic version"))
}

/// Version prefix used for a coarse compatibility check. The configured
/// version is trusted input, so this rejects obviously foreign CLIs rather than
/// proving a live handshake.
pub(crate) fn version_at_least(version: &str, minimum: (u64, u64, u64)) -> bool {
    parse_version(version).is_some_and(|parsed| parsed >= minimum)
}

fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let start = text.find(|ch: char| ch.is_ascii_digit())?;
    let mut parts = [0_u64; 3];
    let mut index = 0;
    for segment in text[start..].split('.') {
        if index == 3 {
            break;
        }
        let digits: String = segment
            .chars()
            .take_while(|ch| ch.is_ascii_digit())
            .collect();
        if digits.is_empty() {
            break;
        }
        parts[index] = digits.parse().ok()?;
        index += 1;
        if segment.len() > digits.len() {
            break;
        }
    }
    (index > 0).then_some((parts[0], parts[1], parts[2]))
}

pub(crate) fn require_absolute_file(path: &Path, role: &str) -> Result<(), BridgeError> {
    if !path.is_absolute() {
        return Err(BridgeError::config(format!("{role} path must be absolute")));
    }
    let metadata = std::fs::metadata(path)
        .map_err(|error| BridgeError::config(format!("{role} path: {error}")))?;
    if !metadata.is_file() {
        return Err(BridgeError::config(format!(
            "{role} path is not a regular file"
        )));
    }
    Ok(())
}

pub(crate) fn require_version(version: &str) -> Result<(), BridgeError> {
    if version.trim().is_empty() {
        return Err(BridgeError::config("adapter version must not be empty"));
    }
    Ok(())
}

pub(crate) fn ensure_supported(
    version: &str,
    minimum: (u64, u64, u64),
) -> Result<bool, BridgeError> {
    require_version(version)?;
    Ok(version_at_least(version, minimum))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_versions_with_suffixes() {
        assert_eq!(
            parse_version("codex-cli 0.165.0-alpha.1.2"),
            Some((0, 165, 0))
        );
        assert_eq!(parse_version("2.1.311-darwin-arm64"), Some((2, 1, 311)));
        assert_eq!(parse_version("0.2.1-rc.3"), Some((0, 2, 1)));
        assert_eq!(parse_version("0.17.0"), Some((0, 17, 0)));
        assert_eq!(parse_version("no digits"), None);
    }

    #[test]
    fn compatibility_is_a_minimum_check() {
        assert!(version_at_least("0.165.0", (0, 160, 0)));
        assert!(!version_at_least("0.150.0", (0, 160, 0)));
    }
}
