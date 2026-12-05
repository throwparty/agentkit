use std::time::Instant;

use crate::metadata_store::{self, LoadedSandbox, StoredSandbox};
use crate::orchestrator::error::contract_error;
use crate::orchestrator::outcome::Performed;
use crate::provision::StepOutcome;
use crate::provision::prepare::{self, PrepareContext, SystemRunner};
use crate::sandbox::contract::{
    CreateMode, CreateRequest, Error, RequestedPort, ResolvedStep, SandboxRecord, SandboxStatus,
    Workspace, WorkspaceBinding,
};
use crate::sandbox::selected::Selected;

use super::HOST_PREPARE_BUDGET;
use super::Sandboxes;
use super::refs::{log_refusal, preparation_failure, step_refusal};

impl Sandboxes {
    /// Create a sandbox, or repair one whose compute is missing.
    pub async fn create(&self, name: &str) -> Result<Performed<SandboxRecord>, Error> {
        let name = self.valid_name(name)?;
        let _lock = self.acquire_lock(&name, "create").await?;
        if let Some(loaded) = metadata_store::load_sandbox_at(&self.records_dir, &name)? {
            match loaded {
                LoadedSandbox::Current(stored) => {
                    let selected = self.select_for(&stored.sandbox, "create a sandbox").await?;
                    let inspection = selected.core().inspect(&stored.sandbox).await?;
                    if inspection.status == SandboxStatus::Missing {
                        let recovery = self.repair_locked(&name, &selected).await?;
                        let stored = self.stored(&name)?;
                        return Ok(Performed::repaired(stored.sandbox, recovery));
                    }
                    return Err(Error::Conflict { name });
                }
                LoadedSandbox::Corrupt { path, reason } => {
                    return Err(Error::failed(format!(
                        "sandbox '{name}' has an unreadable record at {}: {reason}",
                        path.display()
                    )));
                }
            }
        }

        let binding = self.configured_binding()?;
        let selected = self.selected_for_operation("create a sandbox").await?;
        let provision = self.resolve_provision(&name, &selected).await?;

        tracing::info!(sandbox = %name, project = %self.project_slug, "creating the branch");
        let prepared = self.vcs.prepare(&name).map_err(contract_error)?;
        let branch_name = prepared.workspace.branch().to_string();
        let masked_paths = self.vcs.masked_paths(&prepared.workspace);

        // A copy is materialised into a temporary directory; a bound workspace
        // is the host directory the VCS owns.
        let staged = match binding {
            WorkspaceBinding::Copied => match self.materialise(&prepared) {
                Ok(staged) => Some(staged),
                Err(error) => {
                    if let Err(cleanup) = self.vcs.delete_branch(&name) {
                        tracing::warn!(sandbox = %name, %cleanup, "the branch may remain after a failed create");
                    }
                    return Err(error.into());
                }
            },
            WorkspaceBinding::Bound => None,
        };

        let workspace = match &staged {
            Some(staged) => Workspace::copied(staged.path().to_path_buf()),
            None => match self.vcs.bound_root(&prepared.workspace) {
                Ok(root) => Workspace::bound(root, masked_paths),
                Err(error) => {
                    if let Err(cleanup) = self.vcs.delete_branch(&name) {
                        tracing::warn!(sandbox = %name, %cleanup, "the branch may remain after a failed create");
                    }
                    return Err(contract_error(error));
                }
            },
        };

        workspace.validate()?;
        let request = CreateRequest {
            name: name.to_string(),
            project_slug: self.project_slug.clone(),
            workspace,
            provision,
            forward_bind: self.config.forwarding.bind.clone(),
            ports: self
                .config
                .ports
                .iter()
                .map(|port| RequestedPort {
                    name: port.name.clone(),
                    target: port.target,
                })
                .collect(),
            mode: CreateMode::Fresh,
        };

        tracing::info!(
            sandbox = %name,
            backend = %selected.name(),
            "creating the sandbox"
        );
        let record = match selected.core().create(&request).await {
            Ok(record) => record,
            Err(error) => {
                if let Err(cleanup) = self.vcs.delete_branch(&name) {
                    tracing::warn!(sandbox = %name, %cleanup, "the branch may remain after a failed create");
                }
                return Err(error);
            }
        };

        let stored = StoredSandbox {
            sandbox: record.clone(),
            branch_name,
            remote: self.remote(),
            binding: Some(binding),
            vcs: Some(self.tool().to_string()),
            merge: None,
            resolution: None,
            restore: None,
        };

        if let Err(error) =
            metadata_store::store_sandbox_at(&self.records_dir, &stored.sandbox.name, &stored)
        {
            if let Err(cleanup) = selected.core().delete(&record).await {
                tracing::warn!(sandbox = %name, %cleanup, "the compute may remain after a record-store failure");
            }
            if let Err(cleanup) = self.vcs.delete_branch(&name) {
                tracing::warn!(sandbox = %name, %cleanup, "the branch may remain after a record-store failure");
            }
            return Err(error);
        }

        Ok(Performed::fresh(record))
    }

    /// Resolve the provisioning sequence for a create or a repair.
    pub(super) async fn resolve_provision(
        &self,
        sandbox: &str,
        selected: &Selected,
    ) -> Result<Vec<ResolvedStep>, Error> {
        let support = selected.core().contribution_support();
        let outcomes =
            match crate::provision::preflight_steps(&self.config, selected.name(), &support) {
                Ok(outcomes) => outcomes,
                Err(error) => {
                    tracing::warn!(
                        sandbox = %sandbox,
                        backend = %selected.name(),
                        class = %error.class().as_str(),
                        %error,
                        "provisioning refused before create"
                    );
                    return Err(error);
                }
            };

        let project_root = std::env::current_dir()
            .map_err(|error| Error::failed(format!("could not read the project root: {error}")))?;
        let mut provision = Vec::with_capacity(outcomes.len());
        for outcome in outcomes {
            let planned = match outcome {
                StepOutcome::Resolved(planned) => planned,
                StepOutcome::Failed(failure) => {
                    log_refusal(sandbox, selected.name(), &failure);
                    return Err(Error::Provisioning { failure });
                }
            };
            if let Some(failure) = step_refusal(
                &self.config,
                &self.project_slug,
                selected.name(),
                &planned.step,
                planned.description.requires_consent,
            ) {
                log_refusal(sandbox, selected.name(), &failure);
                return Err(Error::Provisioning {
                    failure: Box::new(failure),
                });
            }

            let step = planned.step.clone();
            let root = project_root.clone();
            let store_view = self.config.store_view;
            let deadline = Instant::now() + HOST_PREPARE_BUDGET;
            let prepared = tokio::task::spawn_blocking(move || {
                // The runner enforces the deadline per command and reaps what it
                // kills, so a timeout here would not leave the task running.
                let runner = SystemRunner::with_deadline(deadline);
                prepare::prepare(
                    &step,
                    &PrepareContext {
                        project_root: &root,
                        store_view,
                        runner: &runner,
                    },
                )
            })
            .await
            .map_err(|error| Error::failed(format!("host preparation task failed: {error}")))?
            .map_err(|error| preparation_failure(selected.name(), &planned.step, error))?;

            provision.push(ResolvedStep {
                identity: planned.step.identity.clone(),
                kind: planned.step.kind.clone(),
                placement: planned.description.placement,
                sandbox: prepared.sandbox,
                contributions: prepared.contributions,
            });
        }
        tracing::info!(
            sandbox = %sandbox,
            backend = %selected.name(),
            steps = ?provision.iter().map(ResolvedStep::identity).collect::<Vec<_>>(),
            "resolved the provisioning sequence"
        );
        Ok(provision)
    }
}
