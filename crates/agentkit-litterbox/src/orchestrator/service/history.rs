use crate::metadata_store::StoredSandbox;
use crate::orchestrator::error::contract_error;
use crate::orchestrator::history::{
    HistoryReport, HistoryRestore, RestoreFlags, WorkspaceOutcome,
};
use crate::orchestrator::report::{Report, finalize_report, source_state};
use crate::orchestrator::restore::Restorer;
use crate::sandbox::contract::Error;
use crate::vcs::{Error as VcsError, Report as VcsReport, Revision, Workspace as VcsWorkspace};

use super::Sandboxes;
use super::refs::sandbox_ref;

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
            state,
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
        // A deferred workspace keeps its journal so a retry applies it before
        // any operation reconciles against the moved refs.
        if workspace != WorkspaceOutcome::Deferred {
            restorer.finalise_record()?;
        }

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
    pub(super) fn absent_sandbox_next(
        &self,
        stored: &StoredSandbox,
        shared: Option<&Revision>,
    ) -> String {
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
    pub(super) fn shared_fallback_note(&self, stored: &StoredSandbox) -> String {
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
}
