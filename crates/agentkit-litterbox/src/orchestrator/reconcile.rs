//! The reconciliation adapter.
//!
//! It reads the state through the contract, asks [`crate::orchestrator::source`]
//! for the steps, and executes them. It names no ref and no backend.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tempfile::TempDir;

use crate::metadata_store::{self, StoredMerge, StoredSandbox};
use crate::orchestrator::error::{contract_error, pending_restore_error};
use crate::orchestrator::outcome::{
    ConflictView, Reconciled, ResolutionView, SourceStatus, SourceStatusKind, WorkspaceBlock,
};
use crate::orchestrator::source::{self, Action, Merge, SourceState, Step};
use crate::sandbox::contract::{Error, SnapshotSelector, WorkspaceBinding};
use crate::sandbox::selected::Selected;
use crate::vcs::{Conflict, Revision, TreeId, Vcs, Workspace};

/// How many times a race with the user's own push is retried.
const MAX_ATTEMPTS: usize = 3;

/// The directory a snapshot reads, and the temporary one that may own it.
struct WorkspaceSource {
    path: PathBuf,
    _temp: Option<TempDir>,
}

/// The facts one classification read, kept for the steps that follow.
struct Observation {
    synced: Revision,
    branch: Revision,
    sandbox: Revision,
    workspace_tree: TreeId,
    source: Option<WorkspaceSource>,
    block: WorkspaceBlock,
}

/// One reconciliation attempt that lost a race and can be planned again.
#[derive(Debug)]
struct Raced;

/// The adapter between the orchestrator and the plan.
pub(crate) struct Reconciler<'a> {
    vcs: &'a Arc<dyn Vcs>,
    stored: &'a StoredSandbox,
    selected: &'a Selected,
    records_dir: &'a Path,
    merge: Mutex<Option<StoredMerge>>,
}

impl<'a> Reconciler<'a> {
    /// Build a reconciler for one operation.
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
            merge: Mutex::new(stored.merge.clone()),
        }
    }

    /// Plan and run the steps that come before a tool.
    pub(crate) async fn before(&self, action: Action) -> Result<Reconciled, Error> {
        self.run(action, None).await
    }

    /// Plan and run the snapshot that comes after a tool.
    pub(crate) async fn after(&self, message: &str) -> Result<Reconciled, Error> {
        self.run(Action::Snapshot, Some(message)).await
    }

    /// Plan and run an explicit snapshot.
    pub(crate) async fn snapshot(&self, message: &str) -> Result<Reconciled, Error> {
        self.run(Action::Snapshot, Some(message)).await
    }

    async fn run(&self, action: Action, message: Option<&str>) -> Result<Reconciled, Error> {
        if let Some(pending) = &self.stored.restore {
            return Err(pending_restore_error(&self.stored.sandbox.name, pending));
        }
        let message = message.unwrap_or("litterbox: snapshot");
        for _ in 0..MAX_ATTEMPTS {
            match self.attempt(action, message).await? {
                Ok(done) => return Ok(done),
                Err(Raced) => continue,
            }
        }
        Err(Error::failed(
            "the branch moved while the sandbox was reconciling; try again".to_string(),
        ))
    }

    async fn attempt(
        &self,
        action: Action,
        message: &str,
    ) -> Result<Result<Reconciled, Raced>, Error> {
        let (state, observed) = self.classify_with(action, false, true).await?;
        let steps = source::plan(state, action, self.vcs.capabilities().conflict_model);

        let mut block = observed.block.clone();
        match self.execute(state, &steps, &observed, message).await? {
            Ok((dropped, state)) => {
                if self.stored.resolution.is_some() {
                    self.refresh_resolution_block(&mut block).await?;
                }
                if let Some(dropped) = &dropped {
                    block.dropped = Some(dropped.as_str().to_string());
                }
                Ok(Ok(Reconciled {
                    state,
                    dropped,
                    block,
                }))
            }
            Err(Raced) => Ok(Err(Raced)),
        }
    }

    /// Re-read the conflicts the working copy carries after a plan ran.
    ///
    /// A snapshot rewrites the sandbox revision, so the pre-plan block can
    /// still list a path the command just resolved.
    async fn refresh_resolution_block(&self, block: &mut WorkspaceBlock) -> Result<(), Error> {
        let workspace = self.workspace_handle();
        let working = match self.vcs.working_copy_tip(&workspace) {
            Ok(revision) => revision,
            Err(crate::vcs::Error::NotFound { .. }) => return Ok(()),
            Err(error) => return Err(contract_error(error)),
        };
        let base = self
            .stored
            .resolution
            .as_ref()
            .map(|open| Revision::new(open.synced.clone()));
        let conflicts = self
            .vcs
            .conflicts_with_base(&working, base.as_ref())
            .map_err(contract_error)?;
        block.conflicts = conflicts.iter().map(ConflictView::from).collect();
        if let Some(resolution) = block.resolution.as_mut() {
            resolution.conflicts = conflicts.iter().map(ConflictView::from).collect();
        }
        Ok(())
    }

    /// Read the state without changing anything.
    ///
    /// The workspace is always observed so a restore can tell whether it would
    /// lose unsaved work. A held merge is not cleared: a refused restore must
    /// write nothing.
    /// Read the state and the observed workspace tree together.
    ///
    /// A restore uses the tree to delete the workspace entries the target
    /// does not hold, including files the sandbox added after its last
    /// snapshot.
    pub(crate) async fn state_with_workspace(&self) -> Result<(SourceState, TreeId), Error> {
        self.classify_with(Action::Tool, true, false)
            .await
            .map(|(state, observed)| (state, observed.workspace_tree))
    }

    /// Read the state, and the workspace tree when the plan can use it.
    async fn classify_with(
        &self,
        action: Action,
        force_observation: bool,
        clear_merge: bool,
    ) -> Result<(SourceState, Observation), Error> {
        let workspace = self.workspace_handle();
        self.vcs.ensure_refs(&workspace).map_err(contract_error)?;

        let synced = self.vcs.synced(&workspace).map_err(contract_error)?;
        let branch = self.vcs.tip(&workspace).map_err(contract_error)?;
        let sandbox = self.vcs.sandbox_tip(&workspace).map_err(contract_error)?;
        let synced_tree = self.vcs.tree(&synced).map_err(contract_error)?;
        let branch_tree = self.vcs.tree(&branch).map_err(contract_error)?;
        let sandbox_tree = self.vcs.tree(&sandbox).map_err(contract_error)?;

        // A conflicted shared branch is held: nothing is adopted, and a
        // snapshot stays on the sandbox branch. A backend with no conflict
        // check reports none, which leaves its behaviour unchanged.
        let conflicted: Vec<Conflict> = match self.vcs.conflicts(&branch) {
            Ok(conflicts) => conflicts,
            Err(crate::vcs::Error::Unsupported { .. }) => Vec::new(),
            Err(error) => return Err(contract_error(error)),
        };

        let mut merge = merge_state(
            self.merge
                .lock()
                .map_err(|_| Error::failed("the merge state lock is poisoned".to_string()))?
                .as_ref(),
        );
        if clear_merge
            && merge == Merge::Pending
            && self
                .vcs
                .is_ancestor(&sandbox, &branch)
                .map_err(contract_error)?
        {
            self.clear_merge()?;
            merge = Merge::None;
        }

        if !conflicted.is_empty() {
            merge = Merge::Pending;
        }

        // An open resolution is held like a pending merge: tools run and
        // snapshot, but only `finish` advances the shared branch. Without
        // this, a clean shared branch would let the next tool adopt content
        // over the conflict tree.
        let resolving = self.stored.resolution.is_some();
        if resolving {
            merge = Merge::Resolving;
        }

        // The pre-plan reads the workspace only when the result can change the
        // steps: a moved branch, a held merge, or a snapshot.
        let needs_observation =
            force_observation || needs_observation(merge, &branch, &synced, action);
        let (workspace_tree, observed_source) = if needs_observation {
            let (source, tree) = self.observe().await?;
            (tree, Some(source))
        } else {
            // The previous operation's snapshot left the sandbox at its own tip.
            (sandbox_tree.clone(), None)
        };

        let state = source::classify(
            &synced,
            &branch,
            &synced_tree,
            &branch_tree,
            &sandbox_tree,
            &workspace_tree,
            merge,
        );

        let resolution_conflicts = if resolving {
            let working = self
                .vcs
                .working_copy_tip(&workspace)
                .map_err(contract_error)?;
            let base = self
                .stored
                .resolution
                .as_ref()
                .map(|open| Revision::new(open.synced.clone()));
            self.vcs
                .conflicts_with_base(&working, base.as_ref())
                .map_err(contract_error)?
        } else {
            Vec::new()
        };
        let held = !conflicted.is_empty() || merge == Merge::Pending;
        let conflicts = if resolving {
            &resolution_conflicts
        } else {
            &conflicted
        };
        let mut block = WorkspaceBlock::from_status(SourceStatus {
            state: SourceStatusKind::from_facts(resolving, held),
            reason: if resolving {
                None
            } else if !conflicted.is_empty() {
                Some("shared branch is conflicted".to_string())
            } else if merge == Merge::Pending {
                Some("the sandbox has unsaved work and the branch moved".to_string())
            } else {
                None
            },
            synced: synced.as_str().to_string(),
            branch: branch.as_str().to_string(),
            sandbox: Some(sandbox.as_str().to_string()),
            ours: self
                .stored
                .resolution
                .as_ref()
                .map(|open| open.ours.clone()),
            resolution: resolving,
            conflicts: conflicts.iter().map(ConflictView::from).collect(),
            next: if resolving {
                Some("resolve the conflicts in the workspace, then finish or abandon".to_string())
            } else if !conflicted.is_empty() {
                Some(
                    "resolve the shared branch and push; the sandbox is on the last good revision"
                        .to_string(),
                )
            } else if merge == Merge::Pending {
                Some("run `litterbox reconcile`".to_string())
            } else {
                None
            },
        });
        block.resolution = self.stored.resolution.as_ref().map(|open| ResolutionView {
            synced: open.synced.clone(),
            conflicts: resolution_conflicts
                .iter()
                .map(ConflictView::from)
                .collect(),
            next: "resolve the conflicts in the workspace, then finish or abandon".to_string(),
        });

        Ok((
            state,
            Observation {
                synced,
                branch,
                sandbox,
                workspace_tree: workspace_tree.clone(),
                source: observed_source,
                block,
            },
        ))
    }

    async fn execute(
        &self,
        state: SourceState,
        steps: &[Step],
        observed: &Observation,
        message: &str,
    ) -> Result<Result<(Option<Revision>, SourceState), Raced>, Error> {
        let workspace = self.workspace_handle();
        let mut dropped = None;
        let mut post = state;
        let mut preserved: Option<TempDir> = None;

        for step in steps {
            match step {
                Step::Proceed => {}
                Step::AdoptHistory => {
                    // The branch history moved without a content change. Only
                    // move the sandbox ref when it is already contained in the
                    // adopted history; otherwise sandbox-only history would be
                    // dropped, and a later snapshot would reintroduce the old
                    // parent over the rewritten branch.
                    if self
                        .vcs
                        .is_ancestor(&observed.sandbox, &observed.branch)
                        .map_err(contract_error)?
                    {
                        // A bound working copy is the workspace directory
                        // itself. Adopting history resets it, so preserve the
                        // observed dirty content for the following snapshot.
                        if self.stored.binding() == WorkspaceBinding::Bound
                            && state.workspace == source::Workspace::Dirty
                        {
                            let temp = TempDir::new().map_err(|error| {
                                Error::failed(format!("could not preserve the workspace: {error}"))
                            })?;
                            self.vcs
                                .materialise_tree(&workspace, &observed.workspace_tree, temp.path())
                                .map_err(contract_error)?;
                            preserved = Some(temp);
                        }
                        self.vcs
                            .set_sandbox_tip(&workspace, &observed.branch)
                            .map_err(contract_error)?;
                        self.vcs
                            .set_synced(&workspace, &observed.branch)
                            .map_err(contract_error)?;
                        post.base = source::Base::Synced;
                        post.merge = Merge::None;
                    } else {
                        self.record_merge(observed)?;
                        post.merge = Merge::Pending;
                    }
                }
                Step::AdoptContent => {
                    if !self
                        .vcs
                        .is_ancestor(&observed.sandbox, &observed.branch)
                        .map_err(contract_error)?
                    {
                        dropped = Some(observed.sandbox.clone());
                    }
                    self.adopt(&observed.branch, &observed.sandbox).await?;
                    self.vcs
                        .set_sandbox_tip(&workspace, &observed.branch)
                        .map_err(contract_error)?;
                    self.vcs
                        .set_synced(&workspace, &observed.branch)
                        .map_err(contract_error)?;
                    post.base = source::Base::Synced;
                    post.merge = Merge::None;
                }
                Step::Snapshot => {
                    let path = if let Some(temp) = &preserved {
                        temp.path().to_path_buf()
                    } else {
                        let Some(source) = &observed.source else {
                            return Err(Error::failed(
                                "the plan asked for a snapshot without reading the workspace"
                                    .to_string(),
                            ));
                        };
                        source.path.clone()
                    };
                    let revision = self
                        .vcs
                        .snapshot(&workspace, &path, message)
                        .map_err(contract_error)?;
                    if post.merge != Merge::Pending && post.merge != Merge::Resolving {
                        match self.vcs.advance(&workspace, &revision, &observed.branch) {
                            Ok(()) => {
                                self.vcs
                                    .set_synced(&workspace, &revision)
                                    .map_err(contract_error)?;
                                post.base = source::Base::Synced;
                                post.merge = Merge::None;
                                post.workspace = source::Workspace::Clean;
                            }
                            Err(crate::vcs::Error::Raced) => {
                                // The snapshot is already on the sandbox ref. Record it
                                // as a held divergence before retrying, or the retry
                                // sees a clean workspace and adopts over it.
                                self.record_merge_with(&revision, observed)?;
                                return Ok(Err(Raced));
                            }
                            Err(error) => return Err(contract_error(error)),
                        }
                    }
                }
                Step::Block(_) => {
                    self.record_merge(observed)?;
                    post.merge = Merge::Pending;
                }
                Step::Merge | Step::Resolve | Step::Abort | Step::Materialise => {
                    return Err(Error::failed(format!(
                        "the sandbox cannot perform {step:?}"
                    )));
                }
            }
        }

        Ok(Ok((dropped, post)))
    }

    /// Read the workspace and return the tree a snapshot would commit.
    async fn observe(&self) -> Result<(WorkspaceSource, TreeId), Error> {
        let workspace = self.workspace_handle();
        let masked = self.vcs.masked_paths(&workspace);

        // A bound workspace is the host directory, so reading it in place is
        // both correct and cheaper. A copied one has to be downloaded.
        if self.stored.binding() == WorkspaceBinding::Bound {
            let root = self.vcs.bound_root(&workspace).map_err(contract_error)?;
            let tree = self
                .vcs
                .observe(&workspace, &root)
                .map_err(contract_error)?;
            return Ok((
                WorkspaceSource {
                    path: root,
                    _temp: None,
                },
                tree,
            ));
        }

        let path = self.workspace_path().await?;
        let staging = tempfile::tempdir()
            .map_err(|error| Error::failed(format!("could not create a staging dir: {error}")))?;

        let ignore: Arc<dyn SnapshotSelector> = Arc::new(Excluding {
            inner: self.vcs.ignore_files(),
            masked: masked.clone(),
        });
        self.selected
            .core()
            .download(&self.stored.sandbox, &path, staging.path(), Some(ignore))
            .await?;
        let filter = self
            .vcs
            .snapshot_filter(&workspace, staging.path())
            .map_err(contract_error)?;
        let filter: Arc<dyn SnapshotSelector> = Arc::new(Excluding {
            inner: filter,
            masked,
        });
        self.selected
            .core()
            .download(&self.stored.sandbox, &path, staging.path(), Some(filter))
            .await?;

        let tree = self
            .vcs
            .observe(&workspace, staging.path())
            .map_err(contract_error)?;
        Ok((
            WorkspaceSource {
                path: staging.path().to_path_buf(),
                _temp: Some(staging),
            },
            tree,
        ))
    }

    /// Replace the recorded workspace content with the branch tree.
    async fn adopt(&self, branch: &Revision, sandbox: &Revision) -> Result<(), Error> {
        if let Err(error) = self.replace_workspace_with(branch, sandbox).await {
            let base = self
                .vcs
                .synced(&self.workspace_handle())
                .map_err(contract_error)?;
            self.store_merge(&base, sandbox, branch)?;
            return Err(Error::failed(format!(
                "{error}; run `litterbox restore {} {} --discard-work` before more tools",
                self.stored.sandbox.name,
                branch.as_str()
            )));
        }
        let workspace = self.workspace_handle();
        self.vcs
            .set_sandbox_tip(&workspace, branch)
            .map_err(contract_error)?;
        self.vcs
            .set_synced(&workspace, branch)
            .map_err(contract_error)?;
        Ok(())
    }

    /// Snapshot the observed workspace onto the sandbox branch without
    /// advancing the shared branch.
    ///
    /// `Resolver::begin` uses this so pending edits are recorded before it
    /// reads `ours`, even when the reconciliation plan would only block.
    pub(crate) async fn snapshot_before_resolution(&self, message: &str) -> Result<(), Error> {
        let (_state, observed) = self.classify_with(Action::Snapshot, true, true).await?;
        let workspace = self.workspace_handle();
        let sandbox_tree = self.vcs.tree(&observed.sandbox).map_err(contract_error)?;
        if observed.workspace_tree == sandbox_tree {
            return Ok(());
        }
        let Some(source) = &observed.source else {
            return Err(Error::failed("the workspace was not observed".to_string()));
        };
        let revision = self
            .vcs
            .snapshot(&workspace, &source.path, message)
            .map_err(contract_error)?;
        if !self
            .vcs
            .is_ancestor(&revision, &observed.branch)
            .map_err(contract_error)?
        {
            self.record_merge_with(&revision, &observed)?;
        }
        Ok(())
    }

    pub(crate) async fn replace_workspace_with(
        &self,
        target: &Revision,
        old: &Revision,
    ) -> Result<(), Error> {
        let old_tree = self.vcs.tree(old).map_err(contract_error)?;
        self.replace_workspace_from_tree(target, &old_tree).await
    }

    /// Replace the workspace with `target`, deleting entries absent from it
    /// relative to `old_tree`.
    pub(crate) async fn replace_workspace_from_tree(
        &self,
        target: &Revision,
        old_tree: &TreeId,
    ) -> Result<(), Error> {
        self.replace_workspace_from_tree_inner(target, old_tree)
            .await
            .map_err(|error| {
                Error::failed(format!(
                    "workspace replacement may be partial and must be retried: {error}"
                ))
            })
    }

    async fn replace_workspace_from_tree_inner(
        &self,
        target: &Revision,
        old_tree: &TreeId,
    ) -> Result<(), Error> {
        let workspace = self.workspace_handle();
        let new_tree = self.vcs.tree(target).map_err(contract_error)?;

        let staging = tempfile::tempdir()
            .map_err(|error| Error::failed(format!("could not create a staging dir: {error}")))?;
        self.vcs
            .materialise(&workspace, target, staging.path())
            .map_err(contract_error)?;

        // `upload` refuses source symlinks. The tree came from the VCS, not
        // from the sandbox, so take the links out, upload the regular entries,
        // and recreate the links in the sandbox explicitly.
        let symlinks = take_symlinks(staging.path())
            .map_err(|error| Error::failed(format!("could not read staged links: {error}")))?;

        let path = self.workspace_path().await?;
        let deleted = self
            .vcs
            .deleted_paths(old_tree, &new_tree)
            .map_err(contract_error)?;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| Error::failed(format!("could not name the replacement: {error}")))?
            .as_nanos();
        let incoming = format!("{path}/.litterbox-incoming-{unique}");
        self.selected
            .core()
            .upload(&self.stored.sandbox, staging.path(), &incoming)
            .await?;

        let entries = tree_entries(staging.path())
            .map_err(|error| Error::failed(format!("could not read staged entries: {error}")))?;
        let steps = replacement_steps(&deleted, &entries, &symlinks);
        let command = replacement_command(
            &self.selected.core().shell(&self.stored.sandbox)?,
            &path,
            &incoming,
            &steps,
        );
        let execution = self
            .selected
            .core()
            .exec(&self.stored.sandbox, &command)
            .await?;
        if execution.exit_code != 0 {
            return Err(Error::failed(format!(
                "applying the replacement failed: {}",
                execution.stderr.trim()
            )));
        }
        Ok(())
    }

    fn record_merge(&self, observed: &Observation) -> Result<(), Error> {
        self.store_merge(&observed.synced, &observed.sandbox, &observed.branch)
    }

    /// Record a merge whose sandbox side is newer than the observation's.
    fn record_merge_with(&self, ours: &Revision, observed: &Observation) -> Result<(), Error> {
        self.store_merge(&observed.synced, ours, &observed.branch)
    }

    fn store_merge(
        &self,
        base: &Revision,
        ours: &Revision,
        theirs: &Revision,
    ) -> Result<(), Error> {
        let merge = StoredMerge {
            base: base.to_string(),
            ours: ours.to_string(),
            theirs: theirs.to_string(),
        };
        let mut updated = self.stored.clone();
        updated.merge = Some(merge.clone());
        metadata_store::store_sandbox_at(self.records_dir, &updated.sandbox.name, &updated)?;
        *self
            .merge
            .lock()
            .map_err(|_| Error::failed("the merge state lock is poisoned".to_string()))? =
            Some(merge);
        Ok(())
    }

    fn clear_merge(&self) -> Result<(), Error> {
        if self
            .merge
            .lock()
            .map_err(|_| Error::failed("the merge state lock is poisoned".to_string()))?
            .is_none()
        {
            return Ok(());
        }
        let mut updated = self.stored.clone();
        updated.merge = None;
        metadata_store::store_sandbox_at(self.records_dir, &updated.sandbox.name, &updated)?;
        *self
            .merge
            .lock()
            .map_err(|_| Error::failed("the merge state lock is poisoned".to_string()))? = None;
        Ok(())
    }

    fn workspace_handle(&self) -> Workspace {
        Workspace::from_branch(&self.stored.branch_name)
    }

    async fn workspace_path(&self) -> Result<String, Error> {
        Ok(self
            .selected
            .core()
            .inspect(&self.stored.sandbox)
            .await?
            .workspace)
    }
}

/// List directories before their contents. Each entry says whether the target
/// path must be a directory when the script resolves file/type collisions.
fn tree_entries(root: &Path) -> std::io::Result<Vec<(bool, PathBuf)>> {
    fn walk(root: &Path, current: &Path, found: &mut Vec<(bool, PathBuf)>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(current)? {
            let entry = entry?;
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .map(Path::to_path_buf)
                .unwrap_or_else(|_| path.clone());
            let metadata = std::fs::symlink_metadata(&path)?;
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                found.push((true, relative));
                walk(root, &path, found)?;
            } else {
                found.push((false, relative));
            }
        }
        Ok(())
    }

    let mut found = Vec::new();
    walk(root, root, &mut found)?;
    Ok(found)
}

/// The script that applies a replacement inside the sandbox.
const REPLACEMENT: &str = include_str!("replacement.sh");

/// One instruction for [`REPLACEMENT`], in the order it must run.
enum Replacement {
    /// A path the target tree does not hold.
    Absent(PathBuf),
    /// A directory the target tree holds.
    Directory(PathBuf),
    /// A regular file the target tree holds.
    File(PathBuf),
    /// A symbolic link the target tree holds, and its target.
    Link(PathBuf, PathBuf),
}

impl Replacement {
    /// Append the instruction to the script's argument list.
    fn append_to(&self, command: &mut Vec<String>) {
        let (operation, relative, target) = match self {
            Self::Absent(relative) => ("absent", relative, None),
            Self::Directory(relative) => ("directory", relative, None),
            Self::File(relative) => ("file", relative, None),
            Self::Link(relative, target) => ("link", relative, Some(target)),
        };
        command.push(operation.to_string());
        command.push(relative.to_string_lossy().into_owned());
        if let Some(target) = target {
            command.push(target.to_string_lossy().into_owned());
        }
    }
}

/// The instructions that turn the old tree into the staged one.
fn replacement_steps(
    deleted: &[PathBuf],
    entries: &[(bool, PathBuf)],
    symlinks: &[(PathBuf, PathBuf)],
) -> Vec<Replacement> {
    let mut steps = Vec::with_capacity(deleted.len() + entries.len() + symlinks.len());
    steps.extend(deleted.iter().cloned().map(Replacement::Absent));
    steps.extend(entries.iter().map(|(directory, relative)| {
        if *directory {
            Replacement::Directory(relative.clone())
        } else {
            Replacement::File(relative.clone())
        }
    }));
    steps.extend(
        symlinks
            .iter()
            .map(|(relative, target)| Replacement::Link(relative.clone(), target.clone())),
    );
    steps
}

/// Build the argv that runs [`REPLACEMENT`] over the workspace.
///
/// Every path and link target is passed as its own argument, so none of them
/// becomes shell source.
fn replacement_command(
    shell: &[String],
    root: &str,
    incoming: &str,
    steps: &[Replacement],
) -> Vec<String> {
    let mut command = shell.to_vec();
    command.extend([
        REPLACEMENT.to_string(),
        // The word after the script is the shell's `$0`.
        "litterbox-replace".to_string(),
        root.to_string(),
        incoming.to_string(),
    ]);
    for step in steps {
        step.append_to(&mut command);
    }
    command
}

/// Remove every symlink under `root`, returning each link's relative path and
/// target. The walk never follows a link.
fn take_symlinks(root: &Path) -> std::io::Result<Vec<(PathBuf, PathBuf)>> {
    fn walk(
        root: &Path,
        current: &Path,
        found: &mut Vec<(PathBuf, PathBuf)>,
    ) -> std::io::Result<()> {
        for entry in std::fs::read_dir(current)? {
            let entry = entry?;
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .map(Path::to_path_buf)
                .unwrap_or_else(|_| path.clone());
            let metadata = std::fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() {
                found.push((relative, std::fs::read_link(&path)?));
            } else if metadata.is_dir() {
                walk(root, &path, found)?;
            }
        }
        Ok(())
    }

    let mut found = Vec::new();
    walk(root, root, &mut found)?;
    for (relative, _) in &found {
        std::fs::remove_file(root.join(relative))?;
    }
    Ok(found)
}

fn merge_state(merge: Option<&StoredMerge>) -> Merge {
    match merge {
        Some(_) => Merge::Pending,
        None => Merge::None,
    }
}

fn needs_observation(merge: Merge, branch: &Revision, synced: &Revision, action: Action) -> bool {
    merge != Merge::None || branch != synced || action == Action::Snapshot
}

/// A selector that rejects paths the sandbox must not see.
struct Excluding {
    inner: Arc<dyn SnapshotSelector>,
    masked: Vec<PathBuf>,
}

impl SnapshotSelector for Excluding {
    fn selects(&self, relative: &Path, is_dir: bool) -> Result<bool, Error> {
        if self.masked.iter().any(|path| relative.starts_with(path)) {
            return Ok(false);
        }
        self.inner.selects(relative, is_dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_synced_read_defers_the_observation() {
        let same = Revision::new("aaaa");
        assert!(!needs_observation(Merge::None, &same, &same, Action::Tool));
        assert!(needs_observation(
            Merge::None,
            &same,
            &same,
            Action::Snapshot
        ));
    }

    #[test]
    fn a_moved_branch_or_a_held_merge_observes() {
        let synced = Revision::new("aaaa");
        let moved = Revision::new("bbbb");
        assert!(needs_observation(
            Merge::None,
            &moved,
            &synced,
            Action::Tool
        ));
        assert!(needs_observation(
            Merge::Pending,
            &synced,
            &synced,
            Action::Tool
        ));
    }

    #[test]
    fn a_stored_merge_reads_as_pending() {
        let held = StoredMerge {
            base: "aaaa".to_string(),
            ours: "bbbb".to_string(),
            theirs: "cccc".to_string(),
        };
        assert_eq!(merge_state(Some(&held)), Merge::Pending);
        assert_eq!(merge_state(None), Merge::None);
    }

    fn record() -> StoredSandbox {
        StoredSandbox {
            sandbox: crate::sandbox::contract::SandboxRecord {
                name: "demo".to_string(),
                backend: "test".to_string(),
                project_slug: "project".to_string(),
                data: toml::from_str("steps = []").expect("backend data"),
            },
            branch_name: "litterbox/demo".to_string(),
            remote: false,
            binding: None,
            vcs: None,
            merge: None,
            resolution: None,
            restore: None,
        }
    }

    fn observation(synced: &str, branch: &str, sandbox: &str, tree: &str) -> Observation {
        Observation {
            synced: Revision::new(synced),
            branch: Revision::new(branch),
            sandbox: Revision::new(sandbox),
            workspace_tree: TreeId::new(tree),
            source: None,
            block: WorkspaceBlock::from_status(SourceStatus {
                synced: synced.to_string(),
                branch: branch.to_string(),
                sandbox: Some(sandbox.to_string()),
                ours: None,
                state: SourceStatusKind::Clean,
                reason: None,
                next: None,
                resolution: false,
                conflicts: Vec::new(),
            }),
        }
    }

    fn history_state() -> SourceState {
        SourceState {
            base: source::Base::HistoryMoved,
            workspace: source::Workspace::Clean,
            merge: Merge::None,
        }
    }

    #[tokio::test]
    async fn adopt_history_moves_contained_sandbox_and_synced_refs() {
        let records = tempfile::TempDir::new().expect("records");
        let backend = Arc::new(crate::testing::TestBackend::new());
        let selected = crate::sandbox::selected::Selected::new("test", backend);
        let test_vcs = Arc::new(crate::testing::TestVcs::new());
        let vcs: Arc<dyn Vcs> = test_vcs.clone();
        let stored = record();
        let reconciler = Reconciler::new(&vcs, &stored, &selected, records.path());
        let observed = observation("base", "branch", "sandbox", "tree");

        let (_, post) = reconciler
            .execute(history_state(), &[Step::AdoptHistory], &observed, "message")
            .await
            .expect("adopt")
            .expect("no race");

        assert_eq!(test_vcs.sandbox_set(), vec!["branch"]);
        assert_eq!(test_vcs.synced_set(), vec!["branch"]);
        assert_eq!(post.base, source::Base::Synced);
        assert_eq!(post.merge, Merge::None);
    }

    #[tokio::test]
    async fn adopt_history_preserves_a_dirty_bound_workspace_for_snapshot() {
        let records = tempfile::TempDir::new().expect("records");
        let backend = Arc::new(crate::testing::TestBackend::new());
        let selected = crate::sandbox::selected::Selected::new("test", backend);
        let test_vcs = Arc::new(crate::testing::TestVcs::new().with_tip("branch"));
        let vcs: Arc<dyn Vcs> = test_vcs.clone();
        let mut stored = record();
        stored.binding = Some(WorkspaceBinding::Bound);
        let reconciler = Reconciler::new(&vcs, &stored, &selected, records.path());
        let observed = observation("base", "branch", "sandbox", "dirty-tree");
        let mut state = history_state();
        state.workspace = source::Workspace::Dirty;

        reconciler
            .execute(
                state,
                &[Step::AdoptHistory, Step::Snapshot],
                &observed,
                "message",
            )
            .await
            .expect("adopt")
            .expect("no race");

        let preserved = test_vcs.materialised_trees();
        assert_eq!(preserved.len(), 1);
        assert_eq!(preserved[0].0, "dirty-tree");
        assert_eq!(test_vcs.snapshot_paths(), vec![preserved[0].1.clone()]);
    }

    #[tokio::test]
    async fn adopt_history_records_non_ancestor_instead_of_dropping_it() {
        let records = tempfile::TempDir::new().expect("records");
        let backend = Arc::new(crate::testing::TestBackend::new());
        let selected = crate::sandbox::selected::Selected::new("test", backend);
        let test_vcs = Arc::new(crate::testing::TestVcs::new().with_ancestor(false));
        let vcs: Arc<dyn Vcs> = test_vcs.clone();
        let stored = record();
        let reconciler = Reconciler::new(&vcs, &stored, &selected, records.path());
        let observed = observation("base", "branch", "sandbox", "tree");

        let (_, post) = reconciler
            .execute(history_state(), &[Step::AdoptHistory], &observed, "message")
            .await
            .expect("adopt")
            .expect("no race");

        assert!(test_vcs.sandbox_set().is_empty());
        assert!(test_vcs.synced_set().is_empty());
        assert_eq!(post.merge, Merge::Pending);
        let loaded = metadata_store::load_sandbox_at(records.path(), "demo")
            .expect("load")
            .expect("record");
        let metadata_store::LoadedSandbox::Current(stored) = loaded else {
            panic!("current");
        };
        let merge = stored.merge.expect("held merge");
        assert_eq!(merge.base, "base");
        assert_eq!(merge.ours, "sandbox");
        assert_eq!(merge.theirs, "branch");
    }

    #[tokio::test]
    async fn adopt_history_propagates_ref_write_failures() {
        for operation in [
            crate::testing::vcs::Operation::SetSandboxTip,
            crate::testing::vcs::Operation::SetSynced,
        ] {
            let records = tempfile::TempDir::new().expect("records");
            let backend = Arc::new(crate::testing::TestBackend::new());
            let selected = crate::sandbox::selected::Selected::new("test", backend);
            let test_vcs = Arc::new(crate::testing::TestVcs::new());
            test_vcs.fail_once(operation, crate::testing::FaultPoint::Before);
            let vcs: Arc<dyn Vcs> = test_vcs.clone();
            let stored = record();
            let reconciler = Reconciler::new(&vcs, &stored, &selected, records.path());
            let observed = observation("base", "branch", "sandbox", "tree");

            let error = reconciler
                .execute(history_state(), &[Step::AdoptHistory], &observed, "message")
                .await
                .expect_err("injected failure");
            assert!(
                error.to_string().contains(&format!("{operation:?}")),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn snapshot_retries_once_after_an_external_push() {
        let records = tempfile::TempDir::new().expect("records");
        let backend = Arc::new(crate::testing::TestBackend::new());
        let selected = crate::sandbox::selected::Selected::new("test", backend);
        let test_vcs = Arc::new(
            crate::testing::TestVcs::new()
                .with_tip("branch")
                .with_synced("branch")
                .with_sandbox_tip("sandbox")
                .with_observed_tree("dirty-tree")
                .racing_snapshots("external", 1),
        );
        let vcs: Arc<dyn Vcs> = test_vcs.clone();
        let stored = record();
        let reconciler = Reconciler::new(&vcs, &stored, &selected, records.path());

        let reconciled = reconciler
            .snapshot("message")
            .await
            .expect("the second attempt succeeds");

        let published = test_vcs
            .sandbox_tip(&Workspace::from_branch("litterbox/demo"))
            .expect("published revision");
        assert_eq!(test_vcs.snapshots().len(), 2);
        assert_eq!(test_vcs.advanced(), vec![published.as_str()]);
        assert_eq!(reconciled.state.merge, Merge::None);
        assert_eq!(
            test_vcs.synced_set(),
            vec!["external-1".to_string(), published.as_str().to_string()]
        );
        let loaded = metadata_store::load_sandbox_at(records.path(), "demo")
            .expect("load")
            .expect("record");
        let metadata_store::LoadedSandbox::Current(stored) = loaded else {
            panic!("current");
        };
        assert!(stored.merge.is_none());
    }

    #[tokio::test]
    async fn snapshot_race_retries_are_bounded() {
        let records = tempfile::TempDir::new().expect("records");
        let backend = Arc::new(crate::testing::TestBackend::new());
        let selected = crate::sandbox::selected::Selected::new("test", backend);
        let test_vcs = Arc::new(
            crate::testing::TestVcs::new()
                .with_tip("branch")
                .with_synced("branch")
                .with_sandbox_tip("sandbox")
                .with_observed_tree("dirty-tree")
                .racing_snapshots("external", super::MAX_ATTEMPTS),
        );
        let vcs: Arc<dyn Vcs> = test_vcs.clone();
        let stored = record();
        let reconciler = Reconciler::new(&vcs, &stored, &selected, records.path());

        let error = reconciler
            .snapshot("message")
            .await
            .expect_err("every attempt races");

        assert!(error.to_string().contains("try again"), "{error}");
        assert_eq!(test_vcs.snapshots().len(), super::MAX_ATTEMPTS);
        assert!(test_vcs.advanced().is_empty());
    }

    #[test]
    fn replacement_arguments_keep_paths_out_of_shell_source() {
        let deleted = PathBuf::from("dir/a; rm -rf /");
        let link = PathBuf::from("link");
        let target = PathBuf::from("$(touch /tmp/injected)");
        let steps = replacement_steps(
            std::slice::from_ref(&deleted),
            &[],
            &[(link.clone(), target.clone())],
        );
        let shell = vec!["sh".to_string(), "-c".to_string()];
        let command = replacement_command(
            &shell,
            "/work space",
            "/work space/.litterbox-incoming-1",
            &steps,
        );

        assert!(!command[2].contains("rm -rf /"));
        assert!(!command[2].contains("$(touch"));
        assert_eq!(
            &command[..4],
            ["sh", "-c", REPLACEMENT, "litterbox-replace"]
        );
        assert_eq!(
            &command[4..6],
            ["/work space", "/work space/.litterbox-incoming-1"]
        );
        assert_eq!(
            &command[6..],
            [
                "absent",
                "dir/a; rm -rf /",
                "link",
                "link",
                "$(touch /tmp/injected)"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn replacement_handles_file_symlink_and_directory_type_changes() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::TempDir::new().expect("workspace");
        let root = temp.path();
        let incoming = root.join(".litterbox-incoming-test");
        std::fs::create_dir_all(incoming.join("directory")).expect("staged directory");
        std::fs::create_dir_all(root.join("nested")).expect("nested");
        std::fs::write(root.join("obsolete.txt"), "obsolete").expect("obsolete");
        std::fs::write(root.join("ignored.txt"), "ignored").expect("ignored");
        std::fs::write(root.join("file-to-link"), "regular").expect("regular");
        std::fs::write(root.join("retarget"), "old").expect("retarget file");
        std::fs::write(root.join("directory"), "not a directory").expect("file collision");
        std::fs::write(incoming.join("link-to-file"), "new regular").expect("new regular");
        std::fs::write(incoming.join("directory/child.txt"), "child").expect("child");
        std::fs::write(incoming.join(".litterbox-incoming-config"), "target content")
            .expect("staging lookalike");
        let outside = tempfile::NamedTempFile::new().expect("outside");
        std::fs::write(outside.path(), "outside").expect("outside content");
        let outside_dir = tempfile::TempDir::new().expect("outside directory");
        std::fs::write(outside_dir.path().join("victim"), "outside victim")
            .expect("outside victim");
        std::os::unix::fs::symlink(outside_dir.path(), root.join("linked"))
            .expect("linked directory");
        std::os::unix::fs::symlink(outside.path(), root.join("link-to-file")).expect("old link");
        std::os::unix::fs::symlink("old-target", root.join("retarget-link"))
            .expect("retarget link");
        std::os::unix::fs::symlink("new-target", incoming.join("file-to-link"))
            .expect("staged file to link");
        std::os::unix::fs::symlink("new-target", incoming.join("retarget-link"))
            .expect("staged retarget");

        let mut root_mode = std::fs::metadata(root).expect("root").permissions();
        root_mode.set_mode(0o750);
        std::fs::set_permissions(root, root_mode).expect("root mode");
        let symlinks = take_symlinks(&incoming).expect("take links");
        assert_eq!(symlinks.len(), 2);
        assert!(!incoming.join("file-to-link").exists());
        let entries = tree_entries(&incoming).expect("entries");
        let steps = replacement_steps(
            &[
                PathBuf::from("obsolete.txt"),
                PathBuf::from("linked/victim"),
            ],
            &entries,
            &symlinks,
        );
        let command = replacement_command(
            &["sh".to_string(), "-c".to_string()],
            root.to_str().expect("root utf8"),
            incoming.to_str().expect("incoming utf8"),
            &steps,
        );
        let output = std::process::Command::new(&command[0])
            .args(&command[1..])
            .output()
            .expect("replacement script");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );

        assert!(!root.join("obsolete.txt").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("ignored.txt")).expect("ignored"),
            "ignored"
        );
        assert_eq!(
            std::fs::read_link(root.join("file-to-link")).expect("file to link"),
            PathBuf::from("new-target")
        );
        assert_eq!(
            std::fs::read_link(root.join("retarget-link")).expect("retarget"),
            PathBuf::from("new-target")
        );
        assert_eq!(
            std::fs::read_to_string(root.join("link-to-file")).expect("link to file"),
            "new regular"
        );
        assert_eq!(
            std::fs::read_to_string(outside.path()).expect("outside unchanged"),
            "outside"
        );
        assert_eq!(
            std::fs::read_to_string(outside_dir.path().join("victim"))
                .expect("no deletion through the linked directory"),
            "outside victim"
        );
        assert!(
            !root.join("linked").exists(),
            "the link is removed instead of being traversed"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("directory/child.txt")).expect("directory child"),
            "child"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".litterbox-incoming-config"))
                .expect("a target entry with the staging prefix survives"),
            "target content"
        );
        assert_eq!(
            std::fs::metadata(root).expect("root").permissions().mode() & 0o777,
            0o750,
            "the workspace root keeps its own mode"
        );
        assert!(!incoming.exists());
    }

    #[tokio::test]
    async fn replacement_uses_one_upload_and_one_exec() {
        let records = tempfile::TempDir::new().expect("records");
        let backend = Arc::new(crate::testing::TestBackend::new());
        let selected = crate::sandbox::selected::Selected::new("test", backend.clone());
        let vcs: Arc<dyn Vcs> = Arc::new(crate::testing::TestVcs::new());
        let stored = record();
        let reconciler = Reconciler::new(&vcs, &stored, &selected, records.path());

        reconciler
            .replace_workspace_from_tree(&Revision::new("target"), &TreeId::new("old"))
            .await
            .expect("replacement");

        let entries = backend.calls().entries();
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.starts_with("upload:"))
                .count(),
            1
        );
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.starts_with("exec:") && entry.ends_with(":start"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn replacement_surfaces_an_apply_failure() {
        let records = tempfile::TempDir::new().expect("records");
        let backend = Arc::new(crate::testing::TestBackend::new());
        backend.fail_next_exec("read-only filesystem");
        let selected = crate::sandbox::selected::Selected::new("test", backend.clone());
        let vcs: Arc<dyn Vcs> =
            Arc::new(crate::testing::TestVcs::new().with_deleted("old", "tree", "obsolete.txt"));
        let stored = record();
        let reconciler = Reconciler::new(&vcs, &stored, &selected, records.path());

        let error = reconciler
            .replace_workspace_from_tree(&Revision::new("target"), &TreeId::new("old"))
            .await
            .expect_err("the apply command fails");

        assert!(
            error.to_string().contains("read-only filesystem"),
            "{error}"
        );
        assert!(error.to_string().contains("may be partial"), "{error}");
        let entries = backend.calls().entries();
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.starts_with("upload:"))
                .count(),
            1
        );
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.starts_with("exec:") && entry.ends_with(":start"))
                .count(),
            1
        );
    }
}
