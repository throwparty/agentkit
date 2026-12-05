use crate::orchestrator::error::contract_error;
use crate::orchestrator::outcome::StagedMerge;
use crate::sandbox::contract::Error;
use crate::vcs::{Finished, Staged, Workspace as VcsWorkspace};

use super::Sandboxes;

impl Sandboxes {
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

}
