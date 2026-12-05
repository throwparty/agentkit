use crate::backends;

use crate::metadata_store::{self, LoadedSandbox};
use crate::orchestrator::error::contract_error;
use crate::orchestrator::outcome::{DeleteGuards, Deletion};
use crate::sandbox::contract::{Error, SandboxRecord, SandboxStatus};
use crate::vcs::Error as VcsError;
use crate::vcs::Workspace as VcsWorkspace;

use super::Sandboxes;
use super::refs::{deleted_refs, guard_set, refusal};

impl Sandboxes {
    pub async fn delete(&self, name: &str, guards: DeleteGuards) -> Result<Deletion, Error> {
        let name = self.valid_name(name)?;
        let _lock = self.acquire_lock(&name, "delete").await?;

        match metadata_store::load_sandbox_at(&self.records_dir, &name)? {
            Some(LoadedSandbox::Current(stored)) => {
                self.ensure_tool(&stored)?;
                let workspace = VcsWorkspace::from_branch(&stored.branch_name);
                let staging = self.vcs.staging(&workspace);
                let selected = match self.select_for(&stored.sandbox, "delete the sandbox").await {
                    Ok(selected) => selected,
                    Err(error) => {
                        // Without the backend, compute cannot be determined. The
                        // invalid guard is the only one that can decide it.
                        let unmerged = staging.is_some() || self.unmerged(&stored, &workspace)?;
                        let (needed, unused) = guard_set(guards, false, true, unmerged);
                        if !needed.is_empty() {
                            return Err(Error::Denied {
                                operation: format!("delete sandbox '{name}'"),
                                reason: refusal(
                                    "in a state that cannot be determined",
                                    &stored,
                                    staging.as_deref(),
                                    &needed,
                                ),
                            });
                        }
                        // Forced deletion still has to honour ownership: another
                        // backend's record is not ours to remove.
                        let selected_name = backends::selected_name(&self.config);
                        self.ensure_owned(&stored.sandbox, selected_name, "delete the sandbox")?;
                        match self.vcs.delete_branch(&stored.sandbox.name) {
                            Ok(()) => {}
                            Err(VcsError::NotFound { .. }) => {}
                            Err(error) => return Err(contract_error(error)),
                        }
                        metadata_store::remove_sandbox_at(&self.records_dir, &stored.sandbox.name)?;
                        return Ok(Deletion {
                            record_path: Some(
                                self.records_dir
                                    .join(format!("{}.toml", stored.sandbox.name)),
                            ),
                            state_paths: Vec::new(),
                            branches: deleted_refs(&stored.branch_name),
                            compute_stopped: false,
                            staging,
                            unused,
                            detail: Some(format!("the backend could not be asked: {error}")),
                        });
                    }
                };
                let inspection = selected.core().inspect(&stored.sandbox).await;
                let status = match inspection {
                    Ok(inspection) => inspection.status,
                    Err(error) => SandboxStatus::Error {
                        reason: error.to_string(),
                    },
                };
                let running = matches!(status, SandboxStatus::Active);
                let invalid =
                    matches!(status, SandboxStatus::Unknown | SandboxStatus::Error { .. });
                let unmerged = staging.is_some() || self.unmerged(&stored, &workspace)?;
                let (needed, unused) = guard_set(guards, running, invalid, unmerged);
                if !needed.is_empty() {
                    let state = match &status {
                        SandboxStatus::Active => "active",
                        SandboxStatus::Missing => "missing",
                        SandboxStatus::Unknown | SandboxStatus::Error { .. } => {
                            "in a state that cannot be determined"
                        }
                        SandboxStatus::Paused => "paused",
                    };
                    return Err(Error::Denied {
                        operation: format!("delete sandbox '{name}'"),
                        reason: refusal(state, &stored, staging.as_deref(), &needed),
                    });
                }

                if staging.is_some()
                    && let Err(error) = self.vcs.discard_stage(&workspace)
                {
                    tracing::warn!(sandbox = %name, %error, "the staging workspace may remain");
                }

                tracing::info!(sandbox = %name, backend = %selected.name(), "deleting the sandbox");
                let teardown = selected.core().delete(&stored.sandbox).await?;

                // A branch that is already gone is not a failure. Any other
                // branch error keeps the record so the delete can be retried.
                match self.vcs.delete_branch(&stored.sandbox.name) {
                    Ok(()) => {}
                    Err(VcsError::NotFound { .. }) => {}
                    Err(error) => return Err(contract_error(error)),
                }

                // Pruning is idempotent and VCS-owned. It releases bound
                // workspaces and empty stores without treating jj as a Git mode.
                if let Err(error) = self.vcs.prune() {
                    tracing::warn!(project = %self.project_slug, %error, "project storage may remain");
                }

                metadata_store::remove_sandbox_at(&self.records_dir, &stored.sandbox.name)?;
                Ok(Deletion {
                    record_path: Some(
                        self.records_dir
                            .join(format!("{}.toml", stored.sandbox.name)),
                    ),
                    state_paths: teardown.state_paths,
                    branches: deleted_refs(&stored.branch_name),
                    compute_stopped: teardown.compute_stopped,
                    staging,
                    unused,
                    detail: teardown.detail,
                })
            }
            Some(LoadedSandbox::Corrupt { path, reason }) => {
                let workspace = VcsWorkspace::from_branch(format!("litterbox/{name}"));
                let staging = self.vcs.staging(&workspace);
                let unmerged = staging.is_some() || self.unmerged_refs(&workspace)?;
                let (needed, unused) = guard_set(guards, false, true, unmerged);
                if !needed.is_empty() {
                    return Err(Error::Denied {
                        operation: format!("delete sandbox '{name}'"),
                        reason: format!(
                            "its record is unreadable, so its status and compute cannot be \
                             determined. Pass {} to remove the record, state directory, staging \
                             workspace and branches.",
                            needed.join(" and ")
                        ),
                    });
                }
                if staging.is_some()
                    && let Err(error) = self.vcs.discard_stage(&workspace)
                {
                    tracing::warn!(sandbox = %name, %error, "the staging workspace may remain");
                }
                let (teardown, selection_error) =
                    match self.selected_for_operation("delete the sandbox").await {
                        Ok(selected) => {
                            let record = SandboxRecord {
                                name: name.clone(),
                                backend: selected.name().to_string(),
                                project_slug: self.project_slug.clone(),
                                data: toml::Value::Table(Default::default()),
                            };
                            match selected.core().delete(&record).await {
                                Ok(teardown) => (teardown, None),
                                Err(error) => (
                                    crate::sandbox::contract::Teardown::unknown(error.to_string()),
                                    Some(error.to_string()),
                                ),
                            }
                        }
                        Err(error) => (
                            crate::sandbox::contract::Teardown::unknown(error.to_string()),
                            Some(error.to_string()),
                        ),
                    };
                match self.vcs.delete_branch(&name) {
                    Ok(()) => {}
                    Err(VcsError::NotFound { .. }) => {}
                    Err(error) => return Err(contract_error(error)),
                }
                metadata_store::remove_sandbox_at(&self.records_dir, &name)?;
                Ok(Deletion {
                    record_path: Some(path),
                    state_paths: teardown.state_paths,
                    branches: deleted_refs(&format!("litterbox/{name}")),
                    compute_stopped: teardown.compute_stopped,
                    staging,
                    unused,
                    detail: teardown.detail.or(selection_error).or(Some(reason)),
                })
            }
            None => {
                // No record: the branch may still exist from a crash before the
                // record was written. Remove it; both halves already gone means a
                // retried delete, which succeeds.
                let (_, unused) = guard_set(guards, false, false, false);
                match self.vcs.delete_branch(&name) {
                    Ok(()) => {}
                    Err(VcsError::NotFound { .. }) => {}
                    Err(error) => return Err(contract_error(error)),
                }
                Ok(Deletion {
                    record_path: None,
                    state_paths: Vec::new(),
                    branches: deleted_refs(&format!("litterbox/{name}")),
                    compute_stopped: true,
                    staging: None,
                    unused,
                    detail: None,
                })
            }
        }
    }
}
