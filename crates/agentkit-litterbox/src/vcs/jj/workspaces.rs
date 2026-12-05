//! The jj workspaces a sandbox holds, and the staging state left behind.

use std::path::{Path, PathBuf};

use crate::vcs::Error;

use super::JjVcs;
use super::clone;
use super::ops;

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
            let Some((sandbox, legacy)) = staging_of(name) else {
                continue;
            };
            // An old registration is only ours when its staging directory
            // exists. A live sandbox may legitimately be called
            // `<something>-staging`, and that is its own registration.
            if legacy && !clone::reconcile(&self.root, sandbox).is_dir() {
                continue;
            }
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
            let legacy = legacy_staging_name(&sandbox);
            let outlived =
                sandboxes.is_some_and(|names| !names.iter().any(|name| name == &sandbox));
            if (active.contains(&registration) || active.contains(&legacy)) && !outlived {
                continue;
            }
            remove_path(&entry.path())?;
        }
        Ok(())
    }
}

/// The workspace registration a sandbox's staging state uses.
///
/// `+` cannot appear in a sandbox name, so a sandbox called `demo-staging` is
/// never mistaken for the staging workspace of `demo`.
pub(super) fn staging_name(sandbox: &str) -> String {
    format!("{sandbox}+staging")
}

/// The registration older versions used, kept for migration.
fn legacy_staging_name(sandbox: &str) -> String {
    format!("{sandbox}-staging")
}

/// The sandbox a registration stages, and whether it uses the legacy name.
fn staging_of(name: &str) -> Option<(&str, bool)> {
    if let Some(sandbox) = name.strip_suffix("+staging") {
        return Some((sandbox, false));
    }
    if let Some(sandbox) = name.strip_suffix("-staging") {
        return Some((sandbox, true));
    }
    None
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

#[cfg(test)]
mod tests {
    use super::{legacy_staging_name, staging_name, staging_of};

    #[test]
    fn a_sandbox_named_like_staging_is_not_a_staging_registration() {
        assert_eq!(staging_name("demo"), "demo+staging");
        assert_ne!(staging_name("demo"), legacy_staging_name("demo"));
        assert_eq!(staging_of("demo+staging"), Some(("demo", false)));
        assert_eq!(staging_of("demo-staging"), Some(("demo", true)));
        assert_eq!(staging_of("demo"), None);
    }
}
