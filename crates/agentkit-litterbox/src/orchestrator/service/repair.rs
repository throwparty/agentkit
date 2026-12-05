use crate::metadata_store::{self, StoredSandbox};
use crate::orchestrator::error::{contract_error, pending_restore_error};
use crate::orchestrator::outcome::Recovery;
use crate::sandbox::contract::{
    CreateMode, CreateRequest, Error, SandboxStatus, Workspace, WorkspaceBinding,
};
use crate::sandbox::selected::Selected;
use crate::vcs::{Error as VcsError, Workspace as VcsWorkspace};

use super::refs::{port, sandbox_ref};
use super::{PausedPolicy, Sandboxes};

impl Sandboxes {
    pub(super) async fn repair_locked(
        &self,
        name: &str,
        selected: &Selected,
    ) -> Result<Recovery, Error> {
        let stored = self.stored(name)?;
        let name = stored.sandbox.name.clone();
        if let Some(pending) = &stored.restore {
            return Err(pending_restore_error(&name, pending));
        }

        let inspection = selected.core().inspect(&stored.sandbox).await?;
        match inspection.status {
            SandboxStatus::Active => {
                return Ok(Recovery {
                    sandbox: name.to_string(),
                    from: SandboxStatus::Missing,
                    action: "already repaired".to_string(),
                    branch: stored.branch_name.clone(),
                    source: "sandbox".to_string(),
                    fallback: None,
                });
            }
            SandboxStatus::Paused => {
                return Err(Error::Paused {
                    name: name.to_string(),
                });
            }
            SandboxStatus::Missing => {}
            other => {
                return Err(Error::failed(format!(
                    "sandbox '{name}' is not missing: {other:?}"
                )));
            }
        }

        let binding = stored.binding();
        let workspace = VcsWorkspace::from_branch(&stored.branch_name);
        let sandbox_ref = sandbox_ref(&stored.branch_name);
        let (materialised, source, fallback) = if stored.resolution.is_some() {
            // The conflict lives in the working copy, not in the saved ref
            // (which is still `ours` on jj).
            match self.vcs.working_copy_tip(&workspace) {
                Ok(revision) => (revision, "sandbox".to_string(), None),
                Err(error) => {
                    let shared = self.vcs.tip(&workspace).ok();
                    return Err(Error::Unavailable {
                        backend: selected.name().to_string(),
                        reason: format!(
                            "sandbox '{name}' has an open resolution but its working copy cannot \
                             be read: {error}"
                        ),
                        remedy: self.absent_sandbox_next(&stored, shared.as_ref()),
                    });
                }
            }
        } else {
            match self.vcs.sandbox_tip(&workspace) {
                Ok(revision) => (revision, "sandbox".to_string(), None),
                Err(VcsError::NotFound { .. }) => {
                    if let Some(open) = &stored.resolution {
                        return Err(Error::Unavailable {
                            backend: selected.name().to_string(),
                            reason: format!(
                                "sandbox '{name}' has an open resolution but its sandbox branch is absent; \
                             the revision under resolution is not addressable"
                            ),
                            remedy: format!(
                                "restore {sandbox_ref} at {} from the reflog or operation log, or run \
                             `litterbox delete {name}` with the flags its refusal names and create it again",
                                open.ours
                            ),
                        });
                    }
                    match self.vcs.tip(&workspace) {
                        Ok(revision) => {
                            if self
                                .vcs
                                .conflicts(&revision)
                                .map_err(contract_error)?
                                .is_empty()
                            {
                                (
                                    revision,
                                    "shared".to_string(),
                                    Some(self.shared_fallback_note(&stored)),
                                )
                            } else {
                                let synced = self.vcs.synced(&workspace).map_err(contract_error)?;
                                (
                                synced,
                                "shared".to_string(),
                                Some(
                                    "the shared branch is conflicted; materialised from the last \
                                     synced revision. Resolve the shared branch before adopting it."
                                        .to_string(),
                                ),
                            )
                            }
                        }
                        Err(VcsError::NotFound { .. }) => {
                            return Err(Error::Unavailable {
                                backend: selected.name().to_string(),
                                reason: format!(
                                    "sandbox '{name}' has neither a shared nor a sandbox branch; \
                                 its durable half is gone"
                                ),
                                remedy: format!(
                                    "run `litterbox delete {name}` with the flags its refusal names and create it again"
                                ),
                            });
                        }
                        Err(error) => return Err(contract_error(error)),
                    }
                }
                Err(error) => return Err(contract_error(error)),
            }
        };

        // The record decides how the workspace is presented, so a
        // configuration change affects only new sandboxes.
        //
        // A bound backend's host directory can be gone while the branch and
        // record survive; recreate it at the chosen revision before compute is
        // asked to bind it.
        self.vcs
            .restore_workspace(&workspace, &materialised)
            .map_err(contract_error)?;
        let masked_paths = self.vcs.masked_paths(&workspace);
        let staged = match binding {
            WorkspaceBinding::Copied => {
                let staged = self.staging_dir("repair-")?;
                self.vcs
                    .materialise(&workspace, &materialised, staged.path())
                    .map_err(contract_error)?;
                Some(staged)
            }
            WorkspaceBinding::Bound => None,
        };
        let created = match &staged {
            Some(staged) => Workspace::copied(staged.path().to_path_buf()),
            None => {
                let root = self.vcs.bound_root(&workspace).map_err(contract_error)?;
                Workspace::bound(root, masked_paths)
            }
        };

        created.validate()?;
        let provision = self.resolve_provision(&name, selected).await?;
        let request = CreateRequest {
            name: name.to_string(),
            project_slug: self.project_slug.clone(),
            workspace: created,
            provision,
            forward_bind: self.config.forwarding.bind.clone(),
            ports: self.config.ports.iter().map(port).collect(),
            mode: CreateMode::ReuseExisting,
        };

        tracing::info!(
            sandbox = %name,
            backend = %selected.name(),
            branch = %stored.branch_name,
            "repairing the sandbox"
        );
        let record = selected.core().create(&request).await?;

        // The backend returns a fresh record; keep the branch pairing.
        let updated = StoredSandbox {
            sandbox: record.clone(),
            branch_name: stored.branch_name.clone(),
            remote: stored.remote,
            binding: stored.binding,
            vcs: stored.vcs.clone(),
            merge: stored.merge.clone(),
            resolution: stored.resolution.clone(),
            restore: stored.restore.clone(),
        };
        if let Err(error) =
            metadata_store::store_sandbox_at(&self.records_dir, &updated.sandbox.name, &updated)
        {
            if let Err(stop) = selected.core().stop(&record).await {
                tracing::warn!(sandbox = %name, %stop, "the new compute could not be stopped after a record-store failure");
            }
            return Err(Error::failed(format!(
                "the repair started compute but the record could not be saved: {error}; \
                 the new compute was stopped and the workspace was left in place"
            )));
        }

        Ok(Recovery {
            sandbox: name.to_string(),
            from: SandboxStatus::Missing,
            action: "created".to_string(),
            branch: stored.branch_name.clone(),
            source,
            fallback,
        })
    }

    /// Establish whether a sandbox is live, refusing or repairing as needed.
    pub async fn ensure_live(
        &self,
        name: &str,
        policy: PausedPolicy,
    ) -> Result<Option<Recovery>, Error> {
        let _lock = self.acquire_lock(name, "ensure-live").await?;
        self.ensure_live_locked(name, policy).await
    }

    /// The liveness check, for callers that already hold the sandbox lock.
    pub(super) async fn ensure_live_locked(
        &self,
        name: &str,
        policy: PausedPolicy,
    ) -> Result<Option<Recovery>, Error> {
        let stored = self.stored(name)?;
        let selected = self.select_for(&stored.sandbox, "use the sandbox").await?;
        let inspection = selected.core().inspect(&stored.sandbox).await?;
        match inspection.status {
            SandboxStatus::Active => Ok(None),
            SandboxStatus::Paused => match policy {
                PausedPolicy::Refuse => Err(Error::Paused {
                    name: name.to_string(),
                }),
                PausedPolicy::Allow => Ok(None),
            },
            SandboxStatus::Missing => {
                let canonical = stored.sandbox.name.clone();
                Ok(Some(self.repair_locked(&canonical, &selected).await?))
            }
            SandboxStatus::Unknown => Err(Error::Unavailable {
                backend: selected.name().to_string(),
                reason: format!("the backend could not report the status of '{name}'"),
                remedy: "run `litterbox list` to see the backend's reason".to_string(),
            }),
            SandboxStatus::Error { reason } => Err(Error::failed(reason)),
        }
    }

    /// Whether deleting `stored` would drop work the shared branch does not have.
    pub(super) fn unmerged(
        &self,
        stored: &StoredSandbox,
        workspace: &VcsWorkspace,
    ) -> Result<bool, Error> {
        if stored.resolution.is_some() || stored.restore.is_some() {
            return Ok(true);
        }
        self.unmerged_refs(workspace)
    }

    /// Whether the sandbox ref holds work the shared ref does not.
    pub(super) fn unmerged_refs(&self, workspace: &VcsWorkspace) -> Result<bool, Error> {
        let sandbox = self.vcs.sandbox_tip(workspace);
        let shared = self.vcs.tip(workspace);
        match (sandbox, shared) {
            (Ok(sandbox), Ok(shared)) => Ok(!self
                .vcs
                .is_ancestor(&sandbox, &shared)
                .map_err(contract_error)?),
            (Ok(_), Err(VcsError::NotFound { .. })) => Ok(true),
            (Err(VcsError::NotFound { .. }), _) => Ok(false),
            (Ok(_), Err(error)) => Err(contract_error(error)),
            (Err(error), _) => Err(contract_error(error)),
        }
    }
}
