//! Read-only configuration diagnostics and bounded native version probes.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde::Serialize;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use xuanling_toolkit::process::containment::{self, ProcessTree};

use crate::adapters::{self, require_absolute_file};
use crate::cleanup;
use crate::config::{WorkerConfig, probe_env, read_config};
use crate::error::{BridgeError, ErrorCode};

const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_VERSION_BYTES: u64 = 4096;

pub(crate) async fn probe_version(
    worker: &WorkerConfig,
    cancel: &CancellationToken,
) -> Result<String, BridgeError> {
    let interrupted = || BridgeError::new(ErrorCode::Interrupted, "version probe interrupted");
    if cancel.is_cancelled() {
        return Err(interrupted());
    }
    let program = match worker {
        WorkerConfig::Codex(config) => &config.program,
        WorkerConfig::Claude(config) => &config.program,
        WorkerConfig::Dsh(config) => &config.program,
        WorkerConfig::Zcode(config) => &config.runner,
    };
    require_absolute_file(program, "version probe executable")?;
    let mut command = Command::new(program);
    if let WorkerConfig::Zcode(config) = worker {
        require_absolute_file(&config.script, "zcode script")?;
        command.arg(&config.script);
    }
    command
        .args(["--version"])
        .env_clear()
        .envs(probe_env())
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    containment::configure(&mut command);

    let mut child = command.spawn().map_err(|error| {
        BridgeError::new(
            ErrorCode::SpawnFailed,
            format!("cannot start --version: {error}"),
        )
    })?;
    let tree = match ProcessTree::attach(&child) {
        Ok(tree) => tree,
        Err(_) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(cleanup::CLEANUP_TIMEOUT, child.wait()).await;
            return Err(BridgeError::new(
                ErrorCode::CleanupUnconfirmed,
                "could not attach containment to the version probe",
            ));
        }
    };
    let mut stdout = child
        .stdout
        .take()
        .expect("version probe stdout is piped")
        .take(MAX_VERSION_BYTES + 1);
    let mut bytes = Vec::new();
    let read_version = async {
        stdout
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| BridgeError::internal("cannot read --version output"))?;
        if bytes.len() as u64 > MAX_VERSION_BYTES {
            return Err(BridgeError::config(
                "--version output exceeded the probe limit",
            ));
        }
        let status = child
            .wait()
            .await
            .map_err(|_| BridgeError::internal("cannot reap the version probe"))?;
        if !status.success() {
            return Err(BridgeError::config(
                "--version returned a nonzero exit status",
            ));
        }
        std::str::from_utf8(&bytes)
            .ok()
            .and_then(version_token)
            .map(str::to_string)
            .ok_or_else(|| BridgeError::config("--version did not report a semantic version"))
    };
    let output = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(interrupted()),
        timed = tokio::time::timeout(PROBE_TIMEOUT, read_version) => timed.unwrap_or_else(|_| {
            Err(BridgeError::new(ErrorCode::DeadlineExceeded, "--version timed out"))
        }),
    };
    drop(stdout);
    let _ = tree.terminate();
    let reaped = tokio::time::timeout(cleanup::CLEANUP_TIMEOUT, child.wait()).await;
    if !cleanup::confirm(&tree).await || !matches!(reaped, Ok(Ok(_))) {
        return Err(BridgeError::new(
            ErrorCode::CleanupUnconfirmed,
            "version probe cleanup could not be confirmed",
        ));
    }
    output
}

/// Extract the same version token from a configuration pin or a CLI banner.
pub(crate) fn version_token(text: &str) -> Option<&str> {
    text.split_ascii_whitespace()
        .map(|token| token.strip_prefix('v').unwrap_or(token))
        .find(|token| {
            let core = token.split(['-', '+']).next().unwrap_or_default();
            let mut parts = core.split('.');
            (0..3).all(|_| {
                parts.next().is_some_and(|part| {
                    !part.is_empty()
                        && part.bytes().all(|ch| ch.is_ascii_digit())
                        && part.parse::<u64>().is_ok()
                })
            }) && parts.next().is_none()
                && token
                    .bytes()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'.' | b'-' | b'+'))
        })
}

#[derive(Debug, Serialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub os: &'static str,
    pub arch: &'static str,
    /// Qualification matrix used by the adapters, not the result of this version probe.
    pub verified_isolation: &'static [adapters::IsolationTuple],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_error: Option<BridgeError>,
    pub workers: BTreeMap<String, WorkerCheck>,
    pub env_allowlist: BTreeMap<String, EnvCheck>,
}

#[derive(Debug, Default, Serialize)]
pub struct WorkerCheck {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detected_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_matches: Option<bool>,
    pub submittable: bool,
    pub continuable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_policy: Option<adapters::NativeSessionPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continuation_session_policy: Option<adapters::NativeSessionPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continuation_blocked_code: Option<ErrorCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_code: Option<ErrorCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_error: Option<BridgeError>,
}

#[derive(Debug, Serialize)]
pub struct EnvCheck {
    pub present: bool,
}

/// Validate configuration and compare every declared version against the native
/// executable. Only names, presence flags and version metadata are returned.
pub async fn inspect(path: &Path) -> DoctorReport {
    let mut report = DoctorReport {
        ok: false,
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        verified_isolation: adapters::VERIFIED_ISOLATION,
        config_error: None,
        workers: BTreeMap::new(),
        env_allowlist: BTreeMap::new(),
    };
    let (raw, mut workers) =
        match read_config(path).and_then(|raw| Ok((raw.worker_configs()?, raw))) {
            Ok((workers, raw)) => (raw, workers),
            Err(error) => {
                report.config_error = Some(error);
                return report;
            }
        };
    // Validate directories, limits and variable names through the startup path.
    if let Err(error) = raw.validate_paths_and_limits() {
        report.config_error = Some(error);
        return report;
    }
    report.env_allowlist = raw
        .env_allowlist
        .iter()
        .map(|name| {
            (
                name.clone(),
                EnvCheck {
                    present: std::env::var(name).is_ok(),
                },
            )
        })
        .collect();
    let cancel = CancellationToken::new();
    for (id, worker) in &mut workers {
        let mut check = WorkerCheck::default();
        match probe_version(worker, &cancel).await {
            Ok(version) => {
                check.version_matches = worker
                    .version()
                    .map(|declared| version_token(declared) == Some(version.as_str()));
                check.detected_version = Some(version.clone());
                // Report the measured binary's capabilities even if its declared pin is invalid or stale.
                worker.set_version(version);
                match adapters::build(worker) {
                    Ok(adapter) => {
                        check.minimum_version = Some(adapter.minimum_version().to_string());
                        check.blocked_code =
                            adapters::require_submittable(id, Some(adapter.as_ref()))
                                .err()
                                .map(|error| error.code);
                        check.submittable = check.blocked_code.is_none();
                        check.session_policy = Some(adapter.session_policy(false));
                        check.continuation_session_policy = Some(adapter.session_policy(true));
                        check.continuation_blocked_code =
                            adapters::require_submission(id, Some(adapter.as_ref()), true)
                                .err()
                                .map(|error| error.code);
                        check.continuable = check.continuation_blocked_code.is_none();
                    }
                    Err(error) => {
                        check.blocked_code = Some(error.code);
                        check.probe_error = Some(error);
                    }
                }
            }
            Err(error) => {
                check.blocked_code = Some(error.code);
                check.probe_error = Some(error);
            }
        }
        report.workers.insert(id.clone(), check);
    }
    report.ok = report
        .workers
        .values()
        .all(|check| check.submittable && check.version_matches != Some(false));
    report
}
