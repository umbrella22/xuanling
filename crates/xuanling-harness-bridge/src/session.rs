//! Ownership and cleanup of one job's private native-session workspace.

use std::io;
use std::path::{Path, PathBuf};

use same_file::Handle;

#[derive(Clone, PartialEq, Eq)]
pub struct NativeSessionId(String);

impl NativeSessionId {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let mut bytes = value.bytes();
        (value.len() <= 128
            && bytes
                .next()
                .is_some_and(|byte| byte.is_ascii_alphanumeric())
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
        .then(|| Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for NativeSessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NativeSessionId(<internal>)")
    }
}

pub(crate) struct JobScratch {
    path: PathBuf,
    // Retain the original identity so a reused path cannot be mistaken for
    // this job's directory. `None` records already-confirmed removal.
    owner: std::sync::Mutex<Option<Handle>>,
}

impl JobScratch {
    pub(crate) fn create() -> io::Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("harness-bridge-job-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let dir = builder.tempdir()?;
        let path = dir.path().canonicalize()?;
        let owner = Handle::from_path(&path)?;
        // Only a confirmed process-tree shutdown may authorize deletion.
        // Automatic drop cleanup could run with a surviving native writer.
        let _ = dir.keep();
        Ok(Self {
            path,
            owner: std::sync::Mutex::new(Some(owner)),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn validate(&self) -> io::Result<()> {
        let owner = self
            .owner
            .lock()
            .map_err(|_| io::Error::other("scratch lock poisoned"))?;
        let Some(owner) = owner.as_ref() else {
            return Err(io::Error::other("scratch has been removed"));
        };
        self.check_owner(owner)
    }

    fn check_owner(&self, owner: &Handle) -> io::Result<()> {
        if !std::fs::symlink_metadata(&self.path)?.is_dir()
            || Handle::from_path(&self.path)? != *owner
        {
            return Err(io::Error::other("scratch directory identity changed"));
        }
        Ok(())
    }

    pub(crate) fn cleanup(&self) -> io::Result<()> {
        let mut owner = self
            .owner
            .lock()
            .map_err(|_| io::Error::other("scratch lock poisoned"))?;
        if let Some(identity) = owner.as_ref() {
            match self.check_owner(identity) {
                Ok(()) => std::fs::remove_dir_all(&self.path)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    // An externally deleted directory can be distinguished from
                    // a renamed directory on Unix by its held inode's link count.
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        if identity.as_file().metadata()?.nlink() != 0 {
                            return Err(error);
                        }
                    }
                    #[cfg(not(unix))]
                    return Err(error);
                }
                Err(error) => return Err(error),
            }
            // Closing the handle allows Windows to complete deferred deletion.
            *owner = None;
        }
        match std::fs::symlink_metadata(&self.path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            _ => Err(io::Error::other("scratch absence could not be confirmed")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_is_private_and_cleanup_is_idempotent() {
        let scratch = JobScratch::create().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                scratch.path().metadata().unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        std::fs::write(scratch.path().join("session"), "fixture").unwrap();
        scratch.cleanup().unwrap();
        scratch.cleanup().unwrap();
        assert!(!scratch.path().exists());
    }

    #[test]
    fn scratch_replacement_is_never_removed() {
        let scratch = JobScratch::create().unwrap();
        let holding = tempfile::tempdir_in(scratch.path().parent().unwrap()).unwrap();
        let moved = holding.path().join("moved");
        std::fs::rename(scratch.path(), &moved).unwrap();
        assert!(scratch.cleanup().is_err());
        std::fs::create_dir(scratch.path()).unwrap();
        assert!(scratch.cleanup().is_err());
        assert!(scratch.path().is_dir());
        std::fs::remove_dir(scratch.path()).unwrap();
        std::fs::rename(moved, scratch.path()).unwrap();
        scratch.cleanup().unwrap();
    }
}
