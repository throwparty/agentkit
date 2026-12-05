//! The refs a jj sandbox owns, and the revisions they record.

use crate::vcs::{Error, Revision, Vcs, Workspace};

use super::JjVcs;
use super::ops;

impl JjVcs {
    /// Publish through Git's compare-and-swap, then make jj observe and verify
    /// the landed revision. Repeating an already landed publish is a no-op.
    pub(super) fn update_shared_ref(
        &self,
        reference: &str,
        new: &str,
        expected: &str,
    ) -> Result<(), Error> {
        self.sync_bookmarks()?;
        let current = ops::git(self.runner(), &self.root, &["rev-parse", reference])?;
        if current == new {
            return Ok(());
        }
        ops::git_update_ref(self.runner(), &self.root, reference, new, expected)?;
        self.sync_bookmarks().map_err(|error| Error::Backend {
            operation: "reconcile a published jj bookmark".to_string(),
            message: format!(
                "{reference} may already name {new}; retry the operation to reconcile Git and jj: {error}"
            ),
        })
    }

    pub(super) fn write_synced(&self, sandbox: &str, revision: &str) -> Result<(), Error> {
        ops::git(
            self.runner(),
            &self.root,
            &["update-ref", &synced_ref(sandbox), revision],
        )?;
        Ok(())
    }

    pub(super) fn write_sandbox(&self, sandbox: &str, revision: &str) -> Result<(), Error> {
        ops::git(
            self.runner(),
            &self.root,
            &["update-ref", &sandbox_ref(sandbox), revision],
        )?;
        Ok(())
    }

    pub(super) fn read_sandbox(&self, sandbox: &str) -> Result<Revision, Error> {
        Ok(Revision::new(ops::git(
            self.runner(),
            &self.root,
            &["rev-parse", &sandbox_ref(sandbox)],
        )?))
    }

    pub(super) fn read_legacy_sandbox(&self, sandbox: &str) -> Result<Revision, Error> {
        Ok(Revision::new(ops::git(
            self.runner(),
            &self.root,
            &["rev-parse", &legacy_sandbox_ref(sandbox)],
        )?))
    }

    /// Read or migrate the saved revision while the caller holds the clone lock.
    pub(super) fn sandbox_tip_locked(&self, workspace: &Workspace) -> Result<Revision, Error> {
        let sandbox = sandbox_of(workspace);
        match self.read_sandbox(sandbox) {
            Ok(revision) => Ok(revision),
            Err(_) => {
                if let Ok(saved) = self.read_legacy_sandbox(sandbox) {
                    self.write_sandbox(sandbox, saved.as_str())?;
                    ops::git(
                        self.runner(),
                        &self.root,
                        &["update-ref", "-d", &legacy_sandbox_ref(sandbox)],
                    )?;
                    return Ok(saved);
                }
                let target = self.workspace(sandbox);
                if target.is_dir() {
                    let saved = self.working_copy_tip(workspace)?;
                    self.write_sandbox(sandbox, saved.as_str())?;
                    Ok(saved)
                } else {
                    Err(Error::NotFound {
                        name: sandbox.to_string(),
                    })
                }
            }
        }
    }

    /// Remove the bookkeeping refs a sandbox owns.
    pub(super) fn delete_refs(&self, sandbox: &str) {
        for reference in [
            synced_ref(sandbox),
            sandbox_ref(sandbox),
            legacy_sandbox_ref(sandbox),
        ] {
            let _ = ops::git(self.runner(), &self.root, &["update-ref", "-d", &reference]);
        }
    }
}
pub(super) fn branch_name(sandbox: &str) -> String {
    format!("litterbox/{sandbox}")
}

pub(super) fn synced_ref(sandbox: &str) -> String {
    format!("refs/litterbox/synced/{sandbox}")
}

/// The saved sandbox revision, kept apart from the workspace's mutable `@`.
pub(super) fn sandbox_ref(sandbox: &str) -> String {
    format!("refs/litterbox/workspaces/{sandbox}")
}

pub(super) fn legacy_sandbox_ref(sandbox: &str) -> String {
    format!("refs/litterbox/sandbox/{sandbox}")
}

pub(super) fn sandbox_of(workspace: &Workspace) -> &str {
    workspace
        .branch()
        .as_str()
        .strip_prefix("litterbox/")
        .unwrap_or_else(|| workspace.branch().as_str())
}
