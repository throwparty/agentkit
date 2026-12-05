use std::ops::Deref;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tempfile::TempDir;

use crate::domain::SandboxError;
use crate::orchestrator::service::Sandboxes;
use crate::vcs::Prepared;

const LEGACY_STAGING_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

struct FileLock(std::fs::File);

impl FileLock {
    fn exclusive(path: &Path) -> Result<Self, SandboxError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(SandboxError::Io)?;
        }
        let file =
            crate::process::lock_file(path, Duration::from_secs(30)).map_err(SandboxError::Io)?;
        Ok(Self(file))
    }

    fn is_locked(path: &Path) -> Result<bool, SandboxError> {
        let file = match std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(SandboxError::Io(error)),
        };
        // SAFETY: flock operates only on this open descriptor.
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            // SAFETY: this descriptor owns the lock being released.
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
            return Ok(false);
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Ok(true);
        }
        Err(SandboxError::Io(error))
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// A materialisation directory and the owner lock that keeps sweeping from
/// deleting it while the operation is live.
pub(super) struct StagedWorkspace {
    directory: TempDir,
    owner_path: PathBuf,
    _owner: std::fs::File,
}

impl Deref for StagedWorkspace {
    type Target = TempDir;

    fn deref(&self) -> &Self::Target {
        &self.directory
    }
}

impl Drop for StagedWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.owner_path);
    }
}

impl Sandboxes {
    fn project_staging_root(&self) -> PathBuf {
        self.staging_root.clone().unwrap_or_else(|| {
            agentkit_common::data_dir("litterbox")
                .join("staging")
                .join(&self.project_slug)
        })
    }

    /// A directory for a workspace being materialised.
    ///
    /// It lives under Litterbox's data directory, never the system temporary
    /// directory: a cleaner that expunges temporary files must not be able to
    /// take a create or repair out from under a running backend.
    pub(super) fn staging_dir(&self, prefix: &str) -> Result<StagedWorkspace, SandboxError> {
        let root = self.project_staging_root();
        std::fs::create_dir_all(&root).map_err(SandboxError::Io)?;
        Self::sweep_at(&root, SystemTime::now())?;
        let _sweep = FileLock::exclusive(&root.join(".sweep.lock"))?;
        let directory = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(&root)
            .map_err(SandboxError::Io)?;
        let name = directory
            .path()
            .file_name()
            .expect("a staging directory has a name")
            .to_string_lossy()
            .into_owned();
        let owner_path = root.join(".locks").join(format!("{name}.lock"));
        if let Some(parent) = owner_path.parent() {
            std::fs::create_dir_all(parent).map_err(SandboxError::Io)?;
        }
        let owner = crate::process::lock_file(&owner_path, Duration::from_secs(30))
            .map_err(SandboxError::Io)?;
        Ok(StagedWorkspace {
            directory,
            owner_path,
            _owner: owner,
        })
    }

    pub(super) fn materialise(&self, prepared: &Prepared) -> Result<StagedWorkspace, SandboxError> {
        let staged = self.staging_dir("create-")?;
        self.vcs
            .materialise(&prepared.workspace, &prepared.base, staged.path())?;
        Ok(staged)
    }

    fn sweep_at(root: &Path, cutoff: SystemTime) -> Result<(), SandboxError> {
        let _sweep = FileLock::exclusive(&root.join(".sweep.lock"))?;
        let entries = match std::fs::read_dir(root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(SandboxError::Io(error)),
        };
        for entry in entries {
            let entry = entry.map_err(SandboxError::Io)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("create-") && !name.starts_with("repair-") {
                continue;
            }
            let owner = root.join(".locks").join(format!("{name}.lock"));
            if owner.exists() {
                if FileLock::is_locked(&owner)? {
                    continue;
                }
            } else {
                let modified = match entry.metadata().and_then(|metadata| metadata.modified()) {
                    Ok(modified) => modified,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(SandboxError::Io(error)),
                };
                let expired = cutoff
                    .duration_since(modified)
                    .ok()
                    .is_some_and(|age| age >= LEGACY_STAGING_GRACE);
                if !expired {
                    continue;
                }
            }
            remove_path(&entry.path())?;
            let _ = std::fs::remove_file(owner);
        }
        Ok(())
    }
}

fn remove_path(path: &Path) -> Result<(), SandboxError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        // A staged workspace dropping between the sweep's observation and its
        // removal is the outcome the sweep wanted.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(SandboxError::Io(error)),
    };
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        std::fs::remove_dir_all(path).map_err(SandboxError::Io)
    } else {
        std::fs::remove_file(path).map_err(SandboxError::Io)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use tempfile::TempDir;

    use super::LEGACY_STAGING_GRACE;

    use crate::config::Config;
    use crate::orchestrator::service::Sandboxes;
    use crate::sandbox::selected::Selected;
    use crate::testing::{TestBackend, TestVcs};

    fn sandboxes(root: PathBuf) -> Sandboxes {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        Sandboxes::for_test(
            Config::default(),
            Arc::new(TestVcs::new()),
            false,
            "project".to_string(),
            records.path().to_path_buf(),
            Selected::new("test", backend.clone()).with_lifecycle(backend),
        )
        .with_staging_root(root)
    }

    #[test]
    fn sweep_preserves_live_staging_and_removes_unlocked_entries() {
        let parent = TempDir::new().expect("tempdir");
        let root = parent.path().join("staging");
        let sandboxes = sandboxes(root.clone());
        let staged = sandboxes.staging_dir("create-").expect("live staging");
        std::fs::write(staged.path().join("content"), "live").expect("content");
        let stale = root.join("repair-stale");
        std::fs::create_dir_all(&stale).expect("stale");
        let owner = root.join(".locks/repair-stale.lock");
        std::fs::create_dir_all(owner.parent().expect("lock parent")).expect("locks");
        std::fs::write(&owner, "").expect("unlocked marker");

        Sandboxes::sweep_at(&root, SystemTime::now()).expect("sweep");
        assert!(staged.path().join("content").exists());
        assert!(!stale.exists());
        let live_path = staged.path().to_path_buf();
        let live_owner = root.join(".locks").join(format!(
            "{}.lock",
            live_path.file_name().expect("name").to_string_lossy()
        ));
        drop(staged);
        assert!(!live_path.exists());
        assert!(!live_owner.exists());
    }

    #[test]
    fn sweep_applies_the_legacy_grace_period() {
        let parent = TempDir::new().expect("tempdir");
        let root = parent.path().join("staging");
        std::fs::create_dir_all(root.join("create-legacy")).expect("legacy");
        std::fs::create_dir_all(root.join("unrelated")).expect("unrelated");

        Sandboxes::sweep_at(&root, SystemTime::now()).expect("recent sweep");
        assert!(root.join("create-legacy").exists());
        Sandboxes::sweep_at(
            &root,
            SystemTime::now() + LEGACY_STAGING_GRACE + Duration::from_secs(1),
        )
        .expect("expired sweep");
        assert!(!root.join("create-legacy").exists());
        assert!(root.join("unrelated").exists());
    }

    #[test]
    fn allocation_sweeps_before_creating_staging() {
        let parent = TempDir::new().expect("tempdir");
        let root = parent.path().join("staging");
        std::fs::create_dir_all(root.join("repair-dead")).expect("dead");
        std::fs::create_dir_all(root.join(".locks")).expect("locks");
        std::fs::write(root.join(".locks/repair-dead.lock"), "").expect("marker");
        let sandboxes = sandboxes(root.clone());

        let staged = sandboxes.staging_dir("create-").expect("allocation");
        assert!(!root.join("repair-dead").exists());
        assert!(staged.path().exists());
    }

    #[test]
    fn a_vanished_staging_path_is_already_swept() {
        let root = TempDir::new().expect("tempdir");
        super::remove_path(&root.path().join("gone")).expect("a missing path is swept");
    }
}
