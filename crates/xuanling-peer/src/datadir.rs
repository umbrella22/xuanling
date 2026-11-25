//! Data directory layout, exclusive lock and atomic file replacement.
//!
//! One directory holds one identity: `identity.json`, `peers.json`,
//! `config.json`, `log.jsonl`, `head.json`, `stop.json` and the `.lock` file.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::error::{ErrorCode, PeerError, Result};

/// How long writers wait for the directory lock by default.
pub const LOCK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataDir {
    root: PathBuf,
}

impl DataDir {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn log_path(&self) -> PathBuf {
        self.root.join("log.jsonl")
    }

    pub fn head_path(&self) -> PathBuf {
        self.root.join("head.json")
    }

    pub fn lock_path(&self) -> PathBuf {
        self.root.join(".lock")
    }

    pub fn stop_path(&self) -> PathBuf {
        self.root.join("stop.json")
    }

    pub fn config_path(&self) -> PathBuf {
        self.root.join("config.json")
    }

    pub fn identity_path(&self) -> PathBuf {
        self.root.join("identity.json")
    }

    pub fn peers_path(&self) -> PathBuf {
        self.root.join("peers.json")
    }

    /// Take the exclusive directory lock, waiting up to [`LOCK_TIMEOUT`].
    pub fn lock(&self) -> Result<DirLock> {
        self.lock_with_timeout(LOCK_TIMEOUT)
    }

    pub fn lock_with_timeout(&self, timeout: Duration) -> Result<DirLock> {
        let path = self.lock_path();
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|error| PeerError::storage("open lock file", &error))?;
        let deadline = Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(DirLock { file }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Err(PeerError::new(
                            ErrorCode::LockTimeout,
                            "data directory is locked by another writer",
                        )
                        .with("timeout_ms", timeout.as_millis() as u64));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(std::fs::TryLockError::Error(error)) => {
                    return Err(PeerError::storage("lock data directory", &error));
                }
            }
        }
    }
}

/// Held exclusive lock; released on drop.
#[derive(Debug)]
pub struct DirLock {
    file: File,
}

impl Drop for DirLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Replace `path` atomically: write a sibling temp file, fsync, rename, fsync dir.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| PeerError::invalid_argument("path has no parent directory"))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let temp = parent.join(format!(".{name}.{}.tmp", std::process::id()));
    {
        let mut file =
            File::create(&temp).map_err(|error| PeerError::storage("create temp file", &error))?;
        file.write_all(bytes)
            .map_err(|error| PeerError::storage("write temp file", &error))?;
        file.sync_all()
            .map_err(|error| PeerError::storage("sync temp file", &error))?;
    }
    std::fs::rename(&temp, path).map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        PeerError::storage("replace file", &error)
    })?;
    sync_dir(parent)
}

/// fsync a directory so a rename or create is durable.
pub fn sync_dir(path: &Path) -> Result<()> {
    File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(|error| PeerError::storage("sync directory", &error))
}
