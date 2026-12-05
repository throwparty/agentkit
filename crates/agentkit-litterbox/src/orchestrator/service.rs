use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::backends;
use crate::config::Config;
use crate::domain::SandboxError;
use crate::metadata_store::{self, LoadedSandbox, StoredSandbox};
use crate::orchestrator::history::{HistoryReport, HistoryRestore, RestoreFlags};
use crate::orchestrator::lock;
use crate::orchestrator::outcome::{
    DeleteGuards, Deletion, InspectionReport, Performed, Recovery, SourceStatus, StagedMerge,
};
use crate::orchestrator::reconcile::Reconciler;
pub use crate::orchestrator::record::{
    RecordedSource, recorded_tool, recorded_tool_in, resolve_project_slug,
};
pub use crate::orchestrator::report::Report;
use crate::orchestrator::report::{finalize_report, source_state};
use crate::orchestrator::resolve::{
    Resolved, Resolver, refuse_while_publishing, require_cas_facts,
};
use crate::orchestrator::restore::{Restorer, pending_restore_error};
use crate::orchestrator::source::Action;
use crate::provision::StepOutcome;
use crate::provision::kind::KindDescription;
use crate::provision::prepare::{self, PrepareContext, PrepareError, SystemRunner};
use crate::sandbox::contract::{
    ContributionSupport, CreateMode, CreateRequest, Error, Execution, Forward, Inspection,
    ProvisionStep, ProvisioningClass, ProvisioningFailure, RequestedPort, ResolvedStep,
    SandboxRecord, SandboxStatus, Workspace, WorkspaceBinding,
};
use crate::sandbox::selected::Selected;
use crate::vcs::{
    Error as VcsError, Finished, Report as VcsReport, Revision, Staged, Vcs,
    Workspace as VcsWorkspace,
};
use futures_util::StreamExt;
/// How long host preparation may take before its commands are killed and
/// reaped. Preparation runs before a backend's create budget starts, so it
/// carries its own.
const HOST_PREPARE_BUDGET: Duration = Duration::from_secs(30 * 60);

/// Sandboxes in one project, coordinated across SCM, a backend and the store.
pub struct Sandboxes {
    config: Config,
    pub(super) vcs: Arc<dyn Vcs>,
    source: RecordedSource,
    binding: Option<WorkspaceBinding>,
    pub(super) project_slug: String,
    records_dir: std::path::PathBuf,
    lock_policy: lock::Policy,
    lock_observer: Option<lock::Observer>,
    fixed: Option<Selected>,
    /// Where materialised workspaces are staged, when a test overrides it.
    pub(super) staging_root: Option<PathBuf>,
}

/// What a project's sandboxes currently look like.
#[derive(Clone, Debug, Default)]
pub struct Listing {
    /// Records written by this version.
    pub sandboxes: Vec<SandboxRecord>,
    /// The source state of each current record, from the stored merge and
    /// resolution: `clean`, `diverged` or `resolving`.
    pub sources: BTreeMap<String, String>,
    /// Records that cannot be read, with the reason.
    pub corrupt: Vec<String>,
    /// Branches with no record: compute the orchestrator cannot address.
    pub orphans: Vec<String>,
    /// Why branches could not be enumerated, when they could not.
    pub branch_error: Option<String>,
}

/// Whether an operation may proceed while the sandbox is paused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PausedPolicy {
    /// The operation joins or otherwise runs work; refuse it.
    Refuse,
    /// The operation does not join; proceed.
    Allow,
}

impl Sandboxes {
    /// Build an orchestrator over an explicit backend.
    pub fn with_vcs(
        config: Config,
        vcs: Arc<dyn Vcs>,
        source: RecordedSource,
        binding: Option<WorkspaceBinding>,
    ) -> Result<Self, SandboxError> {
        let project_slug = resolve_project_slug(&config)?;
        let records_dir = metadata_store::directory(&project_slug);

        if let RecordedSource::Unsupported { tool } = &source {
            return Err(SandboxError::Config(format!(
                "the VCS tool '{tool}' has no backend; only `git` and `jj` are implemented"
            )));
        }
        Ok(Self {
            config,
            vcs,
            source,
            binding,
            project_slug,
            records_dir,
            lock_policy: lock::Policy::default(),
            lock_observer: None,
            fixed: None,
            staging_root: None,
        })
    }

    /// The workspace binding this machine configured, if any.
    ///
    /// `None` means no section chose one, and `create` refuses rather than
    /// defaulting.
    pub fn binding(&self) -> Option<WorkspaceBinding> {
        self.binding
    }

    /// The VCS tool this orchestrator was built for.
    pub fn tool(&self) -> &str {
        self.source.tool()
    }

    /// The complete source this orchestrator serves.
    pub fn source(&self) -> &RecordedSource {
        &self.source
    }

    /// Whether newly persisted Git branches live in the project's bare clone.
    fn remote(&self) -> bool {
        match &self.source {
            RecordedSource::Git { mode } => *mode == crate::domain::ScmMode::Remote,
            RecordedSource::Jj => false,
            RecordedSource::Unsupported { .. } => false,
        }
    }

    /// Build an orchestrator over an explicit record directory and backend,
    /// so its rollback and refusal paths can be tested without a repository
    /// or a daemon.
    #[cfg(test)]
    pub fn for_test(
        config: Config,
        vcs: Arc<dyn Vcs>,
        remote: bool,
        project_slug: String,
        records_dir: std::path::PathBuf,
        fixed: Selected,
    ) -> Self {
        Self {
            config,
            vcs,
            source: RecordedSource::Git {
                mode: if remote {
                    crate::domain::ScmMode::Remote
                } else {
                    crate::domain::ScmMode::Direct
                },
            },
            // Tests model a machine that configured its workspace; a test
            // about the missing key clears it with `with_binding`.
            binding: Some(WorkspaceBinding::Copied),
            project_slug,
            records_dir,
            lock_policy: lock::Policy::default(),
            lock_observer: None,
            fixed: Some(fixed),
            staging_root: None,
        }
    }

    /// Select the source a test orchestrator serves.
    #[cfg(test)]
    pub fn with_source(mut self, source: RecordedSource) -> Self {
        self.source = source;
        self
    }

    /// Point a composed backend at isolated records and test compute.
    #[cfg(test)]
    pub fn with_test_context(mut self, records_dir: PathBuf, fixed: Selected) -> Self {
        self.records_dir = records_dir;
        self.fixed = Some(fixed);
        self
    }

    /// Set or clear the configured binding, for tests about the refusal paths.
    #[cfg(test)]
    pub fn with_binding(mut self, binding: Option<WorkspaceBinding>) -> Self {
        self.binding = binding;
        self
    }

    /// Inject lock timing for deterministic contention tests.
    #[cfg(test)]
    pub(crate) fn with_lock_policy(mut self, policy: lock::Policy) -> Self {
        self.lock_policy = policy;
        self
    }

    /// Observe lock events without installing global tracing state.
    #[cfg(test)]
    pub(crate) fn with_lock_observer(mut self, observer: lock::Observer) -> Self {
        self.lock_observer = Some(observer);
        self
    }

    /// Put staged workspaces under `root` instead of the data directory.
    #[cfg(test)]
    pub fn with_staging_root(mut self, root: PathBuf) -> Self {
        self.staging_root = Some(root);
        self
    }

    /// The project these sandboxes belong to.
    pub fn project_slug(&self) -> &str {
        &self.project_slug
    }

    /// The directory this project's records live in.
    pub fn records_dir(&self) -> &Path {
        &self.records_dir
    }

    async fn acquire_lock(
        &self,
        name: &str,
        operation: &'static str,
    ) -> Result<lock::Guard, Error> {
        let name = self.valid_name(name)?;
        lock::acquire_with_policy_for(
            &self.records_dir,
            &name,
            operation,
            self.lock_policy,
            self.lock_observer.clone(),
        )
        .await
    }

    /// The binding this create will use.
    ///
    /// A missing key is a configuration error rather than a default, and a
    /// combination the VCS cannot honour is refused before anything is made.
    fn configured_binding(&self) -> Result<WorkspaceBinding, Error> {
        let Some(binding) = self.binding else {
            return Err(Error::Misconfigured {
                message: format!(
                    "no workspace binding is configured; set `binding = 'copied'` or \
                     `binding = 'bound'` under [vcs.{}] in \
                     .agentkit/litterbox/config.local.toml",
                    self.tool()
                ),
            });
        };

        if !self.vcs.capabilities().bindings.honours(binding) {
            return Err(Error::Misconfigured {
                message: format!(
                    "the configured workspace binding '{}' is not one this VCS can honour; \
                     set `binding = 'copied'` under [vcs.{}] in \
                     .agentkit/litterbox/config.local.toml, or select a VCS that binds",
                    binding.as_str(),
                    self.tool()
                ),
            });
        }

        Ok(binding)
    }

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
            ports: self.config.ports.iter().map(port).collect(),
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
    async fn resolve_provision(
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

    /// The repair body, for callers that already hold the sandbox lock.
    async fn repair_locked(&self, name: &str, selected: &Selected) -> Result<Recovery, Error> {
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
    async fn ensure_live_locked(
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
    fn unmerged(&self, stored: &StoredSandbox, workspace: &VcsWorkspace) -> Result<bool, Error> {
        if stored.resolution.is_some() || stored.restore.is_some() {
            return Ok(true);
        }
        self.unmerged_refs(workspace)
    }

    /// Whether the sandbox ref holds work the shared ref does not.
    fn unmerged_refs(&self, workspace: &VcsWorkspace) -> Result<bool, Error> {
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

    /// Delete a sandbox: compute first, then the branch, each half idempotent.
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

    /// Run a command in a sandbox.
    pub async fn exec(
        &self,
        name: &str,
        command: &[String],
    ) -> Result<Performed<Execution>, Error> {
        let name = self.valid_name(name)?;
        let _lock = self.acquire_lock(&name, "exec").await?;
        refuse_while_publishing(self.stored(&name)?.resolution.as_ref(), "run a command")?;
        let recovery = self.ensure_live_locked(&name, PausedPolicy::Refuse).await?;
        let stored = self.stored(&name)?;
        let selected = self.select_for(&stored.sandbox, "run a command").await?;
        let reconciler = Reconciler::new(&self.vcs, &stored, &selected, &self.records_dir);
        let before = reconciler.before(Action::Tool).await?;

        let result = selected.core().exec(&stored.sandbox, command).await;
        match &result {
            Ok(execution) => {
                tracing::info!(sandbox = %name, exit_code = execution.exit_code, "command finished");
            }
            Err(error) => {
                tracing::error!(sandbox = %name, %error, "command failed");
            }
        }
        let value = result?;
        let dropped = before.dropped;
        match reconciler
            .after("litterbox: snapshot after a command")
            .await
        {
            Ok(mut reconciled) => {
                if reconciled.dropped.is_none() {
                    reconciled.dropped = dropped;
                }
                Ok(Performed::fresh(value)
                    .or_recovery(recovery)
                    .with_reconciliation(reconciled))
            }
            Err(error) => {
                // The command already ran. Failing here would discard its
                // output and invite the caller to run it a second time.
                tracing::warn!(
                    sandbox = %name,
                    %error,
                    "the command finished but its snapshot failed"
                );
                Ok(Performed::fresh(value)
                    .or_recovery(recovery)
                    .with_recording_error(error.to_string()))
            }
        }
    }

    /// Describe a sandbox.
    pub async fn inspect(&self, name: &str) -> Result<Inspection, Error> {
        let stored = self.stored(name)?;
        let selected = self
            .select_for(&stored.sandbox, "inspect the sandbox")
            .await?;
        selected.core().inspect(&stored.sandbox).await
    }

    /// The path the sandbox sees its workspace at.
    pub async fn workspace(&self, name: &str) -> Result<String, Error> {
        Ok(self.inspect(name).await?.workspace)
    }

    /// The program and leading arguments that evaluate a shell string in the
    /// sandbox.
    pub async fn shell(&self, name: &str) -> Result<Vec<String>, Error> {
        let stored = self.stored(name)?;
        let selected = self.select_for(&stored.sandbox, "run a command").await?;
        selected.core().shell(&stored.sandbox)
    }

    /// Pause a sandbox, when its mechanism can.
    pub async fn pause(&self, name: &str) -> Result<(), Error> {
        let name = self.valid_name(name)?;
        let _lock = self.acquire_lock(&name, "pause").await?;
        let stored = self.stored(&name)?;
        self.pause_stored(&stored).await
    }

    /// Resume a paused sandbox, when its mechanism can.
    pub async fn resume(&self, name: &str) -> Result<(), Error> {
        let name = self.valid_name(name)?;
        let _lock = self.acquire_lock(&name, "resume").await?;
        let stored = self.stored(&name)?;
        let selected = self.select_for(&stored.sandbox, "resume").await?;
        let lifecycle = selected.lifecycle_or_unsupported("resume")?;
        lifecycle.resume(&stored.sandbox).await
    }

    async fn pause_stored(&self, stored: &StoredSandbox) -> Result<(), Error> {
        let selected = self.select_for(&stored.sandbox, "pause").await?;
        let lifecycle = selected.lifecycle_or_unsupported("pause")?;
        lifecycle.pause(&stored.sandbox).await
    }

    /// Every sandbox in this project, records first.
    pub fn list(&self) -> Result<Listing, Error> {
        let mut listing = Listing::default();
        let mut seen = BTreeSet::new();

        for entry in metadata_store::entries_in(&self.records_dir) {
            match entry.loaded {
                Ok(LoadedSandbox::Current(stored)) => {
                    if stored.vcs() == self.tool() {
                        seen.insert(entry.name.clone());
                    }
                    listing.sources.insert(
                        stored.sandbox.name.clone(),
                        source_state(&stored, None).to_string(),
                    );
                    listing.sandboxes.push(stored.sandbox);
                }
                Ok(LoadedSandbox::Corrupt { path, reason }) => {
                    seen.insert(entry.name.clone());
                    listing
                        .corrupt
                        .push(format!("{}: {reason} ({})", entry.name, path.display()));
                }
                Err(error) => {
                    seen.insert(entry.name.clone());
                    listing.corrupt.push(format!("{}: {error}", entry.name));
                }
            }
        }

        match self.vcs.sandboxes() {
            Ok(branches) => {
                for branch in branches {
                    if !seen.contains(&branch) {
                        listing.orphans.push(branch);
                    }
                }
            }
            Err(error) => listing.branch_error = Some(error.to_string()),
        }

        listing
            .sandboxes
            .sort_by(|left, right| left.name.cmp(&right.name));
        listing.corrupt.sort();
        listing.orphans.sort();
        Ok(listing)
    }

    /// Pause every sandbox in this project, skipping any that have gone.
    pub async fn pause_listed(&self) -> Result<crate::orchestrator::PauseSummary, Error> {
        let mut names: Vec<String> = self
            .list()?
            .sandboxes
            .into_iter()
            .map(|record| record.name)
            .collect();
        names.sort();

        let mut summary = crate::orchestrator::PauseSummary::default();
        for name in names {
            let guard = match self.acquire_lock(&name, "bulk-pause").await {
                Ok(guard) => guard,
                Err(error @ Error::Locked { .. }) => {
                    tracing::warn!(sandbox = %name, %error, "the sandbox could not be paused");
                    summary.failures.push(format!("{name}: {error}"));
                    continue;
                }
                Err(error) => return Err(error),
            };

            // The enumeration is only a list of names. Reload the record and
            // revalidate ownership while holding this name's guard.
            let stored = match self.stored(&name) {
                Ok(stored) => stored,
                Err(error) => {
                    drop(guard);
                    if error.is_not_found() {
                        summary.skipped += 1;
                    } else {
                        tracing::warn!(sandbox = %name, %error, "the sandbox could not be paused");
                        summary.failures.push(format!("{name}: {error}"));
                    }
                    continue;
                }
            };
            let selected_name = self
                .fixed
                .as_ref()
                .map(|selected| selected.name().to_string())
                .unwrap_or_else(|| backends::selected_name(&self.config).to_string());
            if let Err(error) = self.ensure_owned(&stored.sandbox, &selected_name, "pause") {
                summary.skipped += 1;
                tracing::warn!(
                    sandbox = %name,
                    %error,
                    "the sandbox belongs elsewhere and was skipped"
                );
                drop(guard);
                continue;
            }

            let result = self.pause_stored(&stored).await;
            drop(guard);
            match result {
                Ok(()) => summary.paused += 1,
                Err(error) if error.is_not_found() => summary.skipped += 1,
                Err(error) => {
                    tracing::warn!(sandbox = %name, %error, "the sandbox could not be paused");
                    summary.failures.push(format!("{name}: {error}"));
                }
            }
        }
        Ok(summary)
    }

    /// The status of a sandbox, for surfaces that only need that.
    pub async fn status(&self, name: &str) -> Result<SandboxStatus, Error> {
        Ok(self.inspect(name).await?.status)
    }

    /// Inspect every sandbox in this project, constructing the backend once.
    pub async fn inspect_all(&self) -> Result<Vec<(String, InspectionReport)>, Error> {
        self.inspect_listing(self.list()?).await
    }

    /// Inspect an enumeration the caller already made.
    pub async fn inspect_listing(
        &self,
        listing: Listing,
    ) -> Result<Vec<(String, InspectionReport)>, Error> {
        let selected = match self.selected_for_operation("list").await {
            Ok(selected) => selected,
            Err(error) => {
                // The backend cannot be asked, but the records can still be
                // reported: every sandbox is unknown for the same reason.
                let backend = self
                    .fixed
                    .as_ref()
                    .map(|selected| selected.name().to_string())
                    .or_else(|| self.config.backend.clone())
                    .unwrap_or_else(|| "selected backend".to_string());
                let reason = error.to_string();
                return Ok(listing
                    .sandboxes
                    .into_iter()
                    .map(|record| {
                        (
                            record.name.clone(),
                            InspectionReport::Status {
                                name: record.name,
                                backend: backend.clone(),
                                status: SandboxStatus::Unknown,
                                reason: reason.clone(),
                            },
                        )
                    })
                    .collect());
            }
        };
        let inspections = futures_util::stream::iter(listing.sandboxes.into_iter().map(|record| {
            let selected = &selected;
            async move {
                if let Err(error) = self.ensure_owned(&record, selected.name(), "list") {
                    return (
                        record.name.clone(),
                        InspectionReport::Status {
                            name: record.name,
                            backend: selected.name().to_string(),
                            status: SandboxStatus::Error {
                                reason: error.to_string(),
                            },
                            reason: error.to_string(),
                        },
                    );
                }
                match selected.core().inspect(&record).await {
                    Ok(inspection) => (record.name, InspectionReport::Inspected(inspection)),
                    Err(error) => (
                        record.name.clone(),
                        InspectionReport::Status {
                            name: record.name,
                            backend: selected.name().to_string(),
                            status: SandboxStatus::Error {
                                reason: error.to_string(),
                            },
                            reason: error.to_string(),
                        },
                    ),
                }
            }
        }))
        .buffered(8)
        .collect::<Vec<_>>()
        .await;

        Ok(inspections)
    }

    fn stored(&self, name: &str) -> Result<StoredSandbox, Error> {
        let name = self.valid_name(name)?;
        match metadata_store::load_sandbox_at(&self.records_dir, &name)? {
            Some(LoadedSandbox::Current(stored)) => {
                self.ensure_tool(&stored)?;
                Ok(*stored)
            }
            Some(LoadedSandbox::Corrupt { path, reason }) => Err(Error::failed(format!(
                "sandbox '{name}' has an unreadable record at {}: {reason}",
                path.display()
            ))),
            None => Err(Error::NotFound {
                name: name.to_string(),
            }),
        }
    }

    /// Refuse a record whose source belongs to another tool.
    ///
    /// The orchestrator holds one backend, so a record it cannot serve is an
    /// error rather than something to reinterpret with the wrong backend.
    fn ensure_tool(&self, stored: &StoredSandbox) -> Result<(), Error> {
        let tool = stored.vcs();
        if tool == self.tool() {
            return Ok(());
        }
        Err(Error::failed(format!(
            "sandbox '{}' uses the {tool} VCS but this orchestrator serves {}; the backend is \
             selected from the record at composition, so this is a bug in the caller",
            stored.sandbox.name,
            self.tool()
        )))
    }

    /// Whether this project and the selected backend own the record.
    fn ensure_owned(
        &self,
        record: &SandboxRecord,
        backend: &str,
        operation: &str,
    ) -> Result<(), Error> {
        if record.project_slug != self.project_slug {
            return Err(Error::failed(format!(
                "sandbox '{}' belongs to project '{}', not '{}'",
                record.name, record.project_slug, self.project_slug
            )));
        }
        if record.backend != backend {
            return Err(unsupported(
                operation,
                record,
                "the backend that created the sandbox",
                &format!(
                    "it was created by the {} backend, not {backend}",
                    record.backend
                ),
                &format!("select the {} backend to operate on it", record.backend),
            ));
        }
        Ok(())
    }

    async fn select_for(&self, record: &SandboxRecord, operation: &str) -> Result<Selected, Error> {
        if let Some(fixed) = &self.fixed {
            self.ensure_owned(record, fixed.name(), operation)?;
            return Ok(fixed.clone());
        }
        let selected = backends::selected_name(&self.config);
        self.ensure_owned(record, selected, operation)?;
        self.selected_for_operation(operation).await
    }

    /// The selected backend, revalidated for every operation.
    async fn selected_for_operation(&self, operation: &str) -> Result<Selected, Error> {
        if let Some(fixed) = &self.fixed {
            return Ok(fixed.clone());
        }
        // Readiness is checked before every operation so a backend that
        // disappeared since the last call is not reused from the cache.
        backends::select_as(&self.config, operation).await
    }

    /// Attach the project's store to the checkout as a remote.
    ///
    /// Returns the store path and whether the remote was added; false means the
    /// name already points at the store.
    pub fn expose_remote(&self, name: &str) -> Result<(std::path::PathBuf, bool), Error> {
        let Some(store) = self.vcs.state_path() else {
            return Err(Error::failed("this VCS has no sandbox store"));
        };
        if !store.is_dir() {
            return Err(Error::failed(format!(
                "this project has no sandbox store at '{}' yet; create a sandbox first",
                store.display()
            )));
        }
        let added = self.vcs.expose(name).map_err(contract_error)?;
        Ok((store, added))
    }
}

fn unsupported(
    operation: &str,
    record: &SandboxRecord,
    primitive: &str,
    reason: &str,
    remedy: &str,
) -> Error {
    Error::Unsupported {
        operation: operation.to_string(),
        backend: record.backend.clone(),
        primitive: primitive.to_string(),
        reason: reason.to_string(),
        remedy: remedy.to_string(),
    }
}

fn port(port: &crate::config::PortRequest) -> RequestedPort {
    RequestedPort {
        name: port.name.clone(),
        target: port.target,
    }
}

/// The ref that holds a sandbox's own work.
fn sandbox_ref(branch: &str) -> String {
    let slug = branch.strip_prefix("litterbox/").unwrap_or(branch);
    format!("refs/litterbox/workspaces/{slug}")
}

/// The ref that records the revision both sides last agreed on.
fn synced_ref(branch: &str) -> String {
    let slug = branch.strip_prefix("litterbox/").unwrap_or(branch);
    format!("refs/litterbox/synced/{slug}")
}

/// The refs a delete removes for `branch`.
fn deleted_refs(branch: &str) -> Vec<String> {
    vec![branch.to_string(), sandbox_ref(branch), synced_ref(branch)]
}

/// Which guard flags the record needs and which were passed without their
/// condition holding.
fn guard_set(
    guards: DeleteGuards,
    running: bool,
    invalid: bool,
    unmerged: bool,
) -> (Vec<String>, Vec<String>) {
    let mut needed = Vec::new();
    let mut unused = Vec::new();
    for (holds, passed, flag) in [
        (running, guards.running, "--ignore-running"),
        (invalid, guards.invalid, "--ignore-invalid"),
        (unmerged, guards.unmerged, "--ignore-unmerged"),
    ] {
        if holds && !passed {
            needed.push(flag.to_string());
        }
        if !holds && passed {
            unused.push(flag.to_string());
        }
    }
    (needed, unused)
}

/// The refusal that names what a delete would remove and the flags it needs.
fn refusal(
    state: &str,
    stored: &StoredSandbox,
    staging: Option<&Path>,
    needed: &[String],
) -> String {
    let mut held = format!(
        "the record '{}', branches '{}' and '{}'",
        stored.sandbox.name,
        stored.branch_name,
        sandbox_ref(&stored.branch_name)
    );
    if let Some(staging) = staging {
        held.push_str(&format!(
            ", and the staging workspace '{}'",
            staging.display()
        ));
    }
    format!(
        "it is {state}; {held} may hold work the shared branch does not. Pass {} to delete \
         the record, state and branches.",
        needed.join(" and ")
    )
}

/// Why a step that runs project code is refused when the project has no consent.
const STEP_REASON: &str = "this project defines a provisioning step that runs or evaluates \
     project code; add its namespace to allowed-projects, or set allow-project-setup = true, in \
     ~/.config/agentkit/litterbox/config.toml to let it run";

/// What the user can do about a refused step.
const STEP_REMEDY: &str = "grant setup consent in \
     ~/.config/agentkit/litterbox/config.toml";

/// The structured refusal for a step this project may not run.
fn step_refusal(
    config: &Config,
    project_slug: &str,
    backend: &str,
    step: &ProvisionStep,
    requires_consent: bool,
) -> Option<ProvisioningFailure> {
    if !requires_consent || config.command_steps_allowed(project_slug) {
        return None;
    }
    Some(ProvisioningFailure::new(
        ProvisioningClass::Denied,
        Some(backend.to_string()),
        Some(step.identity.clone()),
        Some(step.kind.clone()),
        STEP_REASON,
        format!("{STEP_REMEDY}, adding '{project_slug}' to allowed-projects"),
    ))
}

/// Turn a preparation error into a structured provisioning failure.
fn failure_of(backend: &str, step: &ProvisionStep, error: PrepareError) -> ProvisioningFailure {
    ProvisioningFailure::new(
        error.class,
        Some(backend.to_string()),
        Some(step.identity.clone()),
        Some(step.kind.clone()),
        error.reason,
        error.remedy,
    )
}

/// Turn a preparation error into a contract error.
fn preparation_failure(backend: &str, step: &ProvisionStep, error: PrepareError) -> Error {
    Error::Provisioning {
        failure: Box::new(failure_of(backend, step, error)),
    }
}

/// Log a structured provisioning refusal with its class and step fields.
fn log_refusal(sandbox: &str, backend: &str, failure: &ProvisioningFailure) {
    tracing::warn!(
        sandbox = %sandbox,
        backend = %backend,
        class = failure.class.as_str(),
        step = failure.step.as_deref().unwrap_or(""),
        kind = failure.kind.as_deref().unwrap_or(""),
        reason = %failure.reason,
        "provisioning refused before create"
    );
}

/// One step in a preflight plan.
#[derive(Clone, Debug)]
pub enum PlannedStep {
    /// The step resolved, with an optional consent refusal.
    Resolved {
        /// The generic step.
        step: ProvisionStep,
        /// The kind's placement, contribution sorts and consent requirement.
        description: KindDescription,
        /// The backend's support entries for the step's contribution sorts.
        support: Vec<ContributionSupport>,
        /// Consent refusal for a step that needs it, when one applies.
        refusal: Option<ProvisioningFailure>,
    },
    /// The step could not be resolved.
    Failed {
        /// The structured failure.
        failure: ProvisioningFailure,
    },
}

/// A preflight plan: the steps in order plus a whole-call failure.
#[derive(Debug)]
pub struct Preflight {
    /// Each step's outcome, in the selected backend's order.
    pub steps: Vec<PlannedStep>,
    /// A configuration or compatibility failure that prevented resolution.
    pub failure: Option<Error>,
}

/// Build the shared create/doctor plan for the selected backend.
pub fn preflight(
    config: &Config,
    project_slug: &str,
    backend: &str,
    support: &[ContributionSupport],
) -> Preflight {
    match crate::provision::preflight_steps(config, backend, support) {
        Ok(results) => {
            let mut steps = Vec::with_capacity(results.len());
            for result in results {
                match result {
                    StepOutcome::Resolved(planned) => {
                        let refusal = step_refusal(
                            config,
                            project_slug,
                            backend,
                            &planned.step,
                            planned.description.requires_consent,
                        );
                        let step_support = planned
                            .description
                            .sorts
                            .iter()
                            .filter_map(|sort| {
                                support.iter().find(|entry| entry.sort == *sort).cloned()
                            })
                            .collect();
                        steps.push(PlannedStep::Resolved {
                            step: planned.step,
                            description: planned.description,
                            support: step_support,
                            refusal,
                        });
                    }
                    StepOutcome::Failed(failure) => {
                        steps.push(PlannedStep::Failed { failure: *failure });
                    }
                }
            }
            Preflight {
                steps,
                failure: None,
            }
        }
        Err(error) => Preflight {
            steps: Vec::new(),
            failure: Some(error),
        },
    }
}

/// One host requirement in a doctor report.
#[derive(Clone, Debug)]
pub struct HostRequirement {
    /// The primitive or requirement.
    pub name: String,
    /// Whether it holds.
    pub ok: bool,
    /// What was found.
    pub detail: String,
    /// What the user can do when it does not hold.
    pub remedy: Option<String>,
}

/// What the read-only host check found for one step.
#[derive(Clone, Debug)]
pub struct HostReport {
    /// The step identity.
    pub identity: String,
    /// The installable the step names, when it has one.
    pub installable: Option<String>,
    /// The host requirements.
    pub requirements: Vec<HostRequirement>,
    /// The closure's path count, when it could be derived.
    pub closure_count: Option<usize>,
    /// Why the step cannot run here, when it cannot.
    pub failure: Option<ProvisioningFailure>,
}

/// Build the doctor's plan and its read-only host reports.
pub async fn preflight_host(
    config: &Config,
    project_slug: &str,
    backend: &str,
    support: &[ContributionSupport],
) -> (Preflight, Vec<HostReport>) {
    let plan = preflight(config, project_slug, backend, support);
    let store_view = config.store_view;
    let mut reports = Vec::new();
    for planned in &plan.steps {
        let PlannedStep::Resolved { step, refusal, .. } = planned else {
            continue;
        };
        if refusal.is_some() {
            continue;
        }
        let task_step = step.clone();
        let deadline = Instant::now() + HOST_PREPARE_BUDGET;
        let result = tokio::task::spawn_blocking(move || {
            let runner = SystemRunner::with_deadline(deadline);
            prepare::check_step(
                &task_step,
                &prepare::CheckContext {
                    store_view,
                    runner: &runner,
                },
            )
        })
        .await;

        let (requirements, installable, closure_count, failure) = match result {
            Ok(Ok(report)) => {
                let failure = if !report.requirements.ok() {
                    report
                        .requirements
                        .checks
                        .iter()
                        .find(|check| !check.ok)
                        .map(|check| {
                            ProvisioningFailure::new(
                                ProvisioningClass::Unavailable,
                                Some(backend.to_string()),
                                Some(step.identity.clone()),
                                Some(step.kind.clone()),
                                check.detail.clone(),
                                check
                                    .remedy
                                    .clone()
                                    .unwrap_or_else(|| "run litterbox doctor".to_string()),
                            )
                        })
                } else if let Some(Err(error)) = &report.closure {
                    Some(failure_of(backend, step, error.clone()))
                } else {
                    None
                };
                let requirements = report
                    .requirements
                    .checks
                    .iter()
                    .map(|check| HostRequirement {
                        name: check.name.to_string(),
                        ok: check.ok,
                        detail: check.detail.clone(),
                        remedy: check.remedy.clone(),
                    })
                    .collect();
                (
                    requirements,
                    report.installable,
                    report
                        .closure
                        .as_ref()
                        .and_then(|closure| closure.as_ref().ok())
                        .map(Vec::len),
                    failure,
                )
            }
            Ok(Err(error)) => (
                Vec::new(),
                None,
                None,
                Some(failure_of(backend, step, error)),
            ),
            Err(error) => (
                Vec::new(),
                None,
                None,
                Some(ProvisioningFailure::new(
                    ProvisioningClass::Unavailable,
                    Some(backend.to_string()),
                    Some(step.identity.clone()),
                    Some(step.kind.clone()),
                    format!("host check task failed: {error}"),
                    "retry the doctor",
                )),
            ),
        };

        reports.push(HostReport {
            identity: step.identity.clone(),
            installable,
            requirements,
            closure_count,
            failure,
        });
    }
    (plan, reports)
}

/// The operations the file and command tools need, addressed by sandbox name.
///
/// This is the seam the MCP tools are written against: the orchestrator
/// implements it, and tests implement it without a repository or a daemon.
pub trait SandboxIo {
    /// Run a command.
    fn exec<'a>(
        &'a self,
        name: &'a str,
        command: &'a [String],
    ) -> futures_util::future::BoxFuture<'a, Result<Performed<Execution>, Error>>;

    /// The program and leading arguments that evaluate a shell string in the
    /// sandbox.
    ///
    /// Callers ask for this rather than prefixing `sh -c` themselves: the
    /// backend is the only thing that knows what its sandbox can run.
    fn shell<'a>(
        &'a self,
        name: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(async move {
            let _ = name;
            Ok(vec!["sh".to_string(), "-c".to_string()])
        })
    }

    /// Copy a host path into the sandbox.
    fn upload<'a>(
        &'a self,
        name: &'a str,
        source: &'a std::path::Path,
        destination: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<Performed<()>, Error>>;

    /// Copy a sandbox path out to the host.
    fn download<'a>(
        &'a self,
        name: &'a str,
        source: &'a str,
        destination: &'a std::path::Path,
    ) -> futures_util::future::BoxFuture<'a, Result<Performed<()>, Error>>;

    /// The path the sandbox sees its workspace at.
    fn workspace<'a>(
        &'a self,
        name: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<String, Error>>;
}

impl SandboxIo for Sandboxes {
    fn exec<'a>(
        &'a self,
        name: &'a str,
        command: &'a [String],
    ) -> futures_util::future::BoxFuture<'a, Result<Performed<Execution>, Error>> {
        Box::pin(Sandboxes::exec(self, name, command))
    }

    fn shell<'a>(
        &'a self,
        name: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(Sandboxes::shell(self, name))
    }

    fn upload<'a>(
        &'a self,
        name: &'a str,
        source: &'a std::path::Path,
        destination: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<Performed<()>, Error>> {
        Box::pin(Sandboxes::upload(self, name, source, destination))
    }

    fn download<'a>(
        &'a self,
        name: &'a str,
        source: &'a str,
        destination: &'a std::path::Path,
    ) -> futures_util::future::BoxFuture<'a, Result<Performed<()>, Error>> {
        Box::pin(Sandboxes::download(self, name, source, destination))
    }

    fn workspace<'a>(
        &'a self,
        name: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<String, Error>> {
        Box::pin(Sandboxes::workspace(self, name))
    }
}

impl Sandboxes {
    /// List the commits the shared branch pointed at.
    pub async fn history(&self, name: &str) -> Result<HistoryReport, Error> {
        let stored = self.stored(name)?;
        let workspace = VcsWorkspace::from_branch(&stored.branch_name);
        let steps = self.vcs.history(&workspace).map_err(contract_error)?;

        let conflicted = self
            .vcs
            .tip(&workspace)
            .ok()
            .and_then(|tip| self.vcs.conflicts(&tip).ok())
            .map(|conflicts| !conflicts.is_empty());
        let state = source_state(&stored, conflicted);
        let resolving = state == "resolving";
        let diverged = state == "diverged";
        let sandbox_tip = self
            .vcs
            .sandbox_tip(&workspace)
            .ok()
            .map(|revision| revision.as_str().to_string());
        let next = if resolving {
            Some(format!(
                "resolve the open conflict, or run `litterbox restore {name} <step> \
                 --discard-resolution`"
            ))
        } else if diverged {
            Some(format!(
                "run `litterbox restore {name} <step> --discard-work` to replace the held \
                 sandbox branch commit"
            ))
        } else {
            None
        };

        Ok(HistoryReport {
            sandbox: stored.sandbox.name,
            steps,
            state: state.to_string(),
            sandbox_tip,
            next,
        })
    }

    /// Restore the shared branch to a listed step by adding a forward commit.
    pub async fn restore(
        &self,
        name: &str,
        step: &str,
        flags: RestoreFlags,
    ) -> Result<HistoryRestore, Error> {
        let _lock = self.acquire_lock(name, "restore").await?;
        let stored = self.stored(name)?;
        let selected = self.select_for(&stored.sandbox, "restore").await?;
        let restorer = Restorer::new(&self.vcs, &stored, &selected, &self.records_dir);
        let target = restorer.resolve_target(step)?;
        let flags = restorer.flags(flags);
        let preflight = restorer.preflight(&target, flags).await?;
        restorer.begin_workspace(step, &target, flags)?;
        let workspace = restorer.apply_workspace(&target, &preflight).await?;
        restorer.begin_refs(step, &target, flags, workspace)?;
        let restored = restorer.restore_revision(&target)?;
        restorer.finalise_record()?;

        Ok(HistoryRestore {
            sandbox: stored.sandbox.name,
            target: target.revision.as_str().to_string(),
            revision: restored.revision.as_str().to_string(),
            created: restored.created,
            workspace,
        })
    }

    /// The host-side view of a diverged sandbox.
    pub async fn report(&self, name: &str) -> Result<Report, Error> {
        let stored = self.stored(name)?;
        self.ensure_tool(&stored)?;
        let workspace = VcsWorkspace::from_branch(&stored.branch_name);
        let resolving = stored.resolution.is_some();
        match self.vcs.sandbox_tip(&workspace) {
            Ok(_) => Ok(finalize_report(
                self.vcs.report(&workspace).map_err(contract_error)?,
                &stored,
            )),
            Err(VcsError::NotFound { .. }) if resolving => {
                let base = self.vcs.synced(&workspace).map_err(contract_error)?;
                let branch = self.vcs.tip(&workspace).map_err(contract_error)?;
                Ok(finalize_report(
                    VcsReport {
                        base,
                        branch: branch.clone(),
                        sandbox: None,
                        conflicts: Vec::new(),
                        worktree: self.vcs.staging(&workspace),
                        reflog: None,
                        next: Some(self.absent_sandbox_next(&stored, Some(&branch))),
                    },
                    &stored,
                ))
            }
            Err(error) => Err(contract_error(error)),
        }
    }

    /// The continuation for an open resolution whose sandbox revision is gone.
    fn absent_sandbox_next(&self, stored: &StoredSandbox, shared: Option<&Revision>) -> String {
        let name = &stored.sandbox.name;
        let ours = stored
            .resolution
            .as_ref()
            .map(|resolution| resolution.ours.as_str())
            .unwrap_or("the recorded ours");
        let shared = shared.map(Revision::as_str).unwrap_or("the shared tip");
        let store = self
            .vcs
            .state_path()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "the VCS store".to_string());
        match stored.vcs() {
            "jj" => format!(
                "the jj workspace for '{name}' is absent. In the clone at {store}, `jj op log` \
                 or `jj log -r 'all()'` names the resolution commit whose parents are {ours} and \
                 {shared}; re-attach it with `jj workspace add --name {name} --revision <commit>`, \
                 or add the workspace at {ours}, abandon the open resolution with \
                 `sandbox-reconcile abandon`, then run `sandbox-reconcile begin`. Do not push the \
                 sandbox branch. If neither is recoverable, run `litterbox delete {name} \
                 --ignore-unmerged` (add `--ignore-invalid` when the record cannot be read) and \
                 create it again."
            ),
            _ => format!(
                "the sandbox branch refs/litterbox/workspaces/{name} is absent. In the VCS store \
                 at {store}, `git fsck --lost-found` lists the dangling resolution merge whose \
                 parents are {ours} and {shared}; restore it with `git update-ref \
                 refs/litterbox/workspaces/{name} <commit>`, or restore the ref at {ours}, abandon \
                 the open resolution with `sandbox-reconcile abandon`, then run \
                 `sandbox-reconcile begin`. Do not push the sandbox branch. If neither is \
                 recoverable, run `litterbox delete {name} --ignore-unmerged` (add \
                 `--ignore-invalid` when the record cannot be read) and create it again."
            ),
        }
    }

    /// The fallback when repair has to materialise the shared tip.
    fn shared_fallback_note(&self, stored: &StoredSandbox) -> String {
        let name = &stored.sandbox.name;
        let branch = &stored.branch_name;
        let sandbox_ref = sandbox_ref(branch);
        let store = self
            .vcs
            .state_path()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "the VCS store".to_string());
        match stored.vcs() {
            "jj" => format!(
                "the jj workspace for '{name}' is absent; materialised from the shared branch \
                 {branch}. If the sandbox work is recoverable, `jj op log` or `jj log -r 'all()'` \
                 in the clone at {store} names it; re-attach it with `jj workspace add --name \
                 {name} --revision <commit>`, or continue from the shared branch. Do not push the \
                 sandbox branch."
            ),
            _ => format!(
                "{sandbox_ref} is absent; materialised from the shared branch {branch}. If the \
                 sandbox work is recoverable, `git fsck --lost-found` in the VCS store at {store} \
                 lists it; restore it with `git update-ref {sandbox_ref} <commit>`, or continue \
                 from the shared branch. Do not push the sandbox branch."
            ),
        }
    }

    /// Stage the host merge in a linked worktree.
    pub async fn stage(&self, name: &str) -> Result<Staged, Error> {
        let _lock = self.acquire_lock(name, "stage").await?;
        let stored = self.stored(name)?;
        let workspace = VcsWorkspace::from_branch(&stored.branch_name);
        self.vcs.stage(&workspace).map_err(contract_error)
    }

    /// Finish a staged merge.
    pub async fn finish(&self, name: &str) -> Result<StagedMerge, Error> {
        let _lock = self.acquire_lock(name, "finish-stage").await?;
        let stored = self.stored(name)?;
        let workspace = VcsWorkspace::from_branch(&stored.branch_name);
        match self.vcs.finish(&workspace).map_err(contract_error)? {
            Finished::Landed { branch } => Ok(StagedMerge::Landed {
                branch: branch.to_string(),
            }),
            Finished::Deferred { command } => Ok(StagedMerge::Deferred { command }),
        }
    }

    /// Discard a staging worktree, leaving the branch untouched.
    pub async fn abort_stage(&self, name: &str) -> Result<(), Error> {
        let _lock = self.acquire_lock(name, "abort-stage").await?;
        let stored = self.stored(name)?;
        let workspace = VcsWorkspace::from_branch(&stored.branch_name);
        self.vcs.discard_stage(&workspace).map_err(contract_error)
    }

    /// Begin resolving a conflict inside the sandbox.
    pub(crate) async fn begin_resolution(&self, name: &str) -> Result<Performed<Resolved>, Error> {
        let _lock = self.acquire_lock(name, "resolve-begin").await?;
        let recovery = self.ensure_live_locked(name, PausedPolicy::Refuse).await?;
        let stored = self.stored(name)?;
        let selected = self
            .select_for(&stored.sandbox, "resolve a conflict")
            .await?;
        let resolved = Resolver::new(&self.vcs, &stored, &selected, &self.records_dir)
            .begin()
            .await?;
        Ok(Performed::fresh(resolved).or_recovery(recovery))
    }

    /// Finish a resolution, failing while the working copy still conflicts.
    pub(crate) async fn finish_resolution(&self, name: &str) -> Result<Performed<Resolved>, Error> {
        let _lock = self.acquire_lock(name, "resolve-finish").await?;
        refuse_while_publishing(
            self.stored(name)?.resolution.as_ref(),
            "finish a resolution",
        )?;
        let recovery = self.ensure_live_locked(name, PausedPolicy::Refuse).await?;
        let stored = self.stored(name)?;
        let selected = self
            .select_for(&stored.sandbox, "resolve a conflict")
            .await?;
        let resolved = Resolver::new(&self.vcs, &stored, &selected, &self.records_dir).finish()?;
        Ok(Performed::fresh(resolved).or_recovery(recovery))
    }

    /// Abandon a resolution and leave the sandbox on its own branch.
    pub(crate) async fn abandon_resolution(
        &self,
        name: &str,
    ) -> Result<Performed<Resolved>, Error> {
        let _lock = self.acquire_lock(name, "resolve-abandon").await?;
        let recovery = self.ensure_live_locked(name, PausedPolicy::Refuse).await?;
        let stored = self.stored(name)?;
        let selected = self
            .select_for(&stored.sandbox, "resolve a conflict")
            .await?;
        let resolved = Resolver::new(&self.vcs, &stored, &selected, &self.records_dir)
            .abandon()
            .await?;
        Ok(Performed::fresh(resolved).or_recovery(recovery))
    }

    /// Report the sandbox's source state and the conflicts it carries.
    pub(crate) async fn source_status(&self, name: &str) -> Result<SourceStatus, Error> {
        let stored = self.stored(name)?;
        self.ensure_tool(&stored)?;
        let workspace = VcsWorkspace::from_branch(&stored.branch_name);
        let resolving = stored.resolution.is_some();
        if !resolving {
            self.vcs.ensure_refs(&workspace).map_err(contract_error)?;
        }
        let synced = self.vcs.synced(&workspace).map_err(contract_error)?;
        let branch = self.vcs.tip(&workspace).map_err(contract_error)?;
        let ours = stored
            .resolution
            .as_ref()
            .map(|resolution| resolution.ours.clone());
        let sandbox = match self.vcs.sandbox_tip(&workspace) {
            Ok(sandbox) => sandbox,
            Err(VcsError::NotFound { .. }) if resolving => {
                return Ok(SourceStatus {
                    synced: synced.as_str().to_string(),
                    branch: branch.as_str().to_string(),
                    sandbox: None,
                    ours,
                    state: source_state(&stored, None).to_string(),
                    reason: None,
                    next: Some(self.absent_sandbox_next(&stored, Some(&branch))),
                    resolution: true,
                    conflicts: Vec::new(),
                });
            }
            Err(error) => return Err(contract_error(error)),
        };
        let conflicts = if resolving {
            let working = self
                .vcs
                .working_copy_tip(&workspace)
                .map_err(contract_error)?;
            let base = stored
                .resolution
                .as_ref()
                .map(|open| Revision::new(open.synced.clone()));
            self.vcs
                .conflicts_with_base(&working, base.as_ref())
                .map_err(contract_error)?
        } else {
            self.vcs.conflicts(&branch).map_err(contract_error)?
        };
        let state = source_state(&stored, Some(!conflicts.is_empty()));
        let reason = if resolving {
            None
        } else if !conflicts.is_empty() {
            Some("shared branch is conflicted".to_string())
        } else if stored.merge.is_some() {
            Some("the sandbox has unsaved work and the branch moved".to_string())
        } else {
            None
        };
        Ok(SourceStatus {
            synced: synced.as_str().to_string(),
            branch: branch.as_str().to_string(),
            sandbox: Some(sandbox.as_str().to_string()),
            ours,
            state: state.to_string(),
            reason,
            next: None,
            resolution: resolving,
            conflicts: conflicts
                .iter()
                .map(crate::orchestrator::outcome::ConflictView::from)
                .collect(),
        })
    }

    /// Read one side of a conflicted path in the sandbox.
    pub(crate) async fn read_side(
        &self,
        name: &str,
        path: &str,
        side: &str,
    ) -> Result<String, Error> {
        let stored = self.stored(name)?;
        self.ensure_tool(&stored)?;
        let workspace = VcsWorkspace::from_branch(&stored.branch_name);
        // The live tip is a single-parent child once the agent's first edit is
        // snapshotted. The sides belong to the merge `begin` wrote, which the
        // record keeps.
        let revision = match stored.resolution.as_ref() {
            Some(open) => {
                require_cas_facts(open, name, "read a conflict side")?;
                Revision::new(open.conflict.clone())
            }
            None => self
                .vcs
                .working_copy_tip(&workspace)
                .map_err(contract_error)?,
        };
        let base = stored
            .resolution
            .as_ref()
            .filter(|open| !open.synced.is_empty())
            .map(|open| Revision::new(open.synced.clone()));
        let relative = std::path::Path::new(path);
        let sides = self
            .vcs
            .conflict_sides(&revision, relative, base.as_ref())
            .map_err(contract_error)?;
        let tree = match side {
            "base" => sides
                .base
                .ok_or_else(|| Error::failed(format!("{path} has no base side to read")))?,
            "ours" => sides.ours,
            "theirs" => sides.theirs,
            other => {
                return Err(Error::failed(format!(
                    "unknown side '{other}'; use base, ours or theirs"
                )));
            }
        };
        let bytes = self
            .vcs
            .blob(&tree, relative)
            .map_err(contract_error)?
            .ok_or_else(|| Error::failed(format!("{path} is not in the {side} side")))?;
        Ok(String::from_utf8_lossy(&bytes).to_string())
    }

    /// The ports a sandbox forwards, or the reason its mechanism forwards none.
    pub async fn forwards(&self, name: &str) -> Result<Vec<Forward>, Error> {
        let stored = self.stored(name)?;
        let selected = self.select_for(&stored.sandbox, "forward a port").await?;
        let forwarding = selected.forwarding_or_unsupported("forward a port")?;
        forwarding.forwards(&stored.sandbox).await
    }

    /// Copy a host path into a sandbox.
    pub async fn upload(
        &self,
        name: &str,
        source: &std::path::Path,
        destination: &str,
    ) -> Result<Performed<()>, Error> {
        let _lock = self.acquire_lock(name, "upload").await?;
        let recovery = self.ensure_live_locked(name, PausedPolicy::Allow).await?;
        let stored = self.stored(name)?;
        let selected = self
            .select_for(&stored.sandbox, "upload into the sandbox")
            .await?;
        let reconciler = Reconciler::new(&self.vcs, &stored, &selected, &self.records_dir);
        let before = reconciler.before(Action::Tool).await?;
        selected
            .core()
            .upload(&stored.sandbox, source, destination)
            .await?;
        let dropped = before.dropped;
        match reconciler
            .after("litterbox: snapshot after an upload")
            .await
        {
            Ok(mut reconciled) => {
                if reconciled.dropped.is_none() {
                    reconciled.dropped = dropped;
                }
                Ok(Performed::fresh(())
                    .or_recovery(recovery)
                    .with_reconciliation(reconciled))
            }
            Err(error) => {
                // The upload landed. Report the recording failure separately
                // rather than asking the caller to repeat the upload.
                tracing::warn!(
                    sandbox = %name,
                    %error,
                    "the upload finished but its snapshot failed"
                );
                Ok(Performed::fresh(())
                    .or_recovery(recovery)
                    .with_recording_error(error.to_string()))
            }
        }
    }

    /// Copy a sandbox path out to the host.
    pub async fn download(
        &self,
        name: &str,
        source: &str,
        destination: &std::path::Path,
    ) -> Result<Performed<()>, Error> {
        let _lock = self.acquire_lock(name, "download").await?;
        let recovery = self.ensure_live_locked(name, PausedPolicy::Allow).await?;
        let stored = self.stored(name)?;
        let selected = self
            .select_for(&stored.sandbox, "download from the sandbox")
            .await?;
        let reconciler = Reconciler::new(&self.vcs, &stored, &selected, &self.records_dir);
        let reconciliation = reconciler.before(Action::Tool).await?;
        selected
            .core()
            .download(&stored.sandbox, source, destination, None)
            .await?;
        Ok(Performed::fresh(())
            .or_recovery(recovery)
            .with_reconciliation(reconciliation))
    }

    /// Download the workspace and commit it to the sandbox's snapshot branch.
    pub async fn snapshot(&self, name: &str, message: &str) -> Result<Performed<()>, Error> {
        let _lock = self.acquire_lock(name, "snapshot").await?;
        refuse_while_publishing(
            self.stored(name)?.resolution.as_ref(),
            "snapshot the workspace",
        )?;
        let recovery = self.ensure_live_locked(name, PausedPolicy::Allow).await?;
        let stored = self.stored(name)?;
        let selected = self
            .select_for(&stored.sandbox, "snapshot the workspace")
            .await?;
        let reconciler = Reconciler::new(&self.vcs, &stored, &selected, &self.records_dir);
        let reconciled = reconciler.snapshot(message).await?;
        Ok(Performed::fresh(())
            .or_recovery(recovery)
            .with_reconciliation(reconciled))
    }

    fn valid_name(&self, name: &str) -> Result<String, Error> {
        crate::domain::slugify_name(name).map_err(|error| Error::failed(error.to_string()))
    }
}

/// Conversions from the pre-contract error types.
///
/// They live with the orchestrator rather than in the contract, so the contract
/// imports nothing internal.
impl From<SandboxError> for Error {
    fn from(error: SandboxError) -> Self {
        match &error {
            SandboxError::SandboxExists { name } => {
                return Self::Conflict { name: name.clone() };
            }
            SandboxError::WorkspaceExists { name, path } => {
                return Self::WorkspaceConflict {
                    name: name.clone(),
                    path: path.clone(),
                };
            }
            SandboxError::SandboxNotFound { name } => {
                return Self::NotFound { name: name.clone() };
            }
            SandboxError::Config(message) => {
                return Self::Misconfigured {
                    message: message.clone(),
                };
            }
            _ => {}
        }

        Self::Failed {
            message: error.to_string(),
            source: Some(Box::new(error)),
        }
    }
}

impl From<VcsError> for SandboxError {
    fn from(error: VcsError) -> Self {
        match error {
            VcsError::Exists { name } => SandboxError::SandboxExists { name },
            VcsError::WorkspaceExists { name, path } => {
                SandboxError::WorkspaceExists { name, path }
            }
            VcsError::NotFound { name } => SandboxError::SandboxNotFound { name },
            VcsError::Io(source) => SandboxError::Io(source),
            other => SandboxError::Vcs {
                message: other.to_string(),
            },
        }
    }
}

pub(crate) fn contract_error(error: VcsError) -> Error {
    match error {
        VcsError::Exists { name } => Error::Conflict { name },
        VcsError::WorkspaceExists { name, path } => Error::WorkspaceConflict { name, path },
        VcsError::NotFound { name } => Error::NotFound { name },
        VcsError::Unsupported {
            operation,
            backend,
            primitive,
            reason,
            remedy,
        } => Error::Unsupported {
            operation,
            backend,
            primitive,
            reason,
            remedy,
        },
        VcsError::Io(source) => Error::failed(source.to_string()),
        VcsError::Backend { message, .. } => Error::failed(message),
        VcsError::Raced => Error::failed("the branch moved during the operation".to_string()),
    }
}

#[cfg(test)]
mod seam_tests {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use tempfile::TempDir;

    use super::{RecordedSource, Sandboxes};
    use crate::config::Config;
    use crate::metadata_store::{self, StoredSandbox};
    use crate::orchestrator::history::{RestoreFlags, WorkspaceOutcome};
    use crate::orchestrator::outcome::DeleteGuards;
    use crate::sandbox::contract::{
        Backend, BindingSupport, CreateMode, Error, ProvisionStep, ProvisioningClass, ResolvedStep,
        SandboxRecord, WorkspaceBinding,
    };
    use crate::sandbox::mapping::{FailureClass, SurfaceClass};
    use crate::sandbox::report::State;
    use crate::sandbox::selected::Selected;
    use crate::testing::vcs::Operation;
    use crate::testing::{FaultPoint, TestBackend, TestVcs};
    use crate::vcs::{Error as VcsError, HistoryStep, Revision};

    fn scratch() -> TempDir {
        TempDir::new().expect("tempdir")
    }

    #[test]
    fn workspace_errors_keep_their_path_and_conflict_class() {
        let path = PathBuf::from("/state/jj/project/workspaces/demo");
        let direct = super::contract_error(VcsError::WorkspaceExists {
            name: "demo".to_string(),
            path: path.clone(),
        });
        let domain: crate::domain::SandboxError = VcsError::WorkspaceExists {
            name: "demo".to_string(),
            path: path.clone(),
        }
        .into();
        let through_domain = Error::from(domain);

        for error in [direct, through_domain] {
            match &error {
                Error::WorkspaceConflict { name, path: actual } => {
                    assert_eq!(name, "demo");
                    assert_eq!(actual, &path);
                }
                other => panic!("expected a workspace conflict, got {other:?}"),
            }
            assert_eq!(error.class(), FailureClass::Conflict);
            assert_eq!(error.surface_class(), SurfaceClass::InvalidParams);
            assert!(error.to_string().contains(&path.display().to_string()));
        }
    }

    fn selected(backend: Arc<TestBackend>) -> Selected {
        Selected::new("test", backend.clone()).with_lifecycle(backend)
    }

    fn command_step(identity: &str, run: &str) -> ProvisionStep {
        ProvisionStep {
            identity: identity.to_string(),
            kind: "command".to_string(),
            settings: [("run".to_string(), toml::Value::String(run.to_string()))].into(),
        }
    }

    fn devshell_step(identity: &str, installable: &str) -> ProvisionStep {
        ProvisionStep {
            identity: identity.to_string(),
            kind: "devshell".to_string(),
            settings: [(
                "installable".to_string(),
                toml::Value::String(installable.to_string()),
            )]
            .into(),
        }
    }

    fn orchestrator(
        dir: &Path,
        records: PathBuf,
        backend: Arc<TestBackend>,
        command: Option<String>,
    ) -> (Sandboxes, Arc<TestVcs>) {
        orchestrator_with(dir, records, backend, command, true)
    }

    fn orchestrator_with(
        _dir: &Path,
        records: PathBuf,
        backend: Arc<TestBackend>,
        command: Option<String>,
        allow_project_setup: bool,
    ) -> (Sandboxes, Arc<TestVcs>) {
        let vcs = Arc::new(TestVcs::new());
        let provision = command
            .as_ref()
            .map(|run| vec![command_step("setup", run)])
            .unwrap_or_default();
        let backend_sequences = command
            .as_ref()
            .map(|_| {
                std::collections::BTreeMap::from([("test".to_string(), vec!["setup".to_string()])])
            })
            .unwrap_or_default();
        let config = Config {
            project: crate::config::ProjectConfig {
                slug: Some("project".to_string()),
                backends: Some(vec!["test".to_string()]),
            },
            provision_definitions: provision,
            backend_sequences,
            allow_project_setup,
            ..Config::default()
        };
        let sandboxes = Sandboxes::for_test(
            config,
            vcs.clone(),
            false,
            "project".to_string(),
            records,
            selected(backend),
        );
        (sandboxes, vcs)
    }

    #[tokio::test]
    async fn restore_refuses_a_diverged_sandbox_and_restores_with_the_flag() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(
            TestVcs::new()
                .with_tip("branch")
                .with_synced("branch")
                .with_sandbox_tip("branch")
                .with_observed_tree("workspace")
                .with_history(vec![
                    HistoryStep {
                        revision: Revision::new("branch"),
                        time: 2,
                        description: "current".to_string(),
                        synced: false,
                    },
                    HistoryStep {
                        revision: Revision::new("target"),
                        time: 1,
                        description: "older".to_string(),
                        synced: false,
                    },
                ]),
        );
        let config = Config {
            project: crate::config::ProjectConfig {
                slug: Some("project".to_string()),
                backends: Some(vec!["test".to_string()]),
            },
            ..Config::default()
        };
        let sandboxes = Sandboxes::for_test(
            config,
            vcs.clone(),
            false,
            "project".to_string(),
            records.path().to_path_buf(),
            selected(backend),
        );
        sandboxes.create("demo").await.expect("create");
        let mut stored = current_record(records.path(), "demo");
        stored.merge = Some(metadata_store::StoredMerge {
            base: "base".to_string(),
            ours: "branch".to_string(),
            theirs: "branch".to_string(),
        });
        metadata_store::store_sandbox_at(records.path(), "demo", &stored).expect("store");

        let report = sandboxes.history("demo").await.expect("history");
        assert_eq!(report.state, "diverged");
        assert_eq!(report.steps.len(), 2);

        let error = sandboxes
            .restore("demo", "2", RestoreFlags::default())
            .await
            .expect_err("refused");
        assert!(error.to_string().contains("--discard-work"), "{error}");
        assert!(vcs.restored().is_empty(), "a refusal changes nothing");

        let restored = sandboxes
            .restore(
                "demo",
                "2",
                RestoreFlags {
                    discard_work: true,
                    discard_resolution: false,
                },
            )
            .await
            .expect("restore");
        assert_eq!(restored.target, "target");
        assert_eq!(restored.revision, "target");
        assert_eq!(restored.sandbox, "demo");
        assert!(restored.created);
        assert_eq!(restored.workspace, WorkspaceOutcome::Replaced);
        assert_eq!(
            vcs.restored(),
            vec![("branch".to_string(), "target".to_string())]
        );
        assert!(
            vcs.deleted_calls()
                .contains(&("workspace".to_string(), "tree".to_string())),
            "cleanup uses the observed workspace tree, not the sandbox commit"
        );
    }

    #[tokio::test]
    async fn repair_refuses_a_pending_restore_before_side_effects() {
        let records = TempDir::new().expect("records");
        let calls = crate::testing::CallLog::default();
        let backend = Arc::new(TestBackend::new().with_call_log(calls.clone()));
        let vcs = Arc::new(TestVcs::new().with_call_log(calls.clone()));
        let sandboxes = orchestrator_vcs(records.path(), backend.clone(), vcs);
        sandboxes.create("demo").await.expect("create");
        backend.mark_missing("demo");
        let mut stored = current_record(records.path(), "demo");
        stored.restore = Some(metadata_store::StoredRestore {
            requested: "1".to_string(),
            target: "target".to_string(),
            phase: metadata_store::RestorePhase::Workspace,
            discard_work: false,
            discard_resolution: false,
            workspace: None,
        });
        metadata_store::store_sandbox_at(records.path(), "demo", &stored).expect("journal");
        calls.clear();

        let error = sandboxes
            .repair_locked("demo", &selected(backend))
            .await
            .expect_err("a pending restore owns the next mutation");
        assert!(matches!(error, Error::Denied { .. }), "{error:?}");
        assert!(
            calls.entries().is_empty(),
            "repair performed no read or write"
        );
        assert!(current_record(records.path(), "demo").restore.is_some());
    }

    #[tokio::test]
    async fn restore_retries_after_refs_landed_and_clears_the_journal() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(
            TestVcs::new()
                .with_tip("branch")
                .with_synced("branch")
                .with_sandbox_tip("branch")
                .with_observed_tree("workspace")
                .with_history(vec![
                    HistoryStep {
                        revision: Revision::new("branch"),
                        time: 2,
                        description: "current".to_string(),
                        synced: false,
                    },
                    HistoryStep {
                        revision: Revision::new("target"),
                        time: 1,
                        description: "older".to_string(),
                        synced: false,
                    },
                ]),
        );
        let sandboxes = Sandboxes::for_test(
            Config::default(),
            vcs.clone(),
            false,
            "project".to_string(),
            records.path().to_path_buf(),
            selected(backend),
        );
        sandboxes.create("demo").await.expect("create");
        vcs.fail_once(Operation::Restore, FaultPoint::After);

        let error = sandboxes
            .restore(
                "demo",
                "2",
                RestoreFlags {
                    discard_work: true,
                    discard_resolution: false,
                },
            )
            .await
            .expect_err("the ref write landed before the failure");
        assert!(error.to_string().contains("Restore"), "{error}");
        let pending = current_record(records.path(), "demo");
        let journal = pending.restore.as_ref().expect("restore journal");
        assert_eq!(journal.phase, metadata_store::RestorePhase::Refs);
        assert_eq!(journal.requested, "2");
        assert_eq!(journal.target, "target");
        assert_eq!(vcs.restored().len(), 1);

        let error = sandboxes
            .exec("demo", &["true".to_string()])
            .await
            .expect_err("ordinary work is held");
        assert!(error.to_string().contains("incomplete"), "{error}");
        let error = sandboxes
            .restore("demo", "1", RestoreFlags::default())
            .await
            .expect_err("a different target is held");
        assert!(error.to_string().contains("incomplete"), "{error}");

        let restored = sandboxes
            .restore("demo", "2", RestoreFlags::default())
            .await
            .expect("retry converges");
        assert_eq!(restored.target, "target");
        assert_eq!(restored.revision, "target");
        assert_eq!(vcs.restored().len(), 2);
        let stored = current_record(records.path(), "demo");
        assert!(stored.restore.is_none());
        assert!(stored.merge.is_none());
        assert!(stored.resolution.is_none());
    }

    #[tokio::test]
    async fn restore_retries_after_a_partial_workspace_failure() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(
            TestVcs::new()
                .with_tip("branch")
                .with_synced("branch")
                .with_sandbox_tip("branch")
                .with_observed_tree("workspace")
                .with_deleted("workspace", "tree", "stale-a.txt")
                .with_deleted("workspace", "tree", "stale-b.txt")
                .with_history(vec![
                    HistoryStep {
                        revision: Revision::new("branch"),
                        time: 2,
                        description: "current".to_string(),
                        synced: false,
                    },
                    HistoryStep {
                        revision: Revision::new("target"),
                        time: 1,
                        description: "older".to_string(),
                        synced: false,
                    },
                ]),
        );
        let sandboxes = Sandboxes::for_test(
            Config::default(),
            vcs.clone(),
            false,
            "project".to_string(),
            records.path().to_path_buf(),
            selected(backend.clone()),
        );
        sandboxes.create("demo").await.expect("create");
        backend.insert_file("/sandbox/stale-a.txt", b"a\n");
        backend.insert_file("/sandbox/stale-b.txt", b"b\n");
        backend.fail_next_replacement();

        let error = sandboxes
            .restore(
                "demo",
                "2",
                RestoreFlags {
                    discard_work: true,
                    discard_resolution: false,
                },
            )
            .await
            .expect_err("workspace replacement stops after one deletion");
        assert!(error.to_string().contains("may be partial"), "{error}");
        let pending = current_record(records.path(), "demo");
        assert_eq!(
            pending.restore.as_ref().map(|pending| pending.phase),
            Some(metadata_store::RestorePhase::Workspace)
        );
        assert!(vcs.restored().is_empty());
        assert!(backend.file("/sandbox/stale-a.txt").is_none());
        assert_eq!(backend.file("/sandbox/stale-b.txt"), Some(b"b\n".to_vec()));

        let restored = sandboxes
            .restore("demo", "2", RestoreFlags::default())
            .await
            .expect("retry completes the target");
        assert_eq!(restored.target, "target");
        assert_eq!(restored.workspace, WorkspaceOutcome::Replaced);
        assert!(current_record(records.path(), "demo").restore.is_none());
        assert!(backend.file("/sandbox/stale-a.txt").is_none());
        assert!(backend.file("/sandbox/stale-b.txt").is_none());
    }

    #[tokio::test]
    async fn a_conflicted_shared_tip_refuses_before_the_workspace_is_touched() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(
            TestVcs::new()
                .with_tip("branch")
                .with_synced("branch")
                .with_sandbox_tip("branch")
                .with_observed_tree("workspace")
                .with_conflicts_for("branch", &["file.txt"])
                .with_history(vec![
                    HistoryStep {
                        revision: Revision::new("branch"),
                        time: 2,
                        description: "current".to_string(),
                        synced: false,
                    },
                    HistoryStep {
                        revision: Revision::new("target"),
                        time: 1,
                        description: "older".to_string(),
                        synced: false,
                    },
                ]),
        );
        let config = Config {
            project: crate::config::ProjectConfig {
                slug: Some("project".to_string()),
                backends: Some(vec!["test".to_string()]),
            },
            ..Config::default()
        };
        let sandboxes = Sandboxes::for_test(
            config,
            vcs.clone(),
            false,
            "project".to_string(),
            records.path().to_path_buf(),
            selected(backend),
        );
        sandboxes.create("demo").await.expect("create");

        let error = sandboxes
            .restore(
                "demo",
                "2",
                RestoreFlags {
                    discard_work: true,
                    discard_resolution: false,
                },
            )
            .await
            .expect_err("the shared tip is conflicted");

        assert!(error.to_string().contains("conflicted"), "{error}");
        assert!(vcs.restored().is_empty(), "no restore was written");
        assert!(
            vcs.deleted_calls().is_empty(),
            "the workspace was not replaced before the refusal"
        );
    }

    #[tokio::test]
    async fn restore_without_live_compute_restores_the_refs_and_defers_the_workspace() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(
            TestVcs::new()
                .with_tip("branch")
                .with_synced("branch")
                .with_sandbox_tip("branch")
                .with_history(vec![
                    HistoryStep {
                        revision: Revision::new("branch"),
                        time: 2,
                        description: "current".to_string(),
                        synced: false,
                    },
                    HistoryStep {
                        revision: Revision::new("target"),
                        time: 1,
                        description: "older".to_string(),
                        synced: false,
                    },
                ]),
        );
        let config = Config {
            project: crate::config::ProjectConfig {
                slug: Some("project".to_string()),
                backends: Some(vec!["test".to_string()]),
            },
            ..Config::default()
        };
        let sandboxes = Sandboxes::for_test(
            config,
            vcs.clone(),
            false,
            "project".to_string(),
            records.path().to_path_buf(),
            selected(backend.clone()),
        );
        sandboxes.create("demo").await.expect("create");
        backend.mark_missing("demo");

        let restored = sandboxes
            .restore("demo", "2", RestoreFlags::default())
            .await
            .expect("the refs restore without compute");

        assert_eq!(restored.target, "target");
        assert_eq!(restored.revision, "target");
        assert_eq!(restored.sandbox, "demo");
        assert!(restored.created);
        assert_eq!(restored.workspace, WorkspaceOutcome::Deferred);
        assert_eq!(
            vcs.restored(),
            vec![("branch".to_string(), "target".to_string())]
        );
    }

    #[tokio::test]
    async fn restore_a_bound_sandbox_reports_every_result_field() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(
            TestVcs::new()
                .with_tip("branch")
                .with_synced("branch")
                .with_sandbox_tip("branch")
                .with_bindings(BindingSupport::Both)
                .with_history(vec![
                    HistoryStep {
                        revision: Revision::new("branch"),
                        time: 2,
                        description: "current".to_string(),
                        synced: false,
                    },
                    HistoryStep {
                        revision: Revision::new("target"),
                        time: 1,
                        description: "older".to_string(),
                        synced: false,
                    },
                ]),
        );
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs.clone())
            .with_binding(Some(WorkspaceBinding::Bound));
        sandboxes.create("demo").await.expect("create");

        let restored = sandboxes
            .restore("demo", "2", RestoreFlags::default())
            .await
            .expect("bound restore");

        assert_eq!(restored.sandbox, "demo");
        assert_eq!(restored.target, "target");
        assert_eq!(restored.revision, "target");
        assert!(restored.created);
        assert_eq!(restored.workspace, WorkspaceOutcome::UpdatedByVcs);
        assert!(
            vcs.deleted_calls().is_empty(),
            "the VCS updates a bound workspace"
        );
    }

    #[tokio::test]
    async fn restoring_a_paused_copied_sandbox_defers_its_workspace() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(
            TestVcs::new()
                .with_tip("branch")
                .with_synced("branch")
                .with_sandbox_tip("branch")
                .with_history(vec![
                    HistoryStep {
                        revision: Revision::new("branch"),
                        time: 2,
                        description: "current".to_string(),
                        synced: false,
                    },
                    HistoryStep {
                        revision: Revision::new("target"),
                        time: 1,
                        description: "older".to_string(),
                        synced: false,
                    },
                ]),
        );
        let config = Config {
            project: crate::config::ProjectConfig {
                slug: Some("project".to_string()),
                backends: Some(vec!["test".to_string()]),
            },
            ..Config::default()
        };
        let sandboxes = Sandboxes::for_test(
            config,
            vcs.clone(),
            false,
            "project".to_string(),
            records.path().to_path_buf(),
            selected(backend),
        );
        sandboxes.create("demo").await.expect("create");
        sandboxes.pause("demo").await.expect("pause");

        let restored = sandboxes
            .restore("demo", "2", RestoreFlags::default())
            .await
            .expect("a paused copied restore moves refs without live compute");

        assert_eq!(restored.workspace, WorkspaceOutcome::Deferred);
        assert_eq!(
            vcs.restored(),
            vec![("branch".to_string(), "target".to_string())]
        );
    }

    fn record(name: &str, backend: &str) -> StoredSandbox {
        StoredSandbox {
            sandbox: SandboxRecord {
                name: name.to_string(),
                backend: backend.to_string(),
                project_slug: "project".to_string(),
                data: toml::Value::Table(Default::default()),
            },
            branch_name: format!("litterbox/{name}"),
            remote: false,
            binding: None,
            vcs: None,
            merge: None,
            resolution: None,
            restore: None,
        }
    }

    fn current_record(records: &Path, name: &str) -> StoredSandbox {
        match metadata_store::load_sandbox_at(records, name)
            .expect("load")
            .expect("present")
        {
            metadata_store::LoadedSandbox::Current(stored) => *stored,
            metadata_store::LoadedSandbox::Corrupt { .. } => panic!("corrupt record"),
        }
    }

    fn test_lock_policy(timeout: std::time::Duration) -> crate::orchestrator::lock::Policy {
        crate::orchestrator::lock::Policy {
            timeout,
            retry_interval: std::time::Duration::from_millis(1),
            contention_warning: std::time::Duration::from_millis(1),
        }
    }

    fn assert_pending<F>(future: std::pin::Pin<&mut F>)
    where
        F: std::future::Future,
    {
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        assert!(future.poll(&mut context).is_pending());
    }

    fn orchestrator_vcs(
        records: &Path,
        backend: Arc<TestBackend>,
        vcs: Arc<dyn crate::vcs::Vcs>,
    ) -> Sandboxes {
        let config = Config {
            project: crate::config::ProjectConfig {
                slug: Some("project".to_string()),
                backends: Some(vec!["test".to_string()]),
            },
            ..Config::default()
        };
        Sandboxes::for_test(
            config,
            vcs,
            false,
            "project".to_string(),
            records.to_path_buf(),
            selected(backend),
        )
    }

    #[tokio::test]
    async fn a_git_divergence_resolves_through_the_surface() {
        use crate::vcs::Revision;
        use crate::vcs::Workspace as VcsWorkspace;

        let host = TempDir::new().expect("host");
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .current_dir(host.path())
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .args(args)
                .status()
                .expect("git runs");
            assert!(status.success(), "git {args:?}");
        };
        run(&["init", "-q"]);
        std::fs::write(host.path().join("greeting.txt"), "base\n").expect("write");
        run(&["add", "."]);
        run(&["commit", "-qm", "base"]);

        let vcs = crate::testing::git_backend(host.path()).expect("vcs");
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let sandboxes = orchestrator_vcs(records.path(), backend.clone(), vcs.clone());
        sandboxes.create("demo").await.expect("create");

        let stored = metadata_store::load_sandbox_at(records.path(), "demo")
            .expect("load")
            .expect("present");
        let stored = match stored {
            metadata_store::LoadedSandbox::Current(stored) => *stored,
            metadata_store::LoadedSandbox::Corrupt { .. } => panic!("corrupt record"),
        };
        let workspace = VcsWorkspace::from_branch(&stored.branch_name);

        // The sandbox rewrites the file.
        let ours = TempDir::new().expect("ours");
        std::fs::write(ours.path().join("greeting.txt"), "ours\n").expect("write");
        let workspace_path = backend
            .inspect(&stored.sandbox)
            .await
            .expect("inspect")
            .workspace;
        backend
            .upload(&stored.sandbox, ours.path(), &workspace_path)
            .await
            .expect("upload ours");
        vcs.snapshot(&workspace, ours.path(), "ours")
            .expect("snapshot");

        // The user rewrites the branch tip the same way.
        std::fs::write(host.path().join("greeting.txt"), "theirs\n").expect("write");
        run(&["commit", "-qam", "theirs"]);
        let theirs = std::process::Command::new("git")
            .current_dir(host.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("rev-parse");
        let theirs = String::from_utf8_lossy(&theirs.stdout).trim().to_string();
        vcs.set_tip(&workspace, &Revision::new(theirs))
            .expect("branch tip");

        let begun = sandboxes
            .begin_resolution("demo")
            .await
            .expect("the divergence conflicts");
        assert_eq!(
            begun.value.conflicts.len(),
            1,
            "{:?}",
            begun.value.conflicts
        );

        let status = sandboxes.source_status("demo").await.expect("status");
        assert!(status.resolution, "the status reports the open resolution");

        let resolved = TempDir::new().expect("resolved");
        std::fs::write(resolved.path().join("greeting.txt"), "resolved\n").expect("write");
        vcs.snapshot(&workspace, resolved.path(), "resolve")
            .expect("snapshot");

        let finished = sandboxes
            .finish_resolution("demo")
            .await
            .expect("the resolution lands");
        assert_eq!(
            finished.value.dropped_from_ours,
            vec![std::path::PathBuf::from("greeting.txt")],
            "the resolution replaced the sandbox's version"
        );
        assert_eq!(
            finished.value.dropped_from_theirs,
            vec![std::path::PathBuf::from("greeting.txt")],
            "the resolution replaced the shared version"
        );

        let landed = vcs.tip(&workspace).expect("branch tip");
        assert!(
            vcs.conflicts(&landed).expect("conflicts").is_empty(),
            "the branch tip is clean"
        );
        let status = sandboxes.source_status("demo").await.expect("status");
        assert!(!status.resolution, "finish clears the resolution");
        assert_eq!(status.state, "clean");
    }

    #[tokio::test]
    async fn deleting_mid_resolution_leaves_no_record_and_no_branch() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(
            TestVcs::new()
                .with_tip("branch-tip")
                .with_conflicts_for("resolution-revision", &["file.txt"]),
        );
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs.clone());
        sandboxes.create("demo").await.expect("create");
        sandboxes
            .begin_resolution("demo")
            .await
            .expect("the conflict is open");

        let stored = metadata_store::load_sandbox_at(records.path(), "demo")
            .expect("load")
            .expect("present");
        assert!(
            matches!(
                stored,
                metadata_store::LoadedSandbox::Current(current) if current.resolution.is_some()
            ),
            "the record holds the resolution before the delete"
        );

        sandboxes
            .delete("demo", DeleteGuards::ALL)
            .await
            .expect("delete");

        assert!(
            metadata_store::load_sandbox_at(records.path(), "demo")
                .expect("load")
                .is_none(),
            "no record survives the delete"
        );
        assert!(
            vcs.deleted().contains(&"demo".to_string()),
            "the branch goes with it"
        );
    }

    #[tokio::test]
    async fn a_side_read_returns_the_side_content() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new());
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs.clone());
        sandboxes.create("demo").await.expect("create");

        let ours = sandboxes
            .read_side("demo", "file.txt", "ours")
            .await
            .expect("ours");
        assert!(ours.contains("ours-tree"), "{ours}");
        let theirs = sandboxes
            .read_side("demo", "file.txt", "theirs")
            .await
            .expect("theirs");
        assert!(theirs.contains("theirs-tree"), "{theirs}");
        let base = sandboxes
            .read_side("demo", "file.txt", "base")
            .await
            .expect("base");
        assert!(base.contains("base-tree"), "{base}");

        let unknown = sandboxes
            .read_side("demo", "file.txt", "sideways")
            .await
            .expect_err("an unknown side is refused");
        assert!(
            unknown.to_string().contains("use base, ours or theirs"),
            "{unknown}"
        );
    }

    #[tokio::test]
    async fn a_side_read_without_a_base_names_it() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new().without_base());
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs.clone());
        sandboxes.create("demo").await.expect("create");

        let error = sandboxes
            .read_side("demo", "file.txt", "base")
            .await
            .expect_err("no base");
        assert!(error.to_string().contains("no base side"), "{error}");
    }

    #[tokio::test]
    async fn an_empty_conflict_side_is_content_not_an_absent_revision() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new().with_empty_blob("ours-tree", "file.txt"));
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs);
        sandboxes.create("demo").await.expect("create");
        let mut stored = current_record(records.path(), "demo");
        stored.resolution = Some(metadata_store::StoredResolution {
            phase: metadata_store::ResolutionPhase::Resolving,
            resolved: None,
            synced: "base".to_string(),
            ours: "ours".to_string(),
            conflict: "conflict".to_string(),
            theirs: "theirs".to_string(),
        });
        metadata_store::store_sandbox_at(records.path(), "demo", &stored).expect("store");

        let content = sandboxes
            .read_side("demo", "file.txt", "ours")
            .await
            .expect("an empty side is readable");
        assert!(content.is_empty());
    }

    #[tokio::test]
    async fn a_legacy_resolution_refuses_fallbacks_and_restore_allows_a_fresh_begin() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(
            TestVcs::new()
                .with_tip("branch")
                .with_synced("branch")
                .with_sandbox_tip("branch")
                .with_conflicts_for("resolution-revision", &["file.txt"])
                .with_history(vec![
                    HistoryStep {
                        revision: Revision::new("branch"),
                        time: 2,
                        description: "current".to_string(),
                        synced: false,
                    },
                    HistoryStep {
                        revision: Revision::new("target"),
                        time: 1,
                        description: "older".to_string(),
                        synced: false,
                    },
                ]),
        );
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs.clone());
        sandboxes.create("demo").await.expect("create");
        let mut stored = current_record(records.path(), "demo");
        stored.resolution = Some(metadata_store::StoredResolution {
            phase: metadata_store::ResolutionPhase::Resolving,
            resolved: None,
            synced: "base".to_string(),
            ours: "ours".to_string(),
            conflict: String::new(),
            theirs: String::new(),
        });
        metadata_store::store_sandbox_at(records.path(), "demo", &stored).expect("store");

        // Write the actual legacy shape: the fields are absent, not empty
        // strings emitted by the current serializer.
        let path = records.path().join("demo.toml");
        let mut value: toml::Value =
            toml::from_str(&std::fs::read_to_string(&path).expect("record")).expect("TOML");
        let resolution = value
            .get_mut("resolution")
            .and_then(toml::Value::as_table_mut)
            .expect("resolution table");
        for field in ["phase", "resolved", "conflict", "theirs"] {
            resolution.remove(field);
        }
        std::fs::write(&path, toml::to_string(&value).expect("TOML")).expect("legacy record");
        let before = std::fs::read_to_string(&path).expect("record");
        vcs.calls().clear();

        let errors = [
            sandboxes
                .finish_resolution("demo")
                .await
                .expect_err("finish refuses"),
            sandboxes
                .read_side("demo", "file.txt", "base")
                .await
                .expect_err("base read refuses"),
            sandboxes
                .read_side("demo", "file.txt", "ours")
                .await
                .expect_err("ours read refuses"),
            sandboxes
                .read_side("demo", "file.txt", "theirs")
                .await
                .expect_err("theirs read refuses"),
            sandboxes
                .abandon_resolution("demo")
                .await
                .expect_err("abandon refuses"),
        ];
        for error in errors {
            let message = error.to_string();
            assert!(message.contains("litterbox restore demo"), "{message}");
            assert!(message.contains("--discard-resolution"), "{message}");
            assert!(message.contains("--discard-work"), "{message}");
            assert!(message.contains("sandbox-reconcile begin"), "{message}");
            assert!(
                !message.contains("`sandbox-reconcile abandon`"),
                "{message}"
            );
        }
        assert!(vcs.advanced().is_empty(), "finish wrote no shared ref");
        assert!(vcs.sandbox_set().is_empty(), "finish wrote no sandbox ref");
        assert!(vcs.synced_set().is_empty(), "finish wrote no synced ref");
        assert!(vcs.restored().is_empty(), "abandon wrote no refs");
        assert!(
            !vcs.calls()
                .entries()
                .iter()
                .any(|call| call == "working-copy-tip"),
            "read_side did not fall back to the live working copy"
        );
        assert_eq!(std::fs::read_to_string(&path).expect("record"), before);

        sandboxes
            .restore(
                "demo",
                "2",
                RestoreFlags {
                    discard_work: true,
                    discard_resolution: true,
                },
            )
            .await
            .expect("explicit restore is the migration escape");
        assert!(current_record(records.path(), "demo").resolution.is_none());

        sandboxes
            .begin_resolution("demo")
            .await
            .expect("a fresh begin works after restore");
        let open = current_record(records.path(), "demo")
            .resolution
            .expect("fresh resolution");
        assert!(!open.conflict.is_empty());
        assert!(!open.theirs.is_empty());
    }

    #[tokio::test]
    async fn a_read_on_a_synced_sandbox_reads_no_workspace() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new());
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs.clone());
        sandboxes.create("demo").await.expect("create");

        let destination = TempDir::new().expect("destination");
        let _ = sandboxes
            .download("demo", "/src/missing.txt", destination.path())
            .await;

        assert_eq!(vcs.observed(), 0, "a synced read observes nothing");
        let stored = metadata_store::load_sandbox_at(records.path(), "demo")
            .expect("readable")
            .expect("present");
        let metadata_store::LoadedSandbox::Current(stored) = stored else {
            panic!("a record written now is current");
        };
        assert!(stored.merge.is_none(), "create writes no merge state");
    }

    #[tokio::test]
    async fn a_command_snapshots_once_when_the_workspace_changed() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new().with_observed_tree("edited"));
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs.clone());
        sandboxes.create("demo").await.expect("create");

        let performed = sandboxes
            .exec("demo", &["true".to_string()])
            .await
            .expect("exec");

        assert_eq!(vcs.snapshots().len(), 1, "one snapshot after the command");
        assert_eq!(
            performed.state().map(|state| state.workspace),
            Some(crate::orchestrator::source::Workspace::Clean),
            "the returned state is the post-plan state"
        );
    }

    #[tokio::test]
    async fn a_command_reports_its_result_when_the_snapshot_fails() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(
            TestVcs::new()
                .with_observed_tree("edited")
                .failing_snapshot(),
        );
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs.clone());
        sandboxes.create("demo").await.expect("create");

        let performed = sandboxes
            .exec("demo", &["true".to_string()])
            .await
            .expect("the command's own success survives a failed snapshot");

        assert_eq!(performed.value.exit_code, 0);
        assert!(
            performed
                .recording_error()
                .is_some_and(|error| error.contains("refused the snapshot")),
            "the recording failure is reported separately"
        );
        assert!(
            performed.block().is_none(),
            "no reconciliation completed, so no workspace block is claimed"
        );
    }

    #[tokio::test]
    async fn an_upload_reports_success_when_its_snapshot_fails() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(
            TestVcs::new()
                .with_observed_tree("edited")
                .failing_snapshot(),
        );
        let sandboxes = orchestrator_vcs(records.path(), backend.clone(), vcs.clone());
        sandboxes.create("demo").await.expect("create");
        let source = TempDir::new().expect("source");
        std::fs::write(source.path().join("file.txt"), "upload\n").expect("source content");

        let performed = sandboxes
            .upload("demo", source.path(), "/sandbox")
            .await
            .expect("the upload itself succeeds");

        assert_eq!(performed.value, ());
        assert!(
            performed
                .recording_error()
                .is_some_and(|error| error.contains("refused the snapshot")),
            "the recording failure is reported separately"
        );
        assert!(performed.block().is_none());
        let read = sandboxes
            .exec("demo", &["cat /sandbox/file.txt".to_string()])
            .await
            .expect("the uploaded file is present");
        assert_eq!(read.value.stdout, "upload\n");
    }

    #[tokio::test]
    async fn a_divergence_records_pending_and_holds_the_branch() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(
            TestVcs::new()
                .with_synced("aaaa")
                .with_tip("bbbb")
                .with_sandbox_tip("aaaa")
                .with_tree("aaaa", "base")
                .with_tree("bbbb", "branch")
                .with_observed_tree("edited")
                .with_ancestor(false),
        );
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs.clone());
        sandboxes.create("demo").await.expect("create");

        sandboxes
            .exec("demo", &["true".to_string()])
            .await
            .expect("exec");

        let stored = metadata_store::load_sandbox_at(records.path(), "demo")
            .expect("readable")
            .expect("present");
        let metadata_store::LoadedSandbox::Current(stored) = stored else {
            panic!("a record written now is current");
        };
        assert!(stored.merge.is_some(), "the divergence is recorded");
        assert!(
            vcs.advanced().is_empty(),
            "the shared branch is held: {:?}",
            vcs.advanced()
        );
        assert_eq!(vcs.snapshots().len(), 1, "the sandbox line keeps going");
    }

    #[tokio::test]
    async fn a_failed_create_removes_the_branch_it_made() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::failing());
        let (sandboxes, vcs) =
            orchestrator(dir.path(), records.path().to_path_buf(), backend, None);

        let error = sandboxes.create("demo").await.expect_err("create fails");
        assert!(error.to_string().contains("refused"), "{error}");

        assert!(
            vcs.deleted().contains(&"demo".to_string()),
            "the branch should have been removed: {:?}",
            vcs.deleted()
        );
    }

    #[tokio::test]
    async fn a_failed_command_step_removes_the_branch_and_names_the_step() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::failing_step("setup"));
        let (sandboxes, vcs) = orchestrator_with(
            dir.path(),
            records.path().to_path_buf(),
            backend,
            Some("echo boom".to_string()),
            true,
        );

        let error = sandboxes.create("demo").await.expect_err("create fails");
        match &error {
            Error::Provisioning { failure } => {
                assert_eq!(failure.class, ProvisioningClass::Failed);
                assert_eq!(failure.step.as_deref(), Some("setup"));
                assert_eq!(failure.kind.as_deref(), Some("command"));
                assert_eq!(failure.exit_code, Some(7));
                assert!(
                    failure
                        .output
                        .as_deref()
                        .is_some_and(|output| output.contains("boom")),
                    "{failure:?}"
                );
            }
            other => panic!("expected a provisioning failure, got {other:?}"),
        }
        assert!(
            vcs.deleted().contains(&"demo".to_string()),
            "the branch should have been removed: {:?}",
            vcs.deleted()
        );
        assert!(
            metadata_store::load_sandbox_at(records.path(), "demo")
                .expect("readable")
                .is_none(),
            "no record remains"
        );
    }

    #[tokio::test]
    async fn deleting_removes_a_branch_that_lost_its_record() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, vcs) =
            orchestrator(dir.path(), records.path().to_path_buf(), backend, None);

        sandboxes
            .delete("orphan", DeleteGuards::NONE)
            .await
            .expect("delete cleans up");

        assert!(
            vcs.deleted().contains(&"orphan".to_string()),
            "the orphan branch is removed: {:?}",
            vcs.deleted()
        );
    }

    #[tokio::test]
    async fn a_retried_delete_succeeds_when_both_halves_are_gone() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, _vcs) =
            orchestrator(dir.path(), records.path().to_path_buf(), backend, None);

        sandboxes
            .delete("nothing-here", DeleteGuards::NONE)
            .await
            .expect("nothing left is not a failure");
        sandboxes
            .delete("nothing-here", DeleteGuards::NONE)
            .await
            .expect("a retried delete succeeds");
    }

    #[tokio::test]
    async fn a_host_that_cannot_run_a_sandbox_skips_instead_of_failing() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::unavailable());
        let (sandboxes, _vcs) =
            orchestrator(dir.path(), records.path().to_path_buf(), backend, None);

        assert!(
            !created_or_skip(&sandboxes).await,
            "an unavailable host is a skip, not a failure"
        );
    }

    #[tokio::test]
    async fn a_bound_sandbox_hides_the_vcs_metadata_from_a_real_bubblewrap_sandbox() {
        // Resolve tools the way the host does, without naming a backend.
        let on_path = |name: &str| {
            std::env::var_os("PATH").is_some_and(|paths| {
                std::env::split_paths(&paths).any(|dir| dir.join(name).is_file())
            })
        };
        if !on_path("bwrap") {
            eprintln!("bwrap does not resolve; skipping the live bound-mask test");
            return;
        }
        let shell = std::env::var_os("PATH")
            .and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|dir| dir.join("sh"))
                    .find(|candidate| candidate.is_file())
            })
            .expect("sh resolves on PATH");

        let records = TempDir::new().expect("records");
        let checkout = TempDir::new().expect("checkout");
        std::fs::write(checkout.path().join("README.md"), "hello\n").expect("readme");
        std::fs::create_dir_all(checkout.path().join(".git")).expect("git");
        std::fs::write(checkout.path().join(".git/HEAD"), "SECRET\n").expect("head");

        // The backend keeps state under the project slug, so a unique slug
        // makes the test re-runnable and lets it clean up after itself.
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let project = format!("bound-mask-{}-{nonce}", std::process::id());
        let _cleanup = Cleanup {
            mechanism: "bubblewrap",
            project: project.clone(),
        };

        let config = Config {
            backend: Some("bubblewrap".to_string()),
            project: crate::config::ProjectConfig {
                slug: Some(project.clone()),
                backends: Some(vec!["bubblewrap".to_string()]),
            },
            ..Config::default()
        };
        let selected = crate::backends::registry::build(&config).expect("a registered backend");
        let vcs = Arc::new(
            TestVcs::new()
                .with_bindings(BindingSupport::Bound)
                .with_bound_root(checkout.path().to_path_buf()),
        );
        let sandboxes = Sandboxes::for_test(
            config,
            vcs,
            false,
            project.clone(),
            records.path().to_path_buf(),
            selected,
        )
        .with_binding(Some(WorkspaceBinding::Bound));

        if !created_or_skip(&sandboxes).await {
            return;
        }

        let script = "read a < README.md; echo readme=$a; \
                      if read b < .git/HEAD 2>/dev/null; then echo git-leaked=$b; \
                      else echo git-denied; fi";
        let result = sandboxes
            .exec(
                "demo",
                &[
                    shell.to_string_lossy().to_string(),
                    "-c".to_string(),
                    script.to_string(),
                ],
            )
            .await
            .expect("exec")
            .value;

        assert_eq!(result.exit_code, 0, "{result}");
        assert!(
            result.stdout.contains("readme=hello"),
            "the workspace is readable: {result}"
        );
        assert!(
            result.stdout.contains("git-denied"),
            "the metadata is hidden: {result}"
        );
        assert!(!result.stdout.contains("SECRET"), "nothing leaks: {result}");
        assert_eq!(
            std::fs::read_to_string(checkout.path().join(".git/HEAD")).expect("head"),
            "SECRET\n",
            "the mask hid the file; it did not remove it"
        );

        sandboxes
            .delete("demo", DeleteGuards::ALL)
            .await
            .expect("delete");
    }

    /// Create a sandbox, or skip the test when this host cannot run one.
    ///
    /// CI runs on a runner whose AppArmor policy blocks unprivileged user
    /// namespaces, so a bubblewrap create refuses as `Unavailable` rather than
    /// starting. The host suites already skip with the requirement named
    /// instead of failing; this is the same rule for the seam tests.
    async fn created_or_skip(sandboxes: &Sandboxes) -> bool {
        match sandboxes.create("demo").await {
            Ok(_) => true,
            Err(Error::Unavailable { reason, remedy, .. }) => {
                eprintln!("skipping: {reason}; {remedy}");
                false
            }
            Err(error) => panic!("create failed: {error}"),
        }
    }

    /// Removes what a live sandbox test made, even when an assertion panics.
    ///
    /// Both live tests create real state under the data directory, and the
    /// Docker one leaves a container; a test that fails should not make the
    /// next run conflict or accumulate containers.
    struct Cleanup {
        mechanism: &'static str,
        project: String,
    }

    impl Drop for Cleanup {
        fn drop(&mut self) {
            let base = agentkit_common::data_dir("litterbox");
            let _ = std::fs::remove_dir_all(base.join(self.mechanism).join(&self.project));
            if self.mechanism != "docker" {
                return;
            }
            let found = std::process::Command::new("docker")
                .args([
                    "ps",
                    "-a",
                    "--filter",
                    &format!("name={}", self.project),
                    "--format",
                    "{{.ID}}",
                ])
                .output();
            let Ok(found) = found else { return };
            let ids: Vec<String> = String::from_utf8_lossy(&found.stdout)
                .split_whitespace()
                .map(str::to_string)
                .collect();
            if ids.is_empty() {
                return;
            }
            let mut args = vec!["rm".to_string(), "-f".to_string()];
            args.extend(ids);
            let _ = std::process::Command::new("docker").args(&args).output();
        }
    }

    /// Whether a Docker daemon with a filesystem this host shares is reachable,
    /// and the probe image is already local so the test never pulls.
    fn docker_is_usable(image: &str) -> bool {
        let root = std::process::Command::new("docker")
            .args(["info", "--format", "{{.DockerRootDir}}"])
            .output();
        let Ok(root) = root else { return false };
        if !root.status.success() {
            return false;
        }
        let root = String::from_utf8_lossy(&root.stdout).trim().to_string();
        if !Path::new(&root).is_dir() {
            return false;
        }
        std::process::Command::new("docker")
            .args(["image", "inspect", image])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn a_bound_sandbox_hides_the_vcs_metadata_inside_a_real_docker_container() {
        let image = "busybox:latest";
        if !docker_is_usable(image) {
            eprintln!("skipping: no Docker daemon sharing this filesystem with {image}");
            return;
        }

        let records = TempDir::new().expect("records");
        let checkout = TempDir::new().expect("checkout");
        std::fs::write(checkout.path().join("README.md"), "hello\n").expect("readme");
        std::fs::create_dir_all(checkout.path().join(".git")).expect("git");
        std::fs::write(checkout.path().join(".git/HEAD"), "SECRET\n").expect("head");

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let project = format!("bound-mask-{}-{nonce}", std::process::id());
        let _cleanup = Cleanup {
            mechanism: "docker",
            project: project.clone(),
        };

        let mut config = Config {
            backend: Some("docker".to_string()),
            project: crate::config::ProjectConfig {
                slug: Some(project.clone()),
                backends: Some(vec!["docker".to_string()]),
            },
            ..Config::default()
        };
        config.backend_settings.insert(
            "docker".to_string(),
            toml::from_str(&format!("image = \"{image}\"")).expect("the docker section"),
        );
        let selected = crate::backends::registry::build(&config).expect("a registered backend");
        let vcs = Arc::new(
            TestVcs::new()
                .with_bindings(BindingSupport::Bound)
                .with_bound_root(checkout.path().to_path_buf()),
        );
        let sandboxes = Sandboxes::for_test(
            config,
            vcs,
            false,
            project.clone(),
            records.path().to_path_buf(),
            selected,
        )
        .with_binding(Some(WorkspaceBinding::Bound));

        if !created_or_skip(&sandboxes).await {
            return;
        }

        let script = "read a < README.md; echo readme=$a; \
                      if read b < .git/HEAD 2>/dev/null; then echo git-leaked=$b; \
                      else echo git-denied; fi";
        let result = sandboxes
            .exec(
                "demo",
                &["sh".to_string(), "-c".to_string(), script.to_string()],
            )
            .await
            .expect("exec")
            .value;

        assert_eq!(result.exit_code, 0, "{result}");
        assert!(
            result.stdout.contains("readme=hello"),
            "the bound workspace is visible: {result}"
        );
        assert!(
            result.stdout.contains("git-denied"),
            "the metadata is hidden: {result}"
        );
        assert!(!result.stdout.contains("SECRET"), "nothing leaks: {result}");
        assert_eq!(
            std::fs::read_to_string(checkout.path().join(".git/HEAD")).expect("head"),
            "SECRET\n",
            "the mask hid the file; it did not remove it"
        );

        sandboxes
            .delete("demo", DeleteGuards::ALL)
            .await
            .expect("delete");
    }

    #[tokio::test]
    async fn create_asks_for_the_mask_and_records_the_binding() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, vcs) = orchestrator(
            dir.path(),
            records.path().to_path_buf(),
            Arc::clone(&backend),
            None,
        );

        sandboxes.create("demo").await.expect("create");

        assert_eq!(vcs.masked(), vec!["litterbox/demo"]);
        assert_eq!(
            backend.requests()[0].workspace.binding,
            WorkspaceBinding::Copied
        );
        assert!(
            backend.requests()[0].workspace.masked_paths.is_empty(),
            "a copy carries the tree without VCS metadata, so it masks nothing"
        );

        let stored = metadata_store::load_sandbox_at(records.path(), "demo")
            .expect("readable")
            .expect("persisted");
        let metadata_store::LoadedSandbox::Current(stored) = stored else {
            panic!("a record written now is current");
        };
        assert_eq!(stored.binding(), WorkspaceBinding::Copied);
    }

    fn bound_orchestrator(
        records: PathBuf,
        backend: Arc<TestBackend>,
        root: PathBuf,
    ) -> (Sandboxes, Arc<TestVcs>) {
        let vcs = Arc::new(
            TestVcs::new()
                .with_bindings(BindingSupport::Bound)
                .with_bound_root(root),
        );
        let config = Config {
            project: crate::config::ProjectConfig {
                slug: Some("project".to_string()),
                backends: Some(vec!["test".to_string()]),
            },
            ..Config::default()
        };
        let sandboxes = Sandboxes::for_test(
            config,
            vcs.clone(),
            false,
            "project".to_string(),
            records,
            selected(backend),
        )
        .with_binding(Some(WorkspaceBinding::Bound));
        (sandboxes, vcs)
    }

    #[tokio::test]
    async fn delete_prunes_for_a_bound_record_even_when_it_is_not_remote() {
        let records = TempDir::new().expect("records");
        let bound_root = TempDir::new().expect("bound root");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, vcs) = bound_orchestrator(
            records.path().to_path_buf(),
            backend,
            bound_root.path().to_path_buf(),
        );

        sandboxes.create("demo").await.expect("create");
        assert_eq!(vcs.prunes(), 0, "create does not prune");

        sandboxes
            .delete("demo", DeleteGuards::ALL)
            .await
            .expect("delete");
        assert_eq!(
            vcs.prunes(),
            1,
            "a bound sandbox asks the backend to sweep what it left"
        );
    }

    #[tokio::test]
    async fn delete_prunes_a_copied_jj_store_without_a_git_remote_fact() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new());
        let sandboxes =
            orchestrator_vcs(records.path(), backend, vcs.clone()).with_source(RecordedSource::Jj);
        sandboxes.create("demo").await.expect("create");
        let stored = current_record(records.path(), "demo");
        assert_eq!(stored.vcs(), "jj");
        assert!(!stored.remote, "jj carries no Git remote mode");

        sandboxes
            .delete("demo", DeleteGuards::ALL)
            .await
            .expect("delete");
        assert_eq!(vcs.prunes(), 1, "the VCS owns idempotent pruning");
    }

    #[tokio::test]
    async fn a_backend_that_cannot_mask_refuses_bound() {
        let records = TempDir::new().expect("records");
        let bound_root = TempDir::new().expect("bound root");
        let backend = Arc::new(TestBackend::refusing_bound());
        let (sandboxes, _vcs) = bound_orchestrator(
            records.path().to_path_buf(),
            Arc::clone(&backend),
            bound_root.path().to_path_buf(),
        );

        let error = sandboxes.create("demo").await.expect_err("cannot mask");
        let message = error.to_string();
        assert!(message.contains("mask"), "{message}");
        assert!(message.contains("copied"), "the remedy is named: {message}");
        assert_eq!(
            backend.requests().len(),
            1,
            "the refusal happens at the backend, which saw the request"
        );
        assert!(
            metadata_store::load_sandbox_at(records.path(), "demo")
                .expect("readable")
                .is_none(),
            "no record survives the refusal"
        );
    }

    #[tokio::test]
    async fn a_bound_create_binds_the_host_directory_and_masks_the_metadata() {
        let records = TempDir::new().expect("records");
        let bound_root = TempDir::new().expect("bound root");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, vcs) = bound_orchestrator(
            records.path().to_path_buf(),
            Arc::clone(&backend),
            bound_root.path().to_path_buf(),
        );

        sandboxes.create("demo").await.expect("create");

        assert_eq!(vcs.bound(), vec!["litterbox/demo"]);
        assert!(
            vcs.materialised().is_empty(),
            "a bound create copies nothing into staging"
        );

        let request = backend.requests().remove(0);
        assert_eq!(request.workspace.binding, WorkspaceBinding::Bound);
        assert_eq!(request.workspace.source, bound_root.path().to_path_buf());
        assert_eq!(
            request.workspace.masked_paths,
            vec![PathBuf::from(".git"), PathBuf::from(".jj")]
        );
    }

    #[tokio::test]
    async fn a_failed_bound_create_deletes_the_branch_and_its_host_directory() {
        let records = TempDir::new().expect("records");
        let bound_root = TempDir::new().expect("bound root");
        let backend = Arc::new(TestBackend::failing());
        let (sandboxes, vcs) = bound_orchestrator(
            records.path().to_path_buf(),
            backend,
            bound_root.path().to_path_buf(),
        );

        sandboxes.create("demo").await.expect_err("create fails");

        // `delete_branch` owns releasing the host directory a bound sandbox
        // lived in, so the branch deletion is the cleanup the failure takes.
        assert!(
            vcs.deleted().contains(&"demo".to_string()),
            "the branch and its directory are released: {:?}",
            vcs.deleted()
        );
    }

    #[tokio::test]
    async fn a_bound_record_repairs_against_its_directory_and_keeps_its_binding() {
        let records = TempDir::new().expect("records");
        let bound_root = TempDir::new().expect("bound root");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, vcs) = bound_orchestrator(
            records.path().to_path_buf(),
            Arc::clone(&backend),
            bound_root.path().to_path_buf(),
        );
        sandboxes.create("demo").await.expect("create");
        backend.mark_missing("demo");

        let performed = sandboxes
            .exec("demo", &["true".to_string()])
            .await
            .expect("the command repairs the sandbox");
        assert_eq!(performed.value.exit_code, 0);
        assert!(
            vcs.materialised().is_empty(),
            "a bound repair materialises nothing"
        );
        assert!(
            vcs.bound().len() >= 2,
            "create and repair both ask: {:?}",
            vcs.bound()
        );

        let stored = metadata_store::load_sandbox_at(records.path(), "demo")
            .expect("readable")
            .expect("persisted");
        let metadata_store::LoadedSandbox::Current(stored) = stored else {
            panic!("a record written now is current");
        };
        assert_eq!(
            stored.binding(),
            WorkspaceBinding::Bound,
            "the record keeps the binding it was created with"
        );
    }

    #[tokio::test]
    async fn a_record_from_another_tool_is_listed_and_refused_directly() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, _vcs) =
            orchestrator(dir.path(), records.path().to_path_buf(), backend, None);

        let mut stored = record("demo", "test");
        stored.vcs = Some("jj".to_string());
        metadata_store::store_sandbox_at(sandboxes.records_dir(), "demo", &stored).expect("store");

        let listing = sandboxes.list().expect("list");
        assert!(
            listing.sandboxes.iter().any(|record| record.name == "demo"),
            "another tool's record is listed: {:?}",
            listing.sandboxes
        );
        assert_eq!(
            listing.sources.get("demo").map(String::as_str),
            Some("clean")
        );
        assert!(
            !listing.corrupt.iter().any(|line| line.contains("jj")),
            "the tool is not corrupt: {:?}",
            listing.corrupt
        );

        // Composition selects the record's tool before the orchestrator is
        // built; reaching this guard means the caller built the wrong one.
        let error = sandboxes.inspect("demo").await.expect_err("wrong tool");
        let message = error.to_string();
        assert!(message.contains("jj"), "{message}");
        assert!(message.contains("git"), "{message}");
    }

    #[tokio::test]
    async fn create_refuses_when_no_binding_is_configured() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, vcs) =
            orchestrator(dir.path(), records.path().to_path_buf(), backend, None);
        let sandboxes = sandboxes.with_binding(None);

        let error = sandboxes.create("demo").await.expect_err("no binding");
        let message = error.to_string();
        assert!(message.contains("binding"), "{message}");
        assert!(message.contains("config.local.toml"), "{message}");
        assert!(
            vcs.prepared().is_empty(),
            "nothing is made when the key is missing"
        );
    }

    #[tokio::test]
    async fn bound_is_refused_when_the_vcs_only_copies() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, vcs) =
            orchestrator(dir.path(), records.path().to_path_buf(), backend, None);
        let sandboxes = sandboxes.with_binding(Some(WorkspaceBinding::Bound));

        let error = sandboxes.create("demo").await.expect_err("cannot bind");
        let message = error.to_string();
        assert!(message.contains("bound"), "{message}");
        assert!(message.contains("copied"), "{message}");
        assert!(
            vcs.prepared().is_empty(),
            "nothing is made when the combination is refused"
        );
    }

    #[tokio::test]
    async fn list_and_delete_do_not_need_a_configured_binding() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, _vcs) =
            orchestrator(dir.path(), records.path().to_path_buf(), backend, None);
        sandboxes
            .create("demo")
            .await
            .expect("the helper configures copied");

        let sandboxes = sandboxes.with_binding(None);
        assert_eq!(sandboxes.list().expect("list").sandboxes.len(), 1);
        sandboxes
            .delete("demo", DeleteGuards::ALL)
            .await
            .expect("delete");
    }

    #[tokio::test]
    async fn create_persists_a_record_and_delete_removes_both_halves() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, vcs) =
            orchestrator(dir.path(), records.path().to_path_buf(), backend, None);

        let created = sandboxes.create("demo").await.expect("create");
        assert_eq!(created.value.name, "demo");
        assert_eq!(created.value.backend, "test");

        let stored = metadata_store::load_sandbox_at(records.path(), "demo")
            .expect("readable")
            .expect("persisted");
        let metadata_store::LoadedSandbox::Current(stored) = stored else {
            panic!("a record written now is current");
        };
        assert_eq!(stored.branch_name, "litterbox/demo");
        assert!(!stored.remote);
        assert_eq!(vcs.prepared(), vec!["demo"]);

        sandboxes
            .delete("demo", DeleteGuards::ALL)
            .await
            .expect("delete");
        assert!(
            metadata_store::load_sandbox_at(records.path(), "demo")
                .expect("readable")
                .is_none(),
            "the record is gone"
        );
        assert!(
            vcs.deleted().contains(&"demo".to_string()),
            "the branch is removed: {:?}",
            vcs.deleted()
        );

        sandboxes
            .delete("demo", DeleteGuards::ALL)
            .await
            .expect("a second delete");
    }

    #[tokio::test]
    async fn pause_and_resume_are_observable_through_the_orchestrator() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, _vcs) =
            orchestrator(dir.path(), records.path().to_path_buf(), backend, None);
        sandboxes.create("demo").await.expect("create");

        sandboxes.pause("demo").await.expect("pause");
        assert_eq!(
            sandboxes.status("demo").await.expect("status"),
            crate::sandbox::contract::SandboxStatus::Paused
        );
        sandboxes.resume("demo").await.expect("resume");
        assert_eq!(
            sandboxes.status("demo").await.expect("status"),
            crate::sandbox::contract::SandboxStatus::Active
        );
    }

    #[tokio::test]
    async fn a_paused_sandbox_refuses_exec_before_the_backend() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, _vcs) =
            orchestrator(dir.path(), records.path().to_path_buf(), backend, None);
        sandboxes.create("demo").await.expect("create");
        sandboxes.pause("demo").await.expect("pause");

        let error = sandboxes
            .exec("demo", &["true".to_string()])
            .await
            .expect_err("paused exec is refused");
        assert!(
            matches!(error, Error::Paused { ref name } if name == "demo"),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_missing_sandbox_is_repaired_on_the_next_command() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, vcs) = orchestrator(
            dir.path(),
            records.path().to_path_buf(),
            backend.clone(),
            None,
        );
        sandboxes.create("demo").await.expect("create");
        backend.mark_missing("demo");

        let performed = sandboxes
            .exec("demo", &["true".to_string()])
            .await
            .expect("the command repairs the sandbox");
        assert_eq!(performed.value.exit_code, 0);
        let recovery = performed.recovery.expect("the repair is reported");
        assert_eq!(recovery.sandbox, "demo");
        assert_eq!(recovery.branch, "litterbox/demo");
        assert_eq!(
            vcs.restored_workspaces(),
            vec![("litterbox/demo".to_string(), "0123456789abcdef".to_string())],
            "repair restores the workspace once at the sandbox revision"
        );
    }

    #[tokio::test]
    async fn a_pending_repair_materialises_the_sandbox_branch() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(
            TestVcs::new()
                .with_tip("shared-tip")
                .with_sandbox_tip("sandbox-tip"),
        );
        let sandboxes = orchestrator_vcs(records.path(), backend.clone(), vcs.clone());
        sandboxes.create("demo").await.expect("create");
        backend.mark_missing("demo");

        let performed = sandboxes
            .exec("demo", &["true".to_string()])
            .await
            .expect("the command repairs the sandbox");
        let recovery = performed.recovery.expect("the repair is reported");
        assert_eq!(recovery.source, "sandbox");
        assert_eq!(recovery.fallback, None);
        assert_eq!(
            vcs.materialised()
                .last()
                .map(|(_, revision)| revision.as_str()),
            Some("sandbox-tip"),
            "the sandbox branch is the materialise source"
        );
    }

    #[tokio::test]
    async fn a_repair_without_a_sandbox_branch_uses_and_reports_the_shared_branch() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(
            TestVcs::new()
                .with_tip("shared-tip")
                .without_sandbox_branch(),
        );
        let sandboxes = orchestrator_vcs(records.path(), backend.clone(), vcs.clone());
        sandboxes.create("demo").await.expect("create");
        backend.mark_missing("demo");

        let performed = sandboxes
            .exec("demo", &["true".to_string()])
            .await
            .expect("the command repairs the sandbox");
        let recovery = performed.recovery.expect("the repair is reported");
        assert_eq!(recovery.source, "shared");
        let fallback = recovery.fallback.expect("the fallback is reported");
        assert!(
            fallback.contains("refs/litterbox/workspaces/demo"),
            "{fallback}"
        );
        assert!(fallback.contains("fsck --lost-found"), "{fallback}");
        assert!(fallback.contains("Do not push"), "{fallback}");
        assert_eq!(
            vcs.materialised()
                .last()
                .map(|(_, revision)| revision.as_str()),
            Some("shared-tip"),
            "the shared branch is the fallback source"
        );
    }

    #[tokio::test]
    async fn a_jj_repair_without_a_sandbox_workspace_reports_the_operation_log() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(
            TestVcs::new()
                .with_tip("shared-tip")
                .without_sandbox_branch(),
        );
        let mut sandboxes = orchestrator_vcs(records.path(), backend.clone(), vcs);
        sandboxes.create("demo").await.expect("create");
        let mut stored = current_record(records.path(), "demo");
        stored.vcs = Some("jj".to_string());
        metadata_store::store_sandbox_at(records.path(), "demo", &stored).expect("store");
        sandboxes.source = RecordedSource::Jj;
        backend.mark_missing("demo");

        let performed = sandboxes
            .exec("demo", &["true".to_string()])
            .await
            .expect("the command repairs the sandbox");
        let fallback = performed
            .recovery
            .expect("the repair is reported")
            .fallback
            .expect("the fallback is reported");
        assert!(fallback.contains("jj op log"), "{fallback}");
        assert!(fallback.contains("workspace add"), "{fallback}");
        assert!(!fallback.contains("fsck"), "{fallback}");
    }

    #[tokio::test]
    async fn a_repair_without_either_branch_is_unavailable() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(
            TestVcs::new()
                .without_shared_branch()
                .without_sandbox_branch(),
        );
        let sandboxes = orchestrator_vcs(records.path(), backend.clone(), vcs);
        sandboxes.create("demo").await.expect("create");
        backend.mark_missing("demo");

        let error = sandboxes
            .exec("demo", &["true".to_string()])
            .await
            .expect_err("no durable ref remains");
        assert!(matches!(error, Error::Unavailable { .. }), "{error:?}");
    }

    #[tokio::test]
    async fn an_open_resolution_survives_repair() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new().with_conflicts_for("resolution-revision", &["file.txt"]));
        let sandboxes = orchestrator_vcs(records.path(), backend.clone(), vcs.clone());
        sandboxes.create("demo").await.expect("create");
        sandboxes
            .begin_resolution("demo")
            .await
            .expect("the conflict is open");
        backend.mark_missing("demo");

        let performed = sandboxes
            .exec("demo", &["true".to_string()])
            .await
            .expect("repair keeps the resolution");
        assert_eq!(
            performed.recovery.expect("the repair is reported").source,
            "sandbox"
        );
        assert_eq!(
            vcs.materialised()
                .last()
                .map(|(_, revision)| revision.as_str()),
            Some("resolution-revision"),
            "the revision under resolution is materialised"
        );
        assert_eq!(
            vcs.restored_workspaces(),
            vec![(
                "litterbox/demo".to_string(),
                "resolution-revision".to_string()
            )],
            "repair restores the resolution workspace once"
        );

        let stored = metadata_store::load_sandbox_at(records.path(), "demo")
            .expect("load")
            .expect("present");
        let metadata_store::LoadedSandbox::Current(stored) = stored else {
            panic!("a record written now is current");
        };
        assert!(
            stored.resolution.is_some(),
            "the resolution record survives the repair"
        );
    }

    #[tokio::test]
    async fn a_repair_cannot_preserve_a_resolution_without_the_sandbox_branch() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new().with_conflicts_for("resolution-revision", &["file.txt"]));
        let sandboxes = orchestrator_vcs(records.path(), backend.clone(), vcs.clone());
        sandboxes.create("demo").await.expect("create");
        sandboxes
            .begin_resolution("demo")
            .await
            .expect("the conflict is open");
        vcs.forget_sandbox_branch();
        backend.mark_missing("demo");

        let error = sandboxes
            .exec("demo", &["true".to_string()])
            .await
            .expect_err("the resolution cannot be reconstructed");
        assert!(matches!(error, Error::Unavailable { .. }), "{error:?}");
        assert!(error.to_string().contains("open resolution"), "{error}");

        let stored = metadata_store::load_sandbox_at(records.path(), "demo")
            .expect("load")
            .expect("present");
        let metadata_store::LoadedSandbox::Current(stored) = stored else {
            panic!("a record written now is current");
        };
        assert!(
            stored.resolution.is_some(),
            "the refusal does not clear the resolution"
        );
    }

    #[tokio::test]
    async fn delete_refuses_a_running_sandbox_without_ignore_running() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new());
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs);
        sandboxes.create("demo").await.expect("create");

        let error = sandboxes
            .delete("demo", DeleteGuards::NONE)
            .await
            .expect_err("a running sandbox is guarded");
        assert!(error.to_string().contains("--ignore-running"), "{error}");

        let deletion = sandboxes
            .delete(
                "demo",
                DeleteGuards {
                    running: true,
                    ..DeleteGuards::NONE
                },
            )
            .await
            .expect("the flag permits the delete");
        assert!(
            deletion
                .branches
                .iter()
                .any(|name| name == "litterbox/demo")
        );
        assert!(
            deletion
                .branches
                .iter()
                .any(|name| name == "refs/litterbox/workspaces/demo")
        );
    }

    #[tokio::test]
    async fn delete_refuses_unmerged_work_and_names_both_guards_when_running() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new().with_ancestor(false));
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs);
        sandboxes.create("demo").await.expect("create");

        let error = sandboxes
            .delete("demo", DeleteGuards::NONE)
            .await
            .expect_err("running and unmerged are both guarded");
        let message = error.to_string();
        assert!(message.contains("--ignore-running"), "{message}");
        assert!(message.contains("--ignore-unmerged"), "{message}");

        let error = sandboxes
            .delete(
                "demo",
                DeleteGuards {
                    running: true,
                    ..DeleteGuards::NONE
                },
            )
            .await
            .expect_err("the unmerged guard remains");
        assert!(error.to_string().contains("--ignore-unmerged"), "{error}");

        sandboxes
            .delete(
                "demo",
                DeleteGuards {
                    running: true,
                    unmerged: true,
                    ..DeleteGuards::NONE
                },
            )
            .await
            .expect("both flags permit the delete");
    }

    #[tokio::test]
    async fn delete_refuses_a_corrupt_record_without_ignore_invalid() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new());
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs);
        std::fs::write(records.path().join("demo.toml"), "not = [valid").expect("write");

        let error = sandboxes
            .delete("demo", DeleteGuards::NONE)
            .await
            .expect_err("a corrupt record needs its own flag");
        assert!(error.to_string().contains("--ignore-invalid"), "{error}");

        let deletion = sandboxes
            .delete(
                "demo",
                DeleteGuards {
                    invalid: true,
                    ..DeleteGuards::NONE
                },
            )
            .await
            .expect("the invalid flag permits the delete");
        assert!(deletion.record_path.is_some());
    }

    #[tokio::test]
    async fn delete_reports_unused_guard_flags() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new());
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs);
        sandboxes.create("demo").await.expect("create");

        let deletion = sandboxes
            .delete("demo", DeleteGuards::ALL)
            .await
            .expect("all flags permit the delete");
        assert!(
            deletion
                .unused
                .iter()
                .any(|flag| flag == "--ignore-invalid"),
            "{:?}",
            deletion.unused
        );
        assert!(
            deletion
                .unused
                .iter()
                .any(|flag| flag == "--ignore-unmerged"),
            "{:?}",
            deletion.unused
        );
    }

    #[tokio::test]
    async fn delete_refuses_a_staging_workspace_as_unmerged() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let staging = PathBuf::from("/tmp/litterbox-staging");
        let vcs = Arc::new(TestVcs::new().with_staging(staging.clone()));
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs);
        sandboxes.create("demo").await.expect("create");

        let error = sandboxes
            .delete(
                "demo",
                DeleteGuards {
                    running: true,
                    ..DeleteGuards::NONE
                },
            )
            .await
            .expect_err("the staging workspace is unmerged work");
        assert!(error.to_string().contains("--ignore-unmerged"), "{error}");
        assert!(error.to_string().contains("staging"), "{error}");

        let deletion = sandboxes
            .delete(
                "demo",
                DeleteGuards {
                    running: true,
                    unmerged: true,
                    ..DeleteGuards::NONE
                },
            )
            .await
            .expect("the flag permits the delete");
        assert_eq!(deletion.staging, Some(staging));
    }

    #[tokio::test]
    async fn an_absent_sandbox_revision_is_reported_with_the_continuation() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new().with_conflicts_for("resolution-revision", &["file.txt"]));
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs.clone());
        sandboxes.create("demo").await.expect("create");
        sandboxes
            .begin_resolution("demo")
            .await
            .expect("the conflict is open");
        vcs.forget_sandbox_branch();

        let status = sandboxes.source_status("demo").await.expect("status");
        assert_eq!(status.state, "resolving");
        assert!(status.sandbox.is_none());
        assert_eq!(status.ours.as_deref(), Some("0123456789abcdef"));
        let next = status.next.expect("the continuation is reported");
        assert!(next.contains("fsck"), "{next}");
        assert!(next.contains("--ignore-unmerged"), "{next}");

        let report = sandboxes.report("demo").await.expect("report");
        assert!(report.sandbox.is_none());
        assert_eq!(report.state, "resolving");
        assert_eq!(
            report.ours.as_ref().map(|ours| ours.as_str()),
            Some("0123456789abcdef"),
            "the recorded parent is in the status"
        );
        assert!(
            report
                .next
                .as_deref()
                .is_some_and(|next| next.contains("fsck")),
            "{:?}",
            report.next
        );
    }

    #[tokio::test]
    async fn an_absent_jj_sandbox_is_reported_with_the_operation_log() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new().with_conflicts_for("resolution-revision", &["file.txt"]));
        let mut sandboxes = orchestrator_vcs(records.path(), backend, vcs.clone());
        sandboxes.create("demo").await.expect("create");
        sandboxes
            .begin_resolution("demo")
            .await
            .expect("the conflict is open");
        let mut stored = current_record(records.path(), "demo");
        stored.vcs = Some("jj".to_string());
        metadata_store::store_sandbox_at(records.path(), "demo", &stored).expect("store");
        sandboxes.source = RecordedSource::Jj;
        vcs.forget_sandbox_branch();

        let status = sandboxes.source_status("demo").await.expect("status");
        let next = status.next.expect("the continuation is reported");
        assert!(next.contains("jj op log"), "{next}");
        assert!(next.contains("workspace add"), "{next}");
        assert!(!next.contains("fsck"), "{next}");
    }

    #[tokio::test]
    async fn the_source_state_matrix_covers_list_commands_pause_resume_status_create_and_delete() {
        for (index, state) in ["clean", "diverged", "resolving"].iter().enumerate() {
            let records = TempDir::new().expect("records");
            let backend = Arc::new(TestBackend::new());
            let mut vcs = TestVcs::new().with_conflicts_for("resolution-revision", &["file.txt"]);
            if *state == "diverged" {
                vcs = vcs.with_ancestor(false);
            }
            let sandboxes = orchestrator_vcs(records.path(), backend.clone(), Arc::new(vcs));
            let name = format!("demo{index}");
            sandboxes.create(&name).await.expect("create");

            if *state == "diverged" {
                let mut stored = current_record(records.path(), &name);
                stored.merge = Some(metadata_store::StoredMerge {
                    base: "base".to_string(),
                    ours: "ours".to_string(),
                    theirs: "theirs".to_string(),
                });
                metadata_store::store_sandbox_at(records.path(), &name, &stored).expect("store");
            }
            if *state == "resolving" {
                sandboxes
                    .begin_resolution(&name)
                    .await
                    .expect("the conflict is open");
            }

            let status = sandboxes.source_status(&name).await.expect("status");
            assert_eq!(status.state, *state, "status for {state}");
            let listing = sandboxes.list().expect("list");
            assert_eq!(
                listing.sources.get(&name).map(String::as_str),
                Some(*state),
                "list for {state}"
            );

            let performed = sandboxes
                .exec(&name, &["true".to_string()])
                .await
                .expect("the command runs");
            let block = performed.block().expect("the block is reported");
            assert_eq!(block.state, *state, "block for {state}");

            sandboxes.pause(&name).await.expect("pause");
            sandboxes.resume(&name).await.expect("resume");
            assert_eq!(
                sandboxes.source_status(&name).await.expect("status").state,
                *state,
                "pause and resume leave the source state"
            );

            let conflict = sandboxes
                .create(&name)
                .await
                .expect_err("create on an existing sandbox is a conflict");
            assert!(matches!(conflict, Error::Conflict { .. }), "{conflict:?}");

            if *state != "clean" {
                let guarded = sandboxes
                    .delete(
                        &name,
                        DeleteGuards {
                            running: true,
                            ..DeleteGuards::NONE
                        },
                    )
                    .await
                    .expect_err("the unmerged guard holds");
                assert!(
                    guarded.to_string().contains("--ignore-unmerged"),
                    "{guarded}"
                );
            }

            let deletion = sandboxes
                .delete(&name, DeleteGuards::ALL)
                .await
                .expect("all flags delete the sandbox");
            assert!(deletion.record_path.is_some());
        }
    }

    #[tokio::test]
    async fn sandbox_reconcile_actions_follow_the_source_state() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new());
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs);
        sandboxes.create("clean").await.expect("create");
        let clean = sandboxes
            .begin_resolution("clean")
            .await
            .expect_err("there is nothing to resolve");
        assert!(clean.to_string().contains("nothing to resolve"), "{clean}");

        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new().with_conflicts_for("resolution-revision", &["file.txt"]));
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs);
        sandboxes.create("open").await.expect("create");
        sandboxes
            .begin_resolution("open")
            .await
            .expect("the conflict opens");
        let second = sandboxes
            .begin_resolution("open")
            .await
            .expect_err("a second begin is refused");
        assert!(second.to_string().contains("already open"), "{second}");
        sandboxes
            .abandon_resolution("open")
            .await
            .expect("abandon closes it");
        let again = sandboxes
            .abandon_resolution("open")
            .await
            .expect_err("abandon with no resolution is refused");
        assert!(again.to_string().contains("no resolution"), "{again}");
    }

    #[tokio::test]
    async fn a_paused_sandbox_refuses_begin_resolution() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new().with_conflicts_for("resolution-revision", &["file.txt"]));
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs);
        sandboxes.create("demo").await.expect("create");
        sandboxes.pause("demo").await.expect("pause");

        let error = sandboxes
            .begin_resolution("demo")
            .await
            .expect_err("a paused begin is refused");
        assert!(
            matches!(error, Error::Paused { ref name } if name == "demo"),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_paused_sandbox_refuses_finish_and_abandon_but_answers_status() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new().with_conflicts_for("resolution-revision", &["file.txt"]));
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs);
        sandboxes.create("demo").await.expect("create");
        sandboxes
            .begin_resolution("demo")
            .await
            .expect("the conflict is open");
        sandboxes.pause("demo").await.expect("pause");

        let finish = sandboxes
            .finish_resolution("demo")
            .await
            .expect_err("a paused finish is refused");
        assert!(matches!(finish, Error::Paused { .. }), "{finish:?}");
        let abandon = sandboxes
            .abandon_resolution("demo")
            .await
            .expect_err("a paused abandon is refused");
        assert!(matches!(abandon, Error::Paused { .. }), "{abandon:?}");

        let status = sandboxes
            .source_status("demo")
            .await
            .expect("status answers");
        assert_eq!(status.state, "resolving");
        assert!(status.resolution);
    }

    #[tokio::test]
    async fn source_status_reports_diverged_when_a_merge_is_held() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new());
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs);
        sandboxes.create("demo").await.expect("create");
        let mut stored = current_record(records.path(), "demo");
        stored.merge = Some(metadata_store::StoredMerge {
            base: "base".to_string(),
            ours: "ours".to_string(),
            theirs: "theirs".to_string(),
        });
        metadata_store::store_sandbox_at(records.path(), "demo", &stored).expect("store");

        let status = sandboxes.source_status("demo").await.expect("status");
        assert_eq!(status.state, "diverged");
        assert!(
            status
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("unsaved work")),
            "{:?}",
            status.reason
        );
    }

    #[tokio::test]
    async fn source_status_reports_resolving_and_the_workspace_block_does_too() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new().with_conflicts_for("resolution-revision", &["file.txt"]));
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs);
        sandboxes.create("demo").await.expect("create");
        sandboxes
            .begin_resolution("demo")
            .await
            .expect("the conflict is open");

        let status = sandboxes.source_status("demo").await.expect("status");
        assert_eq!(status.state, "resolving");
        assert!(status.resolution);
        assert_eq!(status.conflicts.len(), 1, "{:?}", status.conflicts);
        assert_eq!(status.conflicts[0].path, "file.txt");

        let performed = sandboxes
            .exec("demo", &["true".to_string()])
            .await
            .expect("the tool runs during resolution");
        let block = performed.block().expect("the block is reported");
        assert_eq!(block.state, "resolving");
    }

    #[tokio::test]
    async fn a_command_clears_resolved_paths_from_the_workspace_block() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(
            TestVcs::new()
                .with_tip("branch-tip")
                .with_sandbox_tip("resolution-revision")
                .with_synced("synced")
                .with_observed_tree("edited")
                .with_conflicts_for("resolution-revision", &["file.txt"])
                .with_conflicts_for("snapshot", &[]),
        );
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs);
        sandboxes.create("demo").await.expect("create");
        let mut stored = current_record(records.path(), "demo");
        stored.resolution = Some(metadata_store::StoredResolution {
            phase: metadata_store::ResolutionPhase::Resolving,
            resolved: None,
            synced: "synced".to_string(),
            ours: "ours".to_string(),
            conflict: "resolution-revision".to_string(),
            theirs: "branch-tip".to_string(),
        });
        metadata_store::store_sandbox_at(records.path(), "demo", &stored).expect("store");

        let performed = sandboxes
            .exec("demo", &["true".to_string()])
            .await
            .expect("exec");

        let block = performed.block().expect("block");
        assert!(
            block.conflicts.is_empty(),
            "the resolved path is gone: {block:?}"
        );
        assert!(
            block.resolution.expect("resolution").conflicts.is_empty(),
            "the resolution view reads the post-snapshot revision"
        );
    }

    #[tokio::test]
    async fn a_status_during_resolution_reports_the_sandbox_conflicts() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(
            TestVcs::new()
                .with_sandbox_tip("conflict-revision")
                .with_conflicts_for("conflict-revision", &["file.txt"]),
        );
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs);
        sandboxes.create("demo").await.expect("create");
        let mut stored = current_record(records.path(), "demo");
        stored.resolution = Some(metadata_store::StoredResolution {
            phase: metadata_store::ResolutionPhase::Resolving,
            resolved: None,
            synced: "base".to_string(),
            ours: "ours".to_string(),
            conflict: "conflict-revision".to_string(),
            theirs: "branch".to_string(),
        });
        metadata_store::store_sandbox_at(records.path(), "demo", &stored).expect("store");

        let status = sandboxes.source_status("demo").await.expect("status");

        assert!(status.resolution);
        assert_eq!(status.state, "resolving");
        assert_eq!(status.conflicts.len(), 1, "{:?}", status.conflicts);
        assert_eq!(status.conflicts[0].path, "file.txt");
    }

    #[tokio::test]
    async fn observed_conflicts_diverge_reports_but_not_the_record_only_listing() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new().with_conflicts(&["file.txt"]));
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs);
        metadata_store::store_sandbox_at(records.path(), "demo", &record("demo", "test"))
            .expect("store");

        let report = sandboxes.report("demo").await.expect("report");
        let history = sandboxes.history("demo").await.expect("history");
        let status = sandboxes.source_status("demo").await.expect("status");
        let listing = sandboxes.list().expect("list");

        assert_eq!(report.state, "diverged");
        assert_eq!(history.state, "diverged");
        assert_eq!(status.state, "diverged");
        assert_eq!(
            listing.sources.get("demo").map(String::as_str),
            Some("clean"),
            "listing derives state from the record alone"
        );
    }

    #[tokio::test]
    async fn publishing_blocks_workspace_work_but_allows_restore_and_delete() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new().with_history(vec![
            HistoryStep {
                revision: Revision::new("branch"),
                time: 2,
                description: "current".to_string(),
                synced: false,
            },
            HistoryStep {
                revision: Revision::new("target"),
                time: 1,
                description: "older".to_string(),
                synced: false,
            },
        ]));
        let sandboxes = orchestrator_vcs(records.path(), backend.clone(), vcs.clone());
        sandboxes.create("demo").await.expect("create");
        let mut stored = current_record(records.path(), "demo");
        stored.resolution = Some(metadata_store::StoredResolution {
            phase: metadata_store::ResolutionPhase::Publishing,
            resolved: None,
            synced: "base".to_string(),
            ours: "ours".to_string(),
            conflict: "conflict".to_string(),
            theirs: "branch".to_string(),
        });
        metadata_store::store_sandbox_at(records.path(), "demo", &stored).expect("store");
        backend.calls().clear();

        for error in [
            sandboxes
                .exec("demo", &["true".to_string()])
                .await
                .expect_err("exec is blocked"),
            sandboxes
                .snapshot("demo", "snapshot")
                .await
                .expect_err("snapshot is blocked"),
            sandboxes
                .finish_resolution("demo")
                .await
                .expect_err("finish is blocked"),
        ] {
            assert!(
                error.to_string().contains("publication is incomplete"),
                "{error}"
            );
        }
        assert!(
            !backend
                .calls()
                .entries()
                .iter()
                .any(|call| call.starts_with("exec:demo:start")),
            "no ordinary command runs"
        );

        sandboxes
            .restore(
                "demo",
                "2",
                RestoreFlags {
                    discard_work: true,
                    discard_resolution: true,
                },
            )
            .await
            .expect("explicit restore is a recovery exit");
        assert!(current_record(records.path(), "demo").resolution.is_none());

        let mut stored = current_record(records.path(), "demo");
        stored.resolution = Some(metadata_store::StoredResolution {
            phase: metadata_store::ResolutionPhase::Publishing,
            resolved: None,
            synced: "base".to_string(),
            ours: "ours".to_string(),
            conflict: "conflict".to_string(),
            theirs: "branch".to_string(),
        });
        metadata_store::store_sandbox_at(records.path(), "demo", &stored).expect("store");
        sandboxes
            .delete("demo", DeleteGuards::ALL)
            .await
            .expect("delete is a recovery exit");
        assert!(
            metadata_store::load_sandbox_at(records.path(), "demo")
                .expect("load")
                .is_none()
        );
    }

    #[tokio::test]
    async fn list_pairs_records_and_branches_without_duplicates() {
        #[derive(Debug)]
        struct Case {
            name: &'static str,
            branches: Vec<&'static str>,
            create: bool,
            records: Vec<&'static str>,
            orphans: Vec<&'static str>,
        }
        for case in [
            Case {
                name: "normal",
                branches: vec!["normal"],
                create: true,
                records: vec!["normal"],
                orphans: vec![],
            },
            Case {
                name: "orphan",
                branches: vec!["orphan"],
                create: false,
                records: vec![],
                orphans: vec!["orphan"],
            },
            Case {
                name: "missing",
                branches: vec![],
                create: true,
                records: vec!["missing"],
                orphans: vec![],
            },
        ] {
            let records = TempDir::new().expect("records");
            let backend = Arc::new(TestBackend::new());
            let vcs = Arc::new(TestVcs::new().with_sandboxes(&case.branches));
            let sandboxes = orchestrator_vcs(records.path(), backend, vcs.clone());
            if case.create {
                sandboxes.create(case.name).await.expect("create");
            }

            let listing = sandboxes.list().expect("list");
            let names: Vec<&str> = listing
                .sandboxes
                .iter()
                .map(|record| record.name.as_str())
                .collect();
            assert_eq!(names, case.records, "{case:?}");
            assert_eq!(listing.orphans, case.orphans, "{case:?}");
            for name in names {
                assert_eq!(listing.sources.get(name).map(String::as_str), Some("clean"));
            }
        }
    }

    #[tokio::test]
    async fn a_cross_tool_record_does_not_hide_a_current_tool_orphan() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new().with_sandboxes(&["demo", "git-only"]));
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs);
        sandboxes.create("demo").await.expect("create");
        let mut stored = current_record(records.path(), "demo");
        stored.vcs = Some("jj".to_string());
        metadata_store::store_sandbox_at(records.path(), "demo", &stored).expect("store");

        let listing = sandboxes.list().expect("list");
        assert_eq!(listing.sandboxes.len(), 1, "every record remains listed");
        assert_eq!(listing.sandboxes[0].name, "demo");
        assert_eq!(listing.orphans, vec!["demo", "git-only"]);
    }

    #[tokio::test]
    async fn list_carries_the_source_state_from_the_record() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new());
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs);
        sandboxes.create("demo").await.expect("create");
        let mut stored = current_record(records.path(), "demo");
        stored.resolution = Some(metadata_store::StoredResolution {
            phase: metadata_store::ResolutionPhase::Resolving,
            resolved: None,
            synced: "base".to_string(),
            ours: "ours".to_string(),
            conflict: "conflict".to_string(),
            theirs: "theirs".to_string(),
        });
        metadata_store::store_sandbox_at(records.path(), "demo", &stored).expect("store");

        let listing = sandboxes.list().expect("list");
        assert_eq!(
            listing.sources.get("demo").map(String::as_str),
            Some("resolving")
        );
    }

    #[tokio::test]
    async fn bulk_pause_skips_a_record_owned_by_another_backend() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, _vcs) =
            orchestrator(dir.path(), records.path().to_path_buf(), backend, None);
        sandboxes.create("mine").await.expect("create");
        metadata_store::store_sandbox_at(records.path(), "theirs", &record("theirs", "other"))
            .expect("store");

        let summary = sandboxes.pause_listed().await.expect("pause");
        assert_eq!(summary.paused, 1);
        assert_eq!(summary.skipped, 1, "the foreign record is counted");
        assert!(summary.is_complete());
    }

    #[tokio::test]
    async fn create_on_missing_holds_one_guard_and_repairs_only_once() {
        let records = TempDir::new().expect("records");
        let calls = crate::testing::CallLog::default();
        let mut backend = TestBackend::new().with_call_log(calls.clone());
        let create_gate = backend.gate_create();
        let backend = Arc::new(backend);
        let vcs = Arc::new(TestVcs::new().with_call_log(calls.clone()));
        let sandboxes = Arc::new(
            orchestrator_vcs(records.path(), backend.clone(), vcs)
                .with_lock_policy(test_lock_policy(std::time::Duration::from_secs(1))),
        );

        let initial = {
            let sandboxes = sandboxes.clone();
            tokio::spawn(async move { sandboxes.create("demo").await })
        };
        create_gate.started().await;
        create_gate.release();
        initial.await.expect("join").expect("initial create");
        backend.mark_missing("demo");

        let repair = {
            let sandboxes = sandboxes.clone();
            tokio::spawn(async move { sandboxes.create("demo").await })
        };
        create_gate.started().await;
        let mut second = Box::pin(sandboxes.create("demo"));
        assert_pending(second.as_mut());
        create_gate.release();

        let repaired = repair.await.expect("join").expect("repair");
        assert_eq!(repaired.recovery.expect("recovery").action, "created");
        let conflict = second.await.expect_err("the repaired name now exists");
        assert!(matches!(conflict, Error::Conflict { .. }), "{conflict:?}");
        assert_eq!(backend.requests().len(), 2, "fresh create plus one repair");
        assert_eq!(
            backend
                .requests()
                .iter()
                .map(|request| request.mode)
                .collect::<Vec<_>>(),
            vec![CreateMode::Fresh, CreateMode::ReuseExisting]
        );
        assert_eq!(
            calls
                .entries()
                .iter()
                .filter(|entry| entry.starts_with("create:"))
                .count(),
            2,
            "the waiter observes active instead of repairing again"
        );
    }

    #[tokio::test]
    async fn sandbox_name_aliases_share_the_canonical_lock() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new());
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs)
            .with_lock_policy(test_lock_policy(std::time::Duration::ZERO));
        sandboxes.create("demo").await.expect("create");

        let alias = sandboxes
            .acquire_lock("../demo", "alias-test")
            .await
            .expect("the alias canonicalises before locking");
        let error = sandboxes
            .pause("demo")
            .await
            .expect_err("the canonical operation uses the same guard");
        assert!(matches!(error, Error::Locked { .. }), "{error:?}");
        drop(alias);
    }

    #[tokio::test]
    async fn staging_mutations_share_the_sandbox_guard() {
        let records = TempDir::new().expect("records");
        let calls = crate::testing::CallLog::default();
        let backend = Arc::new(TestBackend::new().with_call_log(calls.clone()));
        let vcs = Arc::new(TestVcs::new().with_call_log(calls.clone()));
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs)
            .with_lock_policy(test_lock_policy(std::time::Duration::ZERO));
        sandboxes.create("demo").await.expect("create");
        calls.clear();
        let guard = crate::orchestrator::lock::acquire(records.path(), "demo")
            .await
            .expect("held guard");

        let staged = sandboxes.stage("demo").await.expect_err("stage locks");
        assert!(matches!(staged, Error::Locked { .. }), "{staged:?}");
        let finished = sandboxes.finish("demo").await.expect_err("finish locks");
        assert!(matches!(finished, Error::Locked { .. }), "{finished:?}");
        let aborted = sandboxes
            .abort_stage("demo")
            .await
            .expect_err("abort locks");
        assert!(matches!(aborted, Error::Locked { .. }), "{aborted:?}");
        assert!(calls.entries().is_empty(), "no staging mutation ran");
        drop(guard);
    }

    #[tokio::test]
    async fn delete_waits_for_the_guard_for_current_corrupt_and_missing_records() {
        for state in ["current", "corrupt", "missing"] {
            let records = TempDir::new().expect("records");
            let calls = crate::testing::CallLog::default();
            let backend = Arc::new(TestBackend::new().with_call_log(calls.clone()));
            let vcs = Arc::new(TestVcs::new().with_call_log(calls.clone()));
            let sandboxes = orchestrator_vcs(records.path(), backend.clone(), vcs.clone())
                .with_lock_policy(test_lock_policy(std::time::Duration::ZERO));
            if state == "current" {
                sandboxes.create("demo").await.expect("create");
            }
            if state == "corrupt" {
                std::fs::write(records.path().join("demo.toml"), "not = [valid")
                    .expect("corrupt record");
            }
            calls.clear();
            let guard = crate::orchestrator::lock::acquire(records.path(), "demo")
                .await
                .expect("held guard");

            let error = sandboxes
                .delete("demo", DeleteGuards::ALL)
                .await
                .expect_err("delete must wait for the per-name guard");
            assert!(matches!(error, Error::Locked { .. }), "{state}: {error:?}");
            assert!(
                calls.entries().is_empty(),
                "{state}: no VCS or backend read"
            );
            assert!(vcs.deleted().is_empty(), "{state}: no branch mutation");
            assert!(backend.deletes().is_empty(), "{state}: no compute mutation");
            drop(guard);
        }
    }

    #[tokio::test]
    async fn bulk_pause_sorts_names_and_a_locked_name_does_not_block_the_rest() {
        let records = TempDir::new().expect("records");
        let calls = crate::testing::CallLog::default();
        let backend = Arc::new(TestBackend::new().with_call_log(calls.clone()));
        let vcs = Arc::new(TestVcs::new().with_call_log(calls.clone()));
        let sandboxes = orchestrator_vcs(records.path(), backend, vcs)
            .with_lock_policy(test_lock_policy(std::time::Duration::ZERO));
        for name in ["zeta", "alpha", "middle"] {
            sandboxes.create(name).await.expect("create");
        }
        calls.clear();
        let guard = crate::orchestrator::lock::acquire(records.path(), "alpha")
            .await
            .expect("held guard");

        let summary = sandboxes.pause_listed().await.expect("bulk pause");

        assert_eq!(summary.paused, 2);
        assert_eq!(summary.skipped, 0);
        assert_eq!(summary.failures.len(), 1, "{summary:?}");
        assert!(summary.failures[0].contains("alpha"), "{summary:?}");
        assert!(summary.failures[0].contains("timed out"), "{summary:?}");
        assert_eq!(
            calls.entries(),
            vec!["pause:middle".to_string(), "pause:zeta".to_string()]
        );
        drop(guard);
    }

    #[tokio::test]
    async fn pause_and_resume_exclude_running_exec() {
        for operation in ["pause", "resume"] {
            let records = TempDir::new().expect("records");
            let calls = crate::testing::CallLog::default();
            let mut backend = TestBackend::new().with_call_log(calls.clone());
            let exec_gate = backend.gate_exec();
            let backend = Arc::new(backend);
            let vcs = Arc::new(
                TestVcs::new()
                    .with_observed_tree("edited")
                    .with_call_log(calls.clone()),
            );
            let sandboxes = Arc::new(
                orchestrator_vcs(records.path(), backend, vcs)
                    .with_lock_policy(test_lock_policy(std::time::Duration::from_secs(1))),
            );
            sandboxes.create("demo").await.expect("create");
            calls.clear();

            let executing = {
                let sandboxes = sandboxes.clone();
                tokio::spawn(async move { sandboxes.exec("demo", &["true".to_string()]).await })
            };
            exec_gate.started().await;
            let mut waiting = Box::pin(async {
                match operation {
                    "pause" => sandboxes.pause("demo").await,
                    "resume" => sandboxes.resume("demo").await,
                    _ => unreachable!(),
                }
            });
            assert_pending(waiting.as_mut());
            exec_gate.release();
            executing.await.expect("join").expect("exec");
            waiting.await.expect("lifecycle operation");

            assert_eq!(
                calls.entries(),
                vec![
                    "exec:demo:start".to_string(),
                    "exec:demo:end".to_string(),
                    "snapshot:litterbox: snapshot after a command".to_string(),
                    format!("{operation}:demo"),
                ],
                "{operation} cannot interleave with exec or its snapshot"
            );
        }
    }

    #[tokio::test]
    async fn delete_and_pause_time_out_instead_of_interleaving_with_gated_exec() {
        let records = TempDir::new().expect("records");
        let calls = crate::testing::CallLog::default();
        let mut backend = TestBackend::new().with_call_log(calls.clone());
        let exec_gate = backend.gate_exec();
        let backend = Arc::new(backend);
        let vcs = Arc::new(
            TestVcs::new()
                .with_observed_tree("edited")
                .with_call_log(calls.clone()),
        );
        let sandboxes = Arc::new(
            orchestrator_vcs(records.path(), backend, vcs)
                .with_lock_policy(test_lock_policy(std::time::Duration::ZERO)),
        );
        sandboxes.create("demo").await.expect("create");
        calls.clear();

        let executing = {
            let sandboxes = sandboxes.clone();
            tokio::spawn(async move { sandboxes.exec("demo", &["true".to_string()]).await })
        };
        exec_gate.started().await;

        let deleted = sandboxes
            .delete("demo", DeleteGuards::ALL)
            .await
            .expect_err("delete cannot interleave with user exec");
        assert!(matches!(deleted, Error::Locked { .. }), "{deleted:?}");
        let paused = sandboxes
            .pause("demo")
            .await
            .expect_err("pause cannot interleave with user exec");
        assert!(matches!(paused, Error::Locked { .. }), "{paused:?}");
        assert_eq!(calls.entries(), vec!["exec:demo:start".to_string()]);

        exec_gate.release();
        executing.await.expect("join").expect("exec");
        assert_eq!(
            calls.entries(),
            vec![
                "exec:demo:start".to_string(),
                "exec:demo:end".to_string(),
                "snapshot:litterbox: snapshot after a command".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn exec_hold_is_observable_and_delete_waits_for_the_post_command_snapshot() {
        let records = TempDir::new().expect("records");
        let calls = crate::testing::CallLog::default();
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = events.clone();
        let observer: crate::orchestrator::lock::Observer =
            Arc::new(move |event, name, operation, _path| {
                let phase = match event {
                    crate::orchestrator::lock::Event::Waiting => "wait".to_string(),
                    crate::orchestrator::lock::Event::Contended => "contended".to_string(),
                    crate::orchestrator::lock::Event::Acquired => "acquired".to_string(),
                    crate::orchestrator::lock::Event::TimedOut => "timed-out".to_string(),
                    crate::orchestrator::lock::Event::Released { held } => {
                        format!("hold_ms={}", held.as_millis())
                    }
                };
                captured
                    .lock()
                    .expect("events")
                    .push(format!("{name}:{operation}:{phase}"));
            });
        let mut backend = TestBackend::new().with_call_log(calls.clone());
        let exec_gate = backend.gate_exec();
        let backend = Arc::new(backend);
        let vcs = Arc::new(
            TestVcs::new()
                .with_observed_tree("edited")
                .with_call_log(calls.clone()),
        );
        let sandboxes = Arc::new(
            orchestrator_vcs(records.path(), backend, vcs)
                .with_lock_policy(test_lock_policy(std::time::Duration::from_secs(1)))
                .with_lock_observer(observer),
        );
        sandboxes.create("demo").await.expect("create");
        calls.clear();
        events.lock().expect("events").clear();

        let executing = {
            let sandboxes = sandboxes.clone();
            tokio::spawn(async move { sandboxes.exec("demo", &["true".to_string()]).await })
        };
        exec_gate.started().await;
        let mut deleting = Box::pin(sandboxes.delete("demo", DeleteGuards::ALL));
        assert_pending(deleting.as_mut());
        assert!(
            events
                .lock()
                .expect("events")
                .iter()
                .any(|event| event == "demo:delete:wait"),
            "the waiting mutator carries its operation label"
        );

        exec_gate.release();
        executing.await.expect("join").expect("exec");
        deleting.await.expect("delete after the snapshot");

        assert_eq!(
            calls.entries(),
            vec![
                "exec:demo:start".to_string(),
                "exec:demo:end".to_string(),
                "snapshot:litterbox: snapshot after a command".to_string(),
                "staging:litterbox/demo".to_string(),
                "delete:demo".to_string(),
                "delete-branch:demo".to_string(),
            ],
            "delete starts only after the post-command snapshot"
        );
        let events = events.lock().expect("events");
        let exec_release = events
            .iter()
            .position(|event| event.starts_with("demo:exec:hold_ms="))
            .expect("the exec hold log carries its operation and duration");
        let delete_acquired = events
            .iter()
            .position(|event| event == "demo:delete:acquired")
            .expect("the waiter eventually acquires");
        assert!(exec_release < delete_acquired, "{events:?}");
    }

    #[tokio::test]
    async fn a_listed_project_may_run_its_setup_command() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new());
        let config = Config {
            project: crate::config::ProjectConfig {
                slug: Some("project".to_string()),
                backends: Some(vec!["test".to_string()]),
            },
            provision_definitions: vec![command_step("setup", "echo permitted")],
            backend_sequences: std::collections::BTreeMap::from([(
                "test".to_string(),
                vec!["setup".to_string()],
            )]),
            allow_project_setup: false,
            allowed_projects: vec!["project".to_string()],
            ..Config::default()
        };
        let sandboxes = Sandboxes::for_test(
            config,
            vcs.clone(),
            false,
            "project".to_string(),
            records.path().to_path_buf(),
            selected(backend.clone()),
        );

        sandboxes
            .create("demo")
            .await
            .expect("the listed project is permitted");
        let requests = backend.requests();
        let identities: Vec<&str> = requests[0]
            .provision
            .iter()
            .map(ResolvedStep::identity)
            .collect();
        assert_eq!(identities, vec!["setup"]);
    }

    #[tokio::test]
    async fn accepting_every_project_permits_its_setup_command() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, _vcs) = orchestrator_with(
            dir.path(),
            records.path().to_path_buf(),
            backend.clone(),
            Some("echo permitted".to_string()),
            true,
        );

        sandboxes
            .create("demo")
            .await
            .expect("the machine-wide grant permits it");
        let requests = backend.requests();
        assert_eq!(requests[0].provision.len(), 1);
        assert_eq!(requests[0].provision[0].identity(), "setup");
    }

    #[tokio::test]
    async fn a_resolver_failure_leaves_no_branch() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new());
        let config = Config {
            project: crate::config::ProjectConfig {
                slug: Some("project".to_string()),
                backends: Some(vec!["other".to_string()]),
            },
            provision_definitions: vec![command_step("setup", "echo refused")],
            backend_sequences: std::collections::BTreeMap::from([(
                "test".to_string(),
                vec!["setup".to_string()],
            )]),
            ..Config::default()
        };
        let sandboxes = Sandboxes::for_test(
            config,
            vcs.clone(),
            false,
            "project".to_string(),
            records.path().to_path_buf(),
            selected(backend.clone()),
        );

        let error = sandboxes.create("demo").await.expect_err("refused");
        assert!(
            matches!(
                error,
                Error::Provisioning { ref failure }
                    if failure.class
                        == crate::sandbox::contract::ProvisioningClass::Misconfigured
            ),
            "{error}"
        );
        assert!(
            vcs.prepared().is_empty(),
            "the refusal happens before a branch exists"
        );
        assert!(
            metadata_store::load_sandbox_at(records.path(), "demo")
                .expect("readable records")
                .is_none(),
            "the refusal writes no record"
        );
        assert!(backend.requests().is_empty(), "the backend was never asked");
    }

    #[tokio::test]
    async fn an_unsupported_or_unaccepted_kind_never_reaches_the_backend() {
        for (state, expected) in [
            (State::Unavailable, ProvisioningClass::Unsupported),
            (State::Degraded, ProvisioningClass::Unavailable),
        ] {
            let records = TempDir::new().expect("records");
            let backend = Arc::new(TestBackend::new().with_provision_state(state));
            let vcs = Arc::new(TestVcs::new());
            let config = Config {
                project: crate::config::ProjectConfig {
                    slug: Some("project".to_string()),
                    backends: Some(vec!["test".to_string()]),
                },
                provision_definitions: vec![devshell_step("setup", "./nix")],
                backend_sequences: std::collections::BTreeMap::from([(
                    "test".to_string(),
                    vec!["setup".to_string()],
                )]),
                allow_project_setup: true,
                ..Config::default()
            };
            let sandboxes = Sandboxes::for_test(
                config,
                vcs.clone(),
                false,
                "project".to_string(),
                records.path().to_path_buf(),
                selected(backend.clone()),
            );

            let error = sandboxes.create("demo").await.expect_err("refused");
            assert!(
                matches!(error, Error::Provisioning { ref failure } if failure.class == expected),
                "expected {expected:?}, got {error}"
            );
            assert!(
                vcs.prepared().is_empty(),
                "the refusal happens before a branch exists"
            );
            assert!(
                backend.requests().is_empty(),
                "the backend was never asked in state {state:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_request_carries_only_the_selected_backends_steps() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new());
        let config = Config {
            project: crate::config::ProjectConfig {
                slug: Some("project".to_string()),
                backends: Some(vec!["test".to_string(), "other".to_string()]),
            },
            provision_definitions: vec![
                command_step("z-first", "true"),
                command_step("a-second", "true"),
                command_step("other-only", "true"),
            ],
            backend_sequences: std::collections::BTreeMap::from([
                (
                    "test".to_string(),
                    vec!["z-first".to_string(), "a-second".to_string()],
                ),
                ("other".to_string(), vec!["other-only".to_string()]),
            ]),
            forwarding: crate::config::ForwardingConfig {
                bind: "0.0.0.0".to_string(),
            },
            ports: vec![crate::config::PortRequest {
                name: "web".to_string(),
                target: 8080,
            }],
            allow_project_setup: true,
            ..Config::default()
        };
        let sandboxes = Sandboxes::for_test(
            config,
            vcs.clone(),
            false,
            "project".to_string(),
            records.path().to_path_buf(),
            selected(backend.clone()),
        );

        sandboxes.create("demo").await.expect("create");
        let requests = backend.requests();
        let identities: Vec<&str> = requests[0]
            .provision
            .iter()
            .map(ResolvedStep::identity)
            .collect();
        assert_eq!(identities, vec!["z-first", "a-second"]);
        assert_eq!(requests[0].forward_bind, "0.0.0.0");
        assert_eq!(requests[0].ports.len(), 1);
        assert_eq!(requests[0].ports[0].name, "web");
        assert_eq!(requests[0].ports[0].target, 8080);
        let rendered = serde_json::to_string(&requests[0]).expect("serialises");
        assert!(!rendered.contains("other-only"), "{rendered}");
    }

    #[tokio::test]
    async fn a_record_from_another_project_is_refused_with_both_names() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, _vcs) =
            orchestrator(dir.path(), records.path().to_path_buf(), backend, None);

        let mut stored = record("demo", "test");
        stored.sandbox.project_slug = "another-project".to_string();
        metadata_store::store_sandbox_at(records.path(), "demo", &stored).expect("store");

        let error = sandboxes.inspect("demo").await.expect_err("refused");
        let message = error.to_string();
        assert!(message.contains("another-project"), "{message}");
        assert!(message.contains("project"), "{message}");
    }

    #[tokio::test]
    async fn a_mechanism_without_forwarding_reports_why() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, _vcs) =
            orchestrator(dir.path(), records.path().to_path_buf(), backend, None);
        sandboxes.create("demo").await.expect("create");

        match sandboxes.forwards("demo").await {
            Err(Error::Unsupported {
                operation,
                primitive,
                reason,
                remedy,
                ..
            }) => {
                assert_eq!(operation, "forward a port");
                assert!(!primitive.is_empty());
                assert!(!reason.is_empty());
                assert!(!remedy.is_empty());
            }
            other => panic!("expected an unsupported report, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_record_from_another_backend_is_refused_with_both_names() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, _vcs) =
            orchestrator(dir.path(), records.path().to_path_buf(), backend, None);

        let stored = record("demo", "other");
        metadata_store::store_sandbox_at(records.path(), "demo", &stored).expect("store");

        let error = sandboxes.inspect("demo").await.expect_err("refused");
        let message = error.to_string();
        assert!(message.contains("other"), "{message}");
        assert!(message.contains("test"), "{message}");
    }

    #[tokio::test]
    async fn consent_matches_the_hashed_project_namespace() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new());
        let mut config = Config {
            project: crate::config::ProjectConfig {
                slug: Some("project".to_string()),
                backends: Some(vec!["test".to_string()]),
            },
            provision_definitions: vec![command_step("setup", "echo permitted")],
            backend_sequences: std::collections::BTreeMap::from([(
                "test".to_string(),
                vec!["setup".to_string()],
            )]),
            allow_project_setup: false,
            ..Config::default()
        };
        let slug = crate::orchestrator::resolve_project_slug(&config).expect("slug");
        assert!(slug.starts_with("project-"), "{slug}");
        config.allowed_projects = vec![slug.clone()];
        let sandboxes = Sandboxes::for_test(
            config,
            vcs.clone(),
            false,
            slug,
            records.path().to_path_buf(),
            selected(backend),
        );
        sandboxes
            .create("demo")
            .await
            .expect("the hashed namespace is permitted");
    }

    #[tokio::test]
    async fn create_records_prepare_and_materialise() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, vcs) =
            orchestrator(dir.path(), records.path().to_path_buf(), backend, None);

        sandboxes.create("demo").await.expect("create");

        assert_eq!(vcs.prepared(), vec!["demo"]);
        assert_eq!(
            vcs.materialised(),
            vec![("litterbox/demo".to_string(), "base".to_string())]
        );
    }

    #[tokio::test]
    async fn a_project_setup_command_needs_permission() {
        let dir = scratch();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let (sandboxes, vcs) = orchestrator_with(
            dir.path(),
            records.path().to_path_buf(),
            backend,
            Some("echo setup".to_string()),
            false,
        );

        let error = sandboxes.create("demo").await.expect_err("refused");
        match &error {
            Error::Provisioning { failure } => {
                assert_eq!(
                    failure.class,
                    crate::sandbox::contract::ProvisioningClass::Denied
                );
                assert_eq!(failure.backend.as_deref(), Some("test"));
                assert_eq!(failure.step.as_deref(), Some("setup"));
                assert_eq!(failure.kind.as_deref(), Some("command"));
                assert!(failure.reason.contains("allowed-projects"), "{failure:?}");
                assert!(
                    failure.reason.contains("allow-project-setup"),
                    "{failure:?}"
                );
                assert!(
                    failure
                        .reason
                        .contains("~/.config/agentkit/litterbox/config.toml"),
                    "{failure:?}"
                );
                assert!(
                    failure
                        .remedy
                        .contains("~/.config/agentkit/litterbox/config.toml"),
                    "{failure:?}"
                );
                assert!(!failure.remedy.is_empty(), "{failure:?}");
            }
            other => panic!("expected a denial, got {other:?}"),
        }
        assert!(error.to_string().contains("setup"), "{error}");
        assert!(
            vcs.prepared().is_empty(),
            "no branch is made for a refused step"
        );
    }
}
