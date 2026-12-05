//! Resolving a conflict inside the sandbox.
//!
//! Begin opens a resolution and writes the conflicted revision into the
//! workspace, finish asks the backend whether the conflict is gone and performs
//! the host write, and abandon restores the pre-resolution tree. The working
//! copy supplies the revision while the agent edits. Finishing stores the clean
//! revision so retries do not depend on a moving working copy.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::metadata_store::{self, ResolutionPhase, StoredResolution, StoredSandbox};
use crate::orchestrator::reconcile::Reconciler;
use crate::orchestrator::service::contract_error;
use crate::sandbox::contract::Error;
use crate::sandbox::contract::WorkspaceBinding;
use crate::sandbox::selected::Selected;
use crate::vcs::{Conflict, Revision, Vcs, Workspace};

/// What one resolution action achieved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Resolved {
    /// The revision both sides agreed on when resolution began.
    pub(crate) synced: Revision,
    /// The conflicts the working copy still carries.
    pub(crate) conflicts: Vec<Conflict>,
    /// Paths the sandbox side had that the resolution dropped.
    pub(crate) dropped_from_ours: Vec<PathBuf>,
    /// Paths the shared branch had that the resolution dropped.
    pub(crate) dropped_from_theirs: Vec<PathBuf>,
}

#[cfg(test)]
type RecordWriter<'a> = dyn Fn(&Path, &str, &StoredSandbox) -> Result<(), Error> + Send + Sync + 'a;

/// The actions one sandbox's resolution can take.
pub(crate) struct Resolver<'a> {
    vcs: &'a Arc<dyn Vcs>,
    stored: &'a StoredSandbox,
    selected: &'a Selected,
    records_dir: &'a Path,
    resolution: std::sync::Mutex<Option<StoredResolution>>,
    #[cfg(test)]
    record_writer: Option<&'a RecordWriter<'a>>,
}

impl<'a> Resolver<'a> {
    /// Build a resolver for one sandbox.
    pub(crate) fn new(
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
            resolution: std::sync::Mutex::new(stored.resolution.clone()),
            #[cfg(test)]
            record_writer: None,
        }
    }

    /// Inject the per-instance record writer used by failure-resumption tests.
    #[cfg(test)]
    pub(crate) fn with_record_writer(mut self, writer: &'a RecordWriter<'a>) -> Self {
        self.record_writer = Some(writer);
        self
    }

    fn workspace(&self) -> Workspace {
        Workspace::from_branch(&self.stored.branch_name)
    }

    fn open(&self) -> Result<StoredResolution, Error> {
        self.resolution
            .lock()
            .map_err(|_| Error::failed("the resolution lock is poisoned".to_string()))?
            .clone()
            .ok_or_else(|| {
                Error::failed(
                    "no resolution is open for this sandbox; call begin first".to_string(),
                )
            })
    }

    fn record(&self, resolution: Option<StoredResolution>) -> Result<(), Error> {
        let mut updated = self.stored.clone();
        updated.resolution = resolution.clone();
        #[cfg(test)]
        if let Some(writer) = self.record_writer {
            writer(self.records_dir, &updated.sandbox.name, &updated)?;
        } else {
            metadata_store::store_sandbox_at(self.records_dir, &updated.sandbox.name, &updated)?;
        }
        #[cfg(not(test))]
        metadata_store::store_sandbox_at(self.records_dir, &updated.sandbox.name, &updated)?;
        *self
            .resolution
            .lock()
            .map_err(|_| Error::failed("the resolution lock is poisoned".to_string()))? =
            resolution;
        Ok(())
    }

    /// Refuse to resolve onto a shared tip that is already broken.
    fn reject_conflicted_branch(&self, branch: &Revision) -> Result<(), Error> {
        let conflicted = self.vcs.conflicts(branch).map_err(contract_error)?;
        if conflicted.is_empty() {
            return Ok(());
        }
        // The broken commit belongs to the user, and only they can replace
        // it. Litterbox reports it and holds until they do.
        let fix = match self.stored.vcs() {
            "jj" => {
                "for example `jj edit <revision>`, resolve, then `jj bookmark set <branch> -r @`"
            }
            _ => "for example `git commit --amend` or a new commit, then push",
        };
        Err(Error::Denied {
            operation: "resolve the shared branch".to_string(),
            reason: format!(
                "the shared branch tip already carries a conflict in {} path(s). Litterbox \
                 resolves only the merge it creates; fix the tip in your checkout and push \
                 it, {}",
                conflicted.len(),
                fix
            ),
        })
    }

    /// Open a resolution, write the conflict into the workspace, and report
    /// the conflicts it has to settle.
    pub(crate) async fn begin(&self) -> Result<Resolved, Error> {
        if let Some(open) = self.resolution.lock().ok().and_then(|open| open.clone()) {
            match open.phase {
                ResolutionPhase::Preparing => {
                    let branch = self.vcs.tip(&self.workspace()).map_err(contract_error)?;
                    if branch.as_str() != open.theirs {
                        return Err(Error::failed(
                            "the shared branch moved during conflict preparation; abandon the \
                             resolution before beginning again"
                                .to_string(),
                        ));
                    }
                    self.vcs
                        .resolve_abandon(&self.workspace(), &Revision::new(open.ours.clone()))
                        .map_err(contract_error)?;
                    return self.prepare_publication(open).await;
                }
                ResolutionPhase::Publishing => {
                    require_cas_facts(
                        &open,
                        &self.stored.sandbox.name,
                        "retry conflict publication",
                    )?;
                    return self.retry_publication(open).await;
                }
                ResolutionPhase::Resolving | ResolutionPhase::Finishing => {
                    return Err(Error::failed(format!(
                        "a resolution is already open from {}",
                        open.synced
                    )));
                }
            }
        }
        let workspace = self.workspace();
        let branch = self.vcs.tip(&workspace).map_err(contract_error)?;
        self.reject_conflicted_branch(&branch)?;

        // Record the workspace before reading the sandbox side. An edit that
        // has not been snapshotted yet is part of what the agent is resolving;
        // publishing the merge over it would drop it from `ours`.
        let reconciler = Reconciler::new(self.vcs, self.stored, self.selected, self.records_dir);
        reconciler
            .snapshot_before_resolution("litterbox: snapshot before resolution")
            .await?;

        // The shared branch is outside the sandbox lock and can move while the
        // workspace snapshot runs. Re-read it so a push to a conflicted tip
        // cannot slip between the first check and `resolve_begin`.
        let branch = self.vcs.tip(&workspace).map_err(contract_error)?;
        self.reject_conflicted_branch(&branch)?;
        let synced = self.vcs.synced(&workspace).map_err(contract_error)?;
        let ours = self.vcs.sandbox_tip(&workspace).map_err(contract_error)?;
        let open = StoredResolution {
            phase: ResolutionPhase::Preparing,
            resolved: None,
            synced: synced.as_str().to_string(),
            ours: ours.as_str().to_string(),
            conflict: String::new(),
            theirs: branch.as_str().to_string(),
        };
        self.record(Some(open.clone()))?;
        self.prepare_publication(open).await
    }

    /// Build and record a conflict only after its durable parents exist.
    async fn prepare_publication(&self, mut open: StoredResolution) -> Result<Resolved, Error> {
        let workspace = self.workspace();
        let synced = Revision::new(open.synced.clone());
        let ours = Revision::new(open.ours.clone());
        let begun = self.vcs.resolve_begin(&workspace).map_err(contract_error)?;
        let conflicts = self
            .vcs
            .conflicts_with_base(&begun.revision, Some(&synced))
            .map_err(contract_error)?;
        if conflicts.is_empty() {
            self.vcs
                .resolve_abandon(&workspace, &ours)
                .map_err(contract_error)?;
            self.record(None)?;
            return Err(Error::failed(
                "the branches merge without a conflict; there is nothing to resolve".to_string(),
            ));
        }
        open.phase = ResolutionPhase::Publishing;
        open.conflict = begun.revision.as_str().to_string();
        self.record(Some(open.clone()))?;
        self.complete_publication(open).await?;
        Ok(Resolved {
            synced,
            conflicts,
            dropped_from_ours: Vec::new(),
            dropped_from_theirs: Vec::new(),
        })
    }

    /// Retry the exact publication a durable Publishing record names.
    async fn retry_publication(&self, open: StoredResolution) -> Result<Resolved, Error> {
        let conflict = Revision::new(open.conflict.clone());
        let synced = Revision::new(open.synced.clone());
        let conflicts = self
            .vcs
            .conflicts_with_base(&conflict, Some(&synced))
            .map_err(contract_error)?;
        self.complete_publication(open).await?;
        Ok(Resolved {
            synced,
            conflicts,
            dropped_from_ours: Vec::new(),
            dropped_from_theirs: Vec::new(),
        })
    }

    /// Publish a recorded conflict, then make the editable phase durable.
    async fn complete_publication(&self, mut open: StoredResolution) -> Result<(), Error> {
        if self.stored.binding() == WorkspaceBinding::Copied {
            self.publish(
                &Revision::new(open.ours.clone()),
                &Revision::new(open.conflict.clone()),
            )
            .await
            .map_err(publication_error)?;
        }
        open.phase = ResolutionPhase::Resolving;
        self.record(Some(open)).map_err(publication_error)
    }

    /// Write a revision into a copied sandbox's workspace.
    async fn publish(&self, old: &Revision, revision: &Revision) -> Result<(), Error> {
        let reconciler = Reconciler::new(self.vcs, self.stored, self.selected, self.records_dir);
        reconciler.replace_workspace_with(revision, old).await
    }

    /// Close a resolution, failing while the working copy still conflicts.
    ///
    /// Nothing blocks the write on the report. A union legitimately drops a
    /// side, so the report names what is gone and the VCS verdict decides.
    pub(crate) fn finish(&self) -> Result<Resolved, Error> {
        let open = self.open()?;
        refuse_while_publishing(Some(&open), "finish a resolution")?;
        require_cas_facts(&open, &self.stored.sandbox.name, "finish the resolution")?;
        let workspace = self.workspace();
        let (revision, conflicts) = match open.phase {
            ResolutionPhase::Resolving => {
                let revision = self
                    .vcs
                    .working_copy_tip(&workspace)
                    .map_err(contract_error)?;
                let conflicts = self.vcs.conflicts(&revision).map_err(contract_error)?;
                if !conflicts.is_empty() {
                    return Err(Error::failed(format!(
                        "{} conflicted paths remain; resolve them before finishing",
                        conflicts.len()
                    )));
                }

                // Fix the resolved revision before the first ref write. A retry
                // never derives a different answer from a moving working copy.
                let mut finishing = open.clone();
                finishing.phase = ResolutionPhase::Finishing;
                finishing.resolved = Some(revision.as_str().to_string());
                self.record(Some(finishing))
                    .map_err(|error| finish_retry("record the resolved revision", error))?;
                (revision, conflicts)
            }
            ResolutionPhase::Finishing => {
                let Some(recorded) = open.resolved.as_ref().filter(|value| !value.is_empty())
                else {
                    return Err(Error::failed(
                        "the Finishing resolution record has no resolved revision; use explicit \
                         restore with --discard-resolution and --discard-work, then begin again"
                            .to_string(),
                    ));
                };
                let revision = Revision::new(recorded.clone());
                let conflicts = self.vcs.conflicts(&revision).map_err(|error| {
                    finish_retry("check the recorded revision", contract_error(error))
                })?;
                if !conflicts.is_empty() {
                    return Err(Error::failed(
                        "the recorded resolved revision still carries conflicts; abandon the \
                         resolution before beginning again"
                            .to_string(),
                    ));
                }
                (revision, conflicts)
            }
            ResolutionPhase::Preparing | ResolutionPhase::Publishing => {
                unreachable!("publication was refused above")
            }
        };

        let theirs = Revision::new(open.theirs.clone());
        let resolved = self
            .vcs
            .tree(&revision)
            .map_err(|error| finish_retry("read the resolved tree", contract_error(error)))?;
        let ours_revision = Revision::new(open.ours.clone());
        let ours = self
            .vcs
            .tree(&ours_revision)
            .map_err(|error| finish_retry("read the sandbox tree", contract_error(error)))?;
        let theirs_tree = self
            .vcs
            .tree(&theirs)
            .map_err(|error| finish_retry("read the shared tree", contract_error(error)))?;
        let dropped_from_ours = self
            .vcs
            .changed_paths(&ours, &resolved)
            .map_err(|error| finish_retry("compare the sandbox tree", contract_error(error)))?;
        let dropped_from_theirs = self
            .vcs
            .changed_paths(&theirs_tree, &resolved)
            .map_err(|error| finish_retry("compare the shared tree", contract_error(error)))?;

        let landed = self
            .vcs
            .tip(&workspace)
            .map_err(|error| finish_retry("read the shared tip", contract_error(error)))?;
        if landed != revision {
            match self.vcs.advance(&workspace, &revision, &theirs) {
                Ok(()) => {}
                Err(crate::vcs::Error::Raced) => {
                    let after = self.vcs.tip(&workspace).map_err(|error| {
                        finish_retry("recheck the shared tip", contract_error(error))
                    })?;
                    if after != revision {
                        return Err(Error::failed(
                            "the shared branch moved while the resolution was open; the \
                             resolution was not written. Run `sandbox-reconcile abandon`, then \
                             `sandbox-reconcile begin` against the new tip."
                                .to_string(),
                        ));
                    }
                }
                Err(error) => {
                    return Err(finish_retry(
                        "advance the shared branch",
                        contract_error(error),
                    ));
                }
            }
        }

        // Every remaining write is unconditional and idempotent. The saved
        // sandbox tip and synced baseline must both name the stable revision.
        self.vcs
            .set_sandbox_tip(&workspace, &revision)
            .map_err(|error| finish_retry("set the sandbox tip", contract_error(error)))?;
        self.vcs
            .set_synced(&workspace, &revision)
            .map_err(|error| finish_retry("set the synced revision", contract_error(error)))?;
        self.record(None)
            .map_err(|error| finish_retry("clear the resolution record", error))?;
        Ok(Resolved {
            synced: Revision::new(open.synced),
            conflicts,
            dropped_from_ours,
            dropped_from_theirs,
        })
    }

    /// Close a resolution and put the workspace back on the revision it held
    /// before the resolution began.
    pub(crate) async fn abandon(&self) -> Result<Resolved, Error> {
        let open = self.open()?;
        let workspace = self.workspace();
        if open.phase == ResolutionPhase::Preparing {
            let ours = Revision::new(open.ours.clone());
            let saved = if self.stored.binding() == WorkspaceBinding::Copied {
                Some(self.vcs.sandbox_tip(&workspace).map_err(contract_error)?)
            } else {
                None
            };
            let revision = self
                .vcs
                .resolve_abandon(&workspace, &ours)
                .map_err(contract_error)?;
            if let Some(saved) = saved {
                self.publish(&saved, &revision).await?;
            }
            self.record(None)?;
            return Ok(Resolved {
                synced: Revision::new(open.synced),
                conflicts: Vec::new(),
                dropped_from_ours: Vec::new(),
                dropped_from_theirs: Vec::new(),
            });
        }
        require_cas_facts(&open, &self.stored.sandbox.name, "abandon the resolution")?;
        let ours = Revision::new(open.ours.clone());
        // Read the saved tip before `resolve_abandon` resets it to `ours`:
        // another snapshot may have moved it, and the deletion comparison
        // needs the content the sandbox actually holds.
        let saved = if self.stored.binding() == WorkspaceBinding::Copied {
            Some(self.vcs.sandbox_tip(&workspace).map_err(contract_error)?)
        } else {
            None
        };
        let revision = self
            .vcs
            .resolve_abandon(&workspace, &ours)
            .map_err(contract_error)?;
        if let Some(saved) = saved {
            // The sandbox holds the conflict tree unless a later snapshot
            // moved the saved baseline. Deletions are relative to the content
            // the sandbox actually has, not to `ours`.
            let old = if saved == ours {
                Revision::new(open.conflict.clone())
            } else {
                saved
            };
            self.publish(&old, &revision).await?;
        }
        self.record(None)?;
        Ok(Resolved {
            synced: Revision::new(open.synced),
            conflicts: Vec::new(),
            dropped_from_ours: Vec::new(),
            dropped_from_theirs: Vec::new(),
        })
    }
}

/// Refuse records that would require a live tip to replace a durable CAS fact.
pub(crate) fn require_cas_facts(
    open: &StoredResolution,
    sandbox: &str,
    operation: &str,
) -> Result<(), Error> {
    let mut missing = Vec::new();
    if open.conflict.is_empty() {
        missing.push("conflict");
    }
    if open.theirs.is_empty() {
        missing.push("theirs");
    }
    if missing.is_empty() {
        return Ok(());
    }

    Err(Error::Denied {
        operation: operation.to_string(),
        reason: format!(
            "the resolution record for '{sandbox}' lacks the recorded {} field(s); {operation} \
             would require an unsafe live-tip fallback. Run `litterbox restore {sandbox} <step> \
             --discard-resolution --discard-work`, then run `sandbox-reconcile begin` again",
            missing.join(" and ")
        ),
    })
}

fn finish_retry(step: &str, error: Error) -> Error {
    Error::failed(format!(
        "resolution finish could not {step}: {error}; retry `sandbox-reconcile finish`. If no \
         resolution remains open, clearing the record had already completed"
    ))
}

fn publication_error(error: Error) -> Error {
    Error::failed(format!(
        "{error}; the Publishing resolution record was retained; retry \
         `sandbox-reconcile begin` or `sandbox-reconcile abandon`"
    ))
}

/// Keep unfinished publication away from ordinary workspace operations.
pub(crate) fn refuse_while_publishing(
    resolution: Option<&StoredResolution>,
    operation: &str,
) -> Result<(), Error> {
    if resolution.is_some_and(|open| {
        matches!(
            open.phase,
            ResolutionPhase::Preparing | ResolutionPhase::Publishing
        )
    }) {
        return Err(Error::Denied {
            operation: operation.to_string(),
            reason: "conflict preparation or publication is incomplete; retry \
                     `sandbox-reconcile begin`, or recover with `sandbox-reconcile abandon`, \
                     delete, or explicit restore"
                .to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
#[path = "resolve_tests.rs"]
mod resolution_tests;
