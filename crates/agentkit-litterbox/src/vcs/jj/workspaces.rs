//! The jj workspaces a sandbox holds, and the staging state left behind.

use std::path::{Path, PathBuf};

use crate::vcs::Error;

use super::clone;
use super::ops;
use super::JjVcs;

impl JjVcs {
    pub(super) fn workspace(&self, sandbox: &str) -> PathBuf {
        clone::workspace(&self.root, sandbox)
    }

    /// Forget and remove staging state that cannot be a live merge. When the
    /// sandbox list is supplied, staging for a deleted sandbox is also stale.
    pub(super) fn clean_staging(&self, sandboxes: Option<&[String]>) -> Result<(), Error> {
        let dir = self.root.join("reconcile");
        let registered = ops::workspaces(self.runner(), &self.root)?;
        let mut active: std::collections::HashSet<String> = registered.iter().cloned().collect();
        for name in &registered {
            let Some(sandbox) = name.strip_suffix("-staging") else {
                continue;
            };
            let path = clone::reconcile(&self.root, sandbox);
            let outlived = sandboxes.is_some_and(|names| !names.iter().any(|name| name == sandbox));
            if !path.is_dir() || outlived {
                ops::jj_ok(self.runner(), &self.root, &["workspace", "forget", name])?;
                active.remove(name);
            }
        }

        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(Error::Io(error)),
        };
        for entry in entries {
            let entry = entry.map_err(Error::Io)?;
            let Ok(sandbox) = entry.file_name().into_string() else {
                continue;
            };
            let registration = staging_name(&sandbox);
            let outlived =
                sandboxes.is_some_and(|names| !names.iter().any(|name| name == &sandbox));
            if active.contains(&registration) && !outlived {
                continue;
            }
            remove_path(&entry.path())?;
        }
        Ok(())
    }
}

pub(super) fn staging_name(sandbox: &str) -> String {
    format!("{sandbox}-staging")
}

pub(super) fn remove_path(path: &Path) -> Result<(), Error> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::Io(error)),
    };
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        std::fs::remove_dir_all(path).map_err(Error::Io)
    } else {
        std::fs::remove_file(path).map_err(Error::Io)
    }
}
