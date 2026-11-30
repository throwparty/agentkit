use std::path::Path;
use std::sync::Arc;

use crate::metadata_store::{self, RestorePhase, StoredRestore, StoredSandbox};
use crate::orchestrator::history::{RestoreFlags, WorkspaceOutcome};
use crate::orchestrator::reconcile::Reconciler;
use crate::orchestrator::service::contract_error;
use crate::orchestrator::source::{Merge, Workspace as WorkspaceAxis};
use crate::sandbox::contract::{Error, SandboxStatus, WorkspaceBinding};
use crate::sandbox::selected::Selected;
use crate::vcs::{HistoryStep, Restored, Revision, TreeId, Vcs, Workspace as VcsWorkspace};

/// The restore revision selected from history.
#[derive(Debug)]
pub(super) struct ResolvedRestore {
    pub(super) revision: Revision,
}

/// The workspace facts preflight observed without changing the workspace.
#[derive(Debug)]
pub(super) struct Preflight {
    binding: WorkspaceBinding,
    live: bool,
    workspace_tree: Option<TreeId>,
    flags: RestoreFlags,
}

/// The steps that restore one sandbox's source and workspace.
pub(super) struct Restorer<'a> {
    vcs: &'a Arc<dyn Vcs>,
    stored: &'a StoredSandbox,
    selected: &'a Selected,
    records_dir: &'a Path,
    workspace: VcsWorkspace,
}

impl<'a> Restorer<'a> {
    pub(super) fn new(
        vcs: &'a Arc<dyn Vcs>,
        stored: &'a StoredSandbox,
        selected: &'a Selected,
        records_dir: &'a Path,
    ) -> Self {
        Self {
            vcs,
            stored,
            selected,
            records_dir,
            workspace: VcsWorkspace::from_branch(&stored.branch_name),
        }
    }

    /// Resolve a step or commit and reject a conflicted target.
    pub(super) fn resolve(&self, step: &str) -> Result<ResolvedRestore, Error> {
        let steps = self.vcs.history(&self.workspace).map_err(contract_error)?;
        let index = resolve_step(&steps, step)?;
        let revision = steps[index].revision.clone();
        if !self
            .vcs
            .conflicts(&revision)
            .map_err(contract_error)?
            .is_empty()
        {
            return Err(Error::Denied {
                operation: "restore".to_string(),
                reason: format!(
                    "step {} is a conflicted commit; a restore would add another conflicted \
                     commit",
                    index + 1
                ),
            });
        }
        Ok(ResolvedRestore { revision })
    }

    /// Resolve a new request, or resume the stable target recorded by an
    /// interrupted restore without resolving a numeric step again.
    pub(super) fn resolve_target(&self, step: &str) -> Result<ResolvedRestore, Error> {
        if let Some(pending) = &self.stored.restore {
            if pending.requested != step {
                return Err(pending_restore_error(&self.stored.sandbox.name, pending));
            }
            return Ok(ResolvedRestore {
                revision: Revision::new(pending.target.clone()),
            });
        }
        self.resolve(step)
    }

    /// Reuse the original destructive-work authorization on a retry.
    pub(super) fn flags(&self, flags: RestoreFlags) -> RestoreFlags {
        self.stored
            .restore
            .as_ref()
            .map(|pending| RestoreFlags {
                discard_work: pending.discard_work,
                discard_resolution: pending.discard_resolution,
            })
            .unwrap_or(flags)
    }

    /// Check backend and workspace preconditions before changing anything.
    pub(super) async fn preflight(
        &self,
        target: &ResolvedRestore,
        flags: RestoreFlags,
    ) -> Result<Preflight, Error> {
        // Backend refusals that would only surface inside `restore` come
        // first: `--discard-work` must not destroy the workspace before the
        // operation is known to be possible.
        self.vcs
            .restore_preflight(&self.workspace, &target.revision)
            .map_err(contract_error)?;

        let reconciler = Reconciler::new(self.vcs, self.stored, self.selected, self.records_dir);
        let inspection = self.selected.core().inspect(&self.stored.sandbox).await?;
        let live = matches!(inspection.status, SandboxStatus::Active);
        let binding = self.stored.binding();
        if binding == WorkspaceBinding::Copied && matches!(inspection.status, SandboxStatus::Paused)
        {
            // Resume only restarts compute. The old workspace would be
            // snapshotted over the restored refs by the next command.
            return Err(Error::Denied {
                operation: "restore".to_string(),
                reason: "the sandbox is paused; resume it before restoring so its workspace is \
                         not left stale"
                    .to_string(),
            });
        }
        let staging = self.vcs.staging(&self.workspace);
        // A copied workspace is only readable through running compute. When
        // compute is absent or paused, skip the observation and the workspace
        // write: repair materialises the restored revision from the refs.
        let observed = if binding == WorkspaceBinding::Copied && !live {
            None
        } else {
            Some(reconciler.state_with_workspace().await?)
        };
        let (state, workspace_tree) = match &observed {
            Some((state, tree)) => (Some(*state), Some(tree.clone())),
            None => (None, None),
        };
        let loses_work = match state {
            Some(state) => {
                state.merge != Merge::None
                    || state.workspace == WorkspaceAxis::Dirty
                    || staging.is_some()
            }
            None => {
                self.stored.merge.is_some()
                    || self.stored.resolution.is_some()
                    || staging.is_some()
                    || !matches!(inspection.status, SandboxStatus::Missing)
            }
        };

        let mut hints = Vec::new();
        if loses_work && !flags.discard_work {
            hints.push("--discard-work");
        }
        if self.stored.resolution.is_some() && !flags.discard_resolution {
            hints.push("--discard-resolution");
        }
        if !hints.is_empty() {
            return Err(Error::Denied {
                operation: "restore".to_string(),
                reason: format!(
                    "the restore would discard sandbox work or an open resolution; pass {}",
                    hints.join(" and ")
                ),
            });
        }

        Ok(Preflight {
            binding,
            live,
            workspace_tree,
            flags,
        })
    }

    /// Record the workspace intent before the first destructive write.
    pub(super) fn begin_workspace(
        &self,
        step: &str,
        target: &ResolvedRestore,
        flags: RestoreFlags,
    ) -> Result<(), Error> {
        if self.stored.restore.is_some() {
            return Ok(());
        }
        let mut updated = self.stored.clone();
        updated.restore = Some(StoredRestore {
            requested: step.to_string(),
            target: target.revision.as_str().to_string(),
            phase: RestorePhase::Workspace,
            discard_work: flags.discard_work,
            discard_resolution: flags.discard_resolution,
            workspace: None,
        });
        metadata_store::store_sandbox_at(self.records_dir, &updated.sandbox.name, &updated)
    }

    /// Record that workspace application finished before moving source refs.
    pub(super) fn begin_refs(
        &self,
        step: &str,
        target: &ResolvedRestore,
        flags: RestoreFlags,
        workspace: WorkspaceOutcome,
    ) -> Result<(), Error> {
        if self
            .stored
            .restore
            .as_ref()
            .is_some_and(|pending| pending.phase == RestorePhase::Refs)
        {
            return Ok(());
        }
        let mut updated = self.stored.clone();
        updated.restore = Some(StoredRestore {
            requested: self
                .stored
                .restore
                .as_ref()
                .map(|pending| pending.requested.clone())
                .unwrap_or_else(|| step.to_string()),
            target: target.revision.as_str().to_string(),
            phase: RestorePhase::Refs,
            discard_work: flags.discard_work,
            discard_resolution: flags.discard_resolution,
            workspace: Some(workspace.as_str().to_string()),
        });
        metadata_store::store_sandbox_at(self.records_dir, &updated.sandbox.name, &updated)
    }

    /// Apply the target to a copied live workspace, or classify why that is
    /// unnecessary or deferred.
    pub(super) async fn apply_workspace(
        &self,
        target: &ResolvedRestore,
        preflight: &Preflight,
    ) -> Result<WorkspaceOutcome, Error> {
        if let Some(pending) = self
            .stored
            .restore
            .as_ref()
            .filter(|pending| pending.phase == RestorePhase::Refs)
        {
            return pending
                .workspace
                .as_deref()
                .and_then(WorkspaceOutcome::from_token)
                .ok_or_else(|| {
                    Error::failed("the restore journal has no workspace outcome".to_string())
                });
        }
        if preflight.flags.discard_work && self.vcs.staging(&self.workspace).is_some() {
            self.vcs
                .discard_stage(&self.workspace)
                .map_err(contract_error)?;
        }
        if preflight.binding == WorkspaceBinding::Copied && preflight.live {
            let tree = preflight
                .workspace_tree
                .clone()
                .expect("observed while compute is live");
            Reconciler::new(self.vcs, self.stored, self.selected, self.records_dir)
                .replace_workspace_from_tree(&target.revision, &tree)
                .await?;
            Ok(WorkspaceOutcome::Replaced)
        } else if preflight.binding == WorkspaceBinding::Bound {
            Ok(WorkspaceOutcome::UpdatedByVcs)
        } else {
            Ok(WorkspaceOutcome::Deferred)
        }
    }

    /// Restore the refs after the workspace application succeeds.
    pub(super) fn restore_revision(&self, target: &ResolvedRestore) -> Result<Restored, Error> {
        self.vcs
            .restore(&self.workspace, &target.revision)
            .map_err(contract_error)
    }

    /// Clear source state whose held work the completed restore replaced.
    pub(super) fn finalise_record(&self) -> Result<(), Error> {
        let mut updated = self.stored.clone();
        updated.merge = None;
        updated.resolution = None;
        updated.restore = None;
        metadata_store::store_sandbox_at(self.records_dir, &updated.sandbox.name, &updated)
    }
}

/// Explain how to finish an interrupted restore before starting another.
pub(crate) fn pending_restore_error(name: &str, pending: &StoredRestore) -> Error {
    Error::Denied {
        operation: "restore".to_string(),
        reason: format!(
            "restore of '{name}' to {} is incomplete; rerun `litterbox restore {name} {}` to finish it before other sandbox work",
            pending.target, pending.requested
        ),
    }
}

/// Resolve a step number or a commit ID against the listed history.
fn resolve_step(steps: &[HistoryStep], step: &str) -> Result<usize, Error> {
    if let Ok(number) = step.parse::<usize>() {
        if number == 0 || number > steps.len() {
            return Err(Error::Denied {
                operation: "restore".to_string(),
                reason: format!(
                    "step {number} is outside the {} steps the log has; run `litterbox history \
                     <name>` and pass a step it lists",
                    steps.len()
                ),
            });
        }
        return Ok(number - 1);
    }

    let matches: Vec<usize> = steps
        .iter()
        .enumerate()
        .filter(|(_, candidate)| candidate.revision.as_str().starts_with(step))
        .map(|(index, _)| index)
        .collect();
    match matches.as_slice() {
        [index] => Ok(*index),
        [] => Err(Error::Denied {
            operation: "restore".to_string(),
            reason: format!(
                "commit '{step}' is not in the log; run `litterbox history <name>` and pass a \
                 commit it lists"
            ),
        }),
        _ => Err(Error::Denied {
            operation: "restore".to_string(),
            reason: format!("commit prefix '{step}' is ambiguous; use more characters"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tempfile::TempDir;

    use super::{Preflight, Restorer, resolve_step};
    use crate::metadata_store::{self, StoredMerge, StoredResolution, StoredSandbox};
    use crate::orchestrator::history::{RestoreFlags, WorkspaceOutcome};
    use crate::sandbox::contract::{SandboxRecord, WorkspaceBinding};
    use crate::sandbox::selected::Selected;
    use crate::testing::{TestBackend, TestVcs};
    use crate::vcs::{HistoryStep, Revision, Vcs};

    fn history() -> Vec<HistoryStep> {
        vec![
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
        ]
    }

    fn stored(binding: WorkspaceBinding) -> StoredSandbox {
        StoredSandbox {
            sandbox: SandboxRecord {
                name: "demo".to_string(),
                backend: "test".to_string(),
                project_slug: "project".to_string(),
                data: toml::from_str("steps = []").expect("test backend data"),
            },
            branch_name: "litterbox/demo".to_string(),
            remote: false,
            binding: Some(binding),
            vcs: None,
            merge: None,
            resolution: None,
            restore: None,
        }
    }

    fn resolution() -> StoredResolution {
        StoredResolution {
            phase: crate::metadata_store::ResolutionPhase::Resolving,
            resolved: None,
            synced: "synced".to_string(),
            ours: "ours".to_string(),
            conflict: "conflict".to_string(),
            theirs: "theirs".to_string(),
        }
    }

    fn selected(backend: &Arc<TestBackend>) -> Selected {
        Selected::new("test", backend.clone()).with_lifecycle(backend.clone())
    }

    #[test]
    fn resolution_accepts_step_numbers_and_revision_prefixes() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let selected = selected(&backend);
        let test_vcs = Arc::new(TestVcs::new().with_history(history()));
        let vcs: Arc<dyn Vcs> = test_vcs.clone();
        let stored = stored(WorkspaceBinding::Copied);
        let restorer = Restorer::new(&vcs, &stored, &selected, records.path());

        assert_eq!(
            restorer.resolve("2").expect("step").revision.as_str(),
            "target"
        );
        assert_eq!(
            restorer
                .resolve("targ")
                .expect("revision")
                .revision
                .as_str(),
            "target"
        );
        assert!(restorer.resolve("3").is_err());
        assert!(restorer.resolve("missing").is_err());
    }

    #[test]
    fn step_resolution_rejects_ambiguous_prefixes() {
        let mut steps = history();
        steps.push(HistoryStep {
            revision: Revision::new("target-two"),
            time: 0,
            description: "oldest".to_string(),
            synced: false,
        });

        let error = resolve_step(&steps, "target").expect_err("ambiguous");

        assert!(error.to_string().contains("ambiguous"), "{error}");
    }

    #[test]
    fn resolution_refuses_a_conflicted_target() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let selected = selected(&backend);
        let test_vcs = Arc::new(
            TestVcs::new()
                .with_history(history())
                .with_conflicts_for("target", &["file.txt"]),
        );
        let vcs: Arc<dyn Vcs> = test_vcs.clone();
        let stored = stored(WorkspaceBinding::Copied);
        let restorer = Restorer::new(&vcs, &stored, &selected, records.path());

        let error = restorer.resolve("2").expect_err("conflicted target");

        assert!(error.to_string().contains("conflicted commit"), "{error}");
        assert!(test_vcs.restored().is_empty());
    }

    #[tokio::test]
    async fn preflight_requires_the_resolution_flag_before_workspace_changes() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let selected = selected(&backend);
        let test_vcs = Arc::new(TestVcs::new().with_history(history()));
        let vcs: Arc<dyn Vcs> = test_vcs.clone();
        let mut stored = stored(WorkspaceBinding::Copied);
        stored.resolution = Some(resolution());
        let restorer = Restorer::new(&vcs, &stored, &selected, records.path());
        let target = restorer.resolve("2").expect("target");

        let error = restorer
            .preflight(
                &target,
                RestoreFlags {
                    discard_work: true,
                    discard_resolution: false,
                },
            )
            .await
            .expect_err("resolution flag required");

        assert!(
            error.to_string().contains("--discard-resolution"),
            "{error}"
        );
        assert!(!error.to_string().contains("--discard-work"), "{error}");
        assert!(test_vcs.deleted_calls().is_empty());
        assert!(test_vcs.restored().is_empty());

        let preflight = restorer
            .preflight(
                &target,
                RestoreFlags {
                    discard_work: true,
                    discard_resolution: true,
                },
            )
            .await
            .expect("both flags permit preflight");
        assert_eq!(preflight.binding, WorkspaceBinding::Copied);
        assert!(preflight.live);
        assert!(preflight.workspace_tree.is_some());
    }

    #[test]
    fn record_finalisation_clears_merge_and_resolution_only() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let selected = selected(&backend);
        let test_vcs = Arc::new(TestVcs::new());
        let vcs: Arc<dyn Vcs> = test_vcs.clone();
        let mut stored = stored(WorkspaceBinding::Copied);
        stored.merge = Some(StoredMerge {
            base: "base".to_string(),
            ours: "ours".to_string(),
            theirs: "theirs".to_string(),
        });
        stored.resolution = Some(resolution());
        metadata_store::store_sandbox_at(records.path(), "demo", &stored).expect("store");
        let restorer = Restorer::new(&vcs, &stored, &selected, records.path());

        restorer.finalise_record().expect("finalise");

        let loaded = metadata_store::load_sandbox_at(records.path(), "demo")
            .expect("load")
            .expect("record");
        let metadata_store::LoadedSandbox::Current(updated) = loaded else {
            panic!("current record");
        };
        assert!(updated.merge.is_none());
        assert!(updated.resolution.is_none());
        assert_eq!(updated.branch_name, stored.branch_name);
        assert_eq!(updated.sandbox, stored.sandbox);
        assert!(test_vcs.restored().is_empty());
    }

    #[tokio::test]
    async fn bound_workspace_application_leaves_the_tree_to_the_vcs() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let selected = selected(&backend);
        let test_vcs = Arc::new(TestVcs::new().with_history(history()));
        let vcs: Arc<dyn Vcs> = test_vcs.clone();
        let stored = stored(WorkspaceBinding::Bound);
        let restorer = Restorer::new(&vcs, &stored, &selected, records.path());
        let target = restorer.resolve("2").expect("target");
        let preflight = Preflight {
            binding: WorkspaceBinding::Bound,
            live: false,
            workspace_tree: None,
            flags: RestoreFlags::default(),
        };

        let outcome = restorer
            .apply_workspace(&target, &preflight)
            .await
            .expect("bound outcome");

        assert_eq!(outcome, WorkspaceOutcome::UpdatedByVcs);
        assert!(test_vcs.deleted_calls().is_empty());
        assert!(test_vcs.restored().is_empty());
    }
}
