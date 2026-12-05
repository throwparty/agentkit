use crate::orchestrator::error::{contract_error, pending_restore_error};
use crate::orchestrator::outcome::{Performed, SourceStatus};
use crate::orchestrator::resolve::{
    Resolved, Resolver, refuse_while_publishing, require_cas_facts,
};
use crate::sandbox::contract::Error;
use crate::vcs::{Error as VcsError, Revision, Workspace as VcsWorkspace};

use super::{PausedPolicy, Sandboxes};
use crate::orchestrator::report::source_state;

impl Sandboxes {
    pub(crate) async fn begin_resolution(&self, name: &str) -> Result<Performed<Resolved>, Error> {
        let _lock = self.acquire_lock(name, "resolve-begin").await?;
        let stored = self.stored(name)?;
        if let Some(pending) = &stored.restore {
            return Err(pending_restore_error(&stored.sandbox.name, pending));
        }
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
        let current = self.stored(name)?;
        if let Some(pending) = &current.restore {
            return Err(pending_restore_error(&current.sandbox.name, pending));
        }
        refuse_while_publishing(current.resolution.as_ref(), "finish a resolution")?;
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
        let stored = self.stored(name)?;
        if let Some(pending) = &stored.restore {
            return Err(pending_restore_error(&stored.sandbox.name, pending));
        }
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
                    state: source_state(&stored, None),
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
            state,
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
}
