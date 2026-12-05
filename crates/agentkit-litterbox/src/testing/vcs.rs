//! A recording VCS double, beside [`crate::testing::TestBackend`].
//!
//! Orchestration tests assert what the orchestrator asked the VCS to do, not
//! what Git did. Git behaviour is tested in `crate::vcs::git`.

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::sandbox::contract::{BindingSupport, SnapshotSelector};
use crate::testing::{CallLog, FaultPoint};
use crate::vcs::{
    Begun, Capabilities, Conflict, ConflictModel, ConflictSides, Error, ExportSupport, Finished,
    HistoryStep, Merge, Prepared, Report, Restored, Revision, Staged, TreeId, Vcs, Workspace,
    git_common,
};

/// A VCS operation that accepts a per-instance injected fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    /// Materialise a revision into a staging directory.
    Materialise,
    /// Snapshot a staged workspace.
    Snapshot,
    /// Create the conflict merge.
    ResolveBegin,
    /// Restore the pre-resolution revision.
    ResolveAbandon,
    /// Read the mutable working-copy revision.
    WorkingCopyTip,
    /// Advance the shared branch.
    Advance,
    /// Move the saved sandbox tip.
    SetSandboxTip,
    /// Read the synced revision.
    Synced,
    /// Move the synced revision.
    SetSynced,
    /// Restore the shared and sandbox refs.
    Restore,
    /// Read the sides of one conflicted path.
    ConflictSides,
    /// Read one side's content.
    Blob,
}

/// How `prepare` should fail, if at all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Failure {
    /// The prepare succeeds.
    #[default]
    None,
    /// The branch already exists.
    Exists,
    /// The branch is gone.
    NotFound,
}

#[derive(Default)]
struct State {
    prepared: Vec<String>,
    materialised: Vec<(String, String)>,
    materialised_trees: Vec<(String, String)>,
    snapshots: Vec<(String, String)>,
    snapshot_paths: Vec<String>,
    snapshot_revisions: Vec<String>,
    deleted_paths: std::collections::BTreeMap<(String, String), Vec<PathBuf>>,
    changed_paths: std::collections::BTreeMap<(String, String), Vec<PathBuf>>,
    deleted_calls: Vec<(String, String)>,
    deleted: Vec<String>,
    exposed: Vec<String>,
    prunes: usize,
    sandboxes: Vec<String>,
    tip: String,
    sandbox_tip: String,
    tip_absent: bool,
    sandbox_absent: bool,
    synced: String,
    observed_tree: String,
    trees: std::collections::BTreeMap<String, String>,
    empty_blobs: std::collections::BTreeSet<(String, String)>,
    ancestor: bool,
    observed: usize,
    ensured: usize,
    advanced: Vec<String>,
    tips_set: Vec<String>,
    synced_set: Vec<String>,
    sandbox_set: Vec<String>,
    failure: Failure,
    snapshot_fails: bool,
    snapshot_races: Vec<String>,
    sides: Option<ConflictSides>,
    faults: Vec<(Operation, FaultPoint)>,

    resolution: String,
    working_copy: Option<String>,
    masked: Vec<String>,
    bound: Vec<String>,
    bindings: Option<BindingSupport>,
    bound_root: Option<PathBuf>,
    conflicts: Vec<Conflict>,
    conflicts_by_revision: std::collections::BTreeMap<String, Vec<Conflict>>,
    staging: Option<PathBuf>,
    history: Vec<HistoryStep>,
    restored: Vec<(String, String)>,
    restored_workspaces: Vec<(String, String)>,
}

impl Default for TestVcs {
    fn default() -> Self {
        Self::new()
    }
}

/// A VCS that records the calls the orchestrator makes.
pub struct TestVcs {
    state: Mutex<State>,
    calls: CallLog,
    bound_temp: Arc<tempfile::TempDir>,
}

impl TestVcs {
    /// Build an empty backend.
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                tip: "0123456789abcdef".to_string(),
                sandbox_tip: "0123456789abcdef".to_string(),
                synced: "0123456789abcdef".to_string(),
                sides: None,
                resolution: "resolution-revision".to_string(),
                observed_tree: "tree".to_string(),
                ancestor: true,
                ..State::default()
            }),
            calls: CallLog::default(),
            bound_temp: Arc::new(tempfile::TempDir::new().expect("test bound root")),
        }
    }

    /// Share a call sequence with another test double.
    pub fn with_call_log(mut self, calls: CallLog) -> Self {
        self.calls = calls;
        self
    }

    /// The call sequence shared with another test double.
    pub fn calls(&self) -> CallLog {
        self.calls.clone()
    }

    /// Configure the names `sandboxes` returns.
    pub fn with_sandboxes(mut self, sandboxes: &[&str]) -> Self {
        self.state_mut().sandboxes = sandboxes.iter().map(|name| name.to_string()).collect();
        self
    }

    /// Make `prepare` fail as if the branch already exists.
    pub fn failing_prepare_exists(mut self) -> Self {
        self.state_mut().failure = Failure::Exists;
        self
    }

    /// Make `prepare` fail as if the branch is gone.
    pub fn failing_prepare_not_found(mut self) -> Self {
        self.state_mut().failure = Failure::NotFound;
        self
    }

    /// Make every `snapshot` fail, so the operation's own result is the only
    /// successful half.
    pub fn failing_snapshot(mut self) -> Self {
        self.state_mut().snapshot_fails = true;
        self
    }

    /// Move the shared ref to a fresh external revision after each snapshot.
    pub fn racing_snapshots(mut self, prefix: &str, count: usize) -> Self {
        self.state_mut().snapshot_races = (1..=count)
            .map(|index| format!("{prefix}-{index}"))
            .collect();
        self
    }

    /// Configure the branch tip.
    pub fn with_tip(mut self, revision: &str) -> Self {
        self.state_mut().tip = revision.to_string();
        self
    }

    /// Configure the sandbox branch tip.
    pub fn with_sandbox_tip(mut self, revision: &str) -> Self {
        self.state_mut().sandbox_tip = revision.to_string();
        self
    }

    /// Report that the shared branch is absent.
    pub fn without_shared_branch(mut self) -> Self {
        self.state_mut().tip_absent = true;
        self
    }

    /// Report that the sandbox branch is absent.
    pub fn without_sandbox_branch(mut self) -> Self {
        self.state_mut().sandbox_absent = true;
        self
    }

    /// Forget the sandbox branch after a test has created it.
    pub fn forget_sandbox_branch(&self) {
        self.state().sandbox_absent = true;
    }

    /// Report a staging workspace.
    pub fn with_staging(mut self, path: PathBuf) -> Self {
        self.state_mut().staging = Some(path);
        self
    }

    /// Configure the synced revision.
    pub fn with_synced(mut self, revision: &str) -> Self {
        self.state_mut().synced = revision.to_string();
        self
    }

    /// Configure whether `is_ancestor` answers yes.
    pub fn with_ancestor(mut self, ancestor: bool) -> Self {
        self.state_mut().ancestor = ancestor;
        self
    }

    /// Report these conflicted paths for any revision.
    ///
    /// Each path reports one region, two content sides and a base. Use
    /// [`Self::with_conflict_detail`] when a test needs other counts.
    pub fn with_conflicts(mut self, paths: &[&str]) -> Self {
        self.state_mut().conflicts = paths
            .iter()
            .map(|path| Conflict {
                path: PathBuf::from(path),
                hunks: 1,
                sides: 2,
                base: true,
            })
            .collect();
        self
    }

    /// Report one conflicted path with explicit counts.
    pub fn with_conflict_detail(
        mut self,
        path: &str,
        hunks: usize,
        sides: usize,
        base: bool,
    ) -> Self {
        self.state_mut().conflicts.push(Conflict {
            path: PathBuf::from(path),
            hunks,
            sides,
            base,
        });
        self
    }

    /// Report these conflicted paths for one revision only.
    pub fn with_conflicts_for(mut self, revision: &str, paths: &[&str]) -> Self {
        let conflicts = paths
            .iter()
            .map(|path| Conflict {
                path: PathBuf::from(path),
                hunks: 1,
                sides: 2,
                base: true,
            })
            .collect();
        self.state_mut()
            .conflicts_by_revision
            .insert(revision.to_string(), conflicts);
        self.state_mut().conflicts.clear();
        self
    }

    /// Configure the history the backend reports, newest first.
    pub fn with_history(mut self, steps: Vec<HistoryStep>) -> Self {
        self.state_mut().history = steps;
        self
    }

    /// The restores the orchestrator requested, as `(old tip, target)`.
    pub fn restored(&self) -> Vec<(String, String)> {
        self.state().restored.clone()
    }

    /// The `(branch, revision)` pairs passed to `restore_workspace`.
    pub fn restored_workspaces(&self) -> Vec<(String, String)> {
        self.state().restored_workspaces.clone()
    }

    /// Configure the tree a revision reports.
    pub fn with_tree(mut self, revision: &str, tree: &str) -> Self {
        self.state_mut()
            .trees
            .insert(revision.to_string(), tree.to_string());
        self
    }

    /// Report an empty file at `path` in `tree` without treating it as absent.
    pub fn with_empty_blob(mut self, tree: &str, path: &str) -> Self {
        self.state_mut()
            .empty_blobs
            .insert((tree.to_string(), path.to_string()));
        self
    }

    /// Forget the conflicts a revision reported, as a resolution would.
    pub fn clear_conflicts(&self, revision: &str) {
        self.state().conflicts_by_revision.remove(revision);
    }

    /// Remove the common ancestor from the sides a conflict reports.
    pub fn without_base(mut self) -> Self {
        let sides = self.sides();
        self.state_mut().sides = Some(ConflictSides {
            base: None,
            ..sides
        });
        self
    }

    /// Report that `from` holds a path `to` does not.
    pub fn with_deleted(mut self, from: &str, to: &str, path: &str) -> Self {
        self.state_mut()
            .deleted_paths
            .entry((from.to_string(), to.to_string()))
            .or_default()
            .push(PathBuf::from(path));
        self
    }

    /// Report that `from` and `to` hold different content at `path`.
    pub fn with_changed(mut self, from: &str, to: &str, path: &str) -> Self {
        self.state_mut()
            .changed_paths
            .entry((from.to_string(), to.to_string()))
            .or_default()
            .push(PathBuf::from(path));
        self
    }

    /// Configure the tree an observation reports.
    pub fn with_observed_tree(mut self, tree: &str) -> Self {
        self.state_mut().observed_tree = tree.to_string();
        self
    }

    /// Report these bindings rather than `Copied`.
    pub fn with_bindings(mut self, bindings: BindingSupport) -> Self {
        self.state_mut().bindings = Some(bindings);
        self
    }

    /// Make `bound_root` create and return this directory.
    pub fn with_bound_root(mut self, root: PathBuf) -> Self {
        self.state_mut().bound_root = Some(root);
        self
    }

    /// The workspaces whose mask was asked for.
    pub fn masked(&self) -> Vec<String> {
        self.state().masked.clone()
    }

    /// The workspaces whose bound root was asked for.
    pub fn bound(&self) -> Vec<String> {
        self.state().bound.clone()
    }

    /// The sandbox names passed to `prepare`.
    pub fn prepared(&self) -> Vec<String> {
        self.state().prepared.clone()
    }

    /// The `(branch, revision)` pairs passed to `materialise`.
    pub fn materialised(&self) -> Vec<(String, String)> {
        self.state().materialised.clone()
    }

    /// The `(tree, destination)` pairs passed to `materialise_tree`.
    pub fn materialised_trees(&self) -> Vec<(String, String)> {
        self.state().materialised_trees.clone()
    }

    /// The staging paths passed to `snapshot`.
    pub fn snapshot_paths(&self) -> Vec<String> {
        self.state().snapshot_paths.clone()
    }

    /// The revisions returned by `snapshot`, in call order.
    pub fn snapshot_revisions(&self) -> Vec<String> {
        self.state().snapshot_revisions.clone()
    }

    /// The `(branch, message)` pairs passed to `snapshot`.
    pub fn snapshots(&self) -> Vec<(String, String)> {
        self.state().snapshots.clone()
    }

    /// The sandbox names passed to `delete_branch`.
    pub fn deleted(&self) -> Vec<String> {
        self.state().deleted.clone()
    }

    /// The remote names passed to `expose`.
    pub fn exposed(&self) -> Vec<String> {
        self.state().exposed.clone()
    }

    /// How many times `prune` was called.
    pub fn prunes(&self) -> usize {
        self.state().prunes
    }

    /// How many times the workspace was observed.
    pub fn observed(&self) -> usize {
        self.state().observed
    }

    /// How many times the refs were initialised.
    pub fn ensured(&self) -> usize {
        self.state().ensured
    }

    /// The revisions passed to `advance`.
    pub fn advanced(&self) -> Vec<String> {
        self.state().advanced.clone()
    }

    /// The revisions passed to `set_tip`.
    pub fn tips_set(&self) -> Vec<String> {
        self.state().tips_set.clone()
    }

    /// The revisions passed to `set_synced`.
    pub fn synced_set(&self) -> Vec<String> {
        self.state().synced_set.clone()
    }

    /// The revisions passed to `set_sandbox_tip`.
    pub fn sandbox_set(&self) -> Vec<String> {
        self.state().sandbox_set.clone()
    }

    /// The `(from, to)` tree pairs passed to `deleted_paths`.
    pub fn deleted_calls(&self) -> Vec<(String, String)> {
        self.state().deleted_calls.clone()
    }

    /// Move the shared branch after the double has been built.
    pub fn move_tip(&self, revision: &str) {
        self.state().tip = revision.to_string();
    }

    /// Move only the mutable working-copy revision, leaving the saved tip alone.
    pub fn move_working_copy(&self, revision: &str) {
        self.state().working_copy = Some(revision.to_string());
    }

    /// Fail the next matching operation on this TestVcs instance.
    pub fn fail_once(&self, operation: Operation, point: FaultPoint) {
        self.state().faults.push((operation, point));
    }

    fn take_fault(
        &self,
        state: &mut State,
        operation: Operation,
        point: FaultPoint,
    ) -> Result<(), Error> {
        if let Some(index) = state
            .faults
            .iter()
            .position(|candidate| *candidate == (operation, point))
        {
            state.faults.remove(index);
            return Err(Error::Backend {
                operation: format!("{operation:?}"),
                message: format!("injected {point:?} fault for {operation:?}"),
            });
        }
        Ok(())
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("TestVcs mutex")
    }

    fn state_mut(&mut self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("TestVcs mutex")
    }

    fn sides(&self) -> ConflictSides {
        self.state().sides.clone().unwrap_or(ConflictSides {
            base: Some(TreeId::new("base-tree")),
            ours: TreeId::new("ours-tree"),
            theirs: TreeId::new("theirs-tree"),
        })
    }
}

struct SelectAll;

impl SnapshotSelector for SelectAll {
    fn selects(
        &self,
        _relative: &Path,
        _is_dir: bool,
    ) -> Result<bool, crate::sandbox::contract::Error> {
        Ok(true)
    }
}

fn snapshot_revision(
    workspace: &Workspace,
    staging: &Path,
    message: &str,
    parent: &str,
) -> Result<String, Error> {
    fn hash_tree(
        root: &Path,
        current: &Path,
        hasher: &mut std::collections::hash_map::DefaultHasher,
    ) -> std::io::Result<()> {
        let read = match std::fs::read_dir(current) {
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let mut entries: Vec<std::fs::DirEntry> = read.collect::<Result<_, _>>()?;
        entries.sort_by_key(std::fs::DirEntry::path);
        for entry in entries {
            let path = entry.path();
            path.strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .hash(hasher);
            let metadata = std::fs::symlink_metadata(&path)?;
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                hash_tree(root, &path, hasher)?;
            } else if metadata.file_type().is_symlink() {
                std::fs::read_link(&path)?.to_string_lossy().hash(hasher);
            } else {
                std::fs::read(&path)?.hash(hasher);
            }
        }
        Ok(())
    }

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    workspace.branch().as_str().hash(&mut hasher);
    parent.hash(&mut hasher);
    message.hash(&mut hasher);
    hash_tree(staging, staging, &mut hasher)?;
    Ok(format!("snapshot-{:016x}", hasher.finish()))
}

impl Vcs for TestVcs {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            conflict_model: ConflictModel::Blocking,
            op_log: false,
            bindings: self.state().bindings.unwrap_or(BindingSupport::Copied),
            export: ExportSupport::None,
        }
    }

    fn prepare(&self, sandbox: &str) -> Result<Prepared, Error> {
        let mut state = self.state();
        state.prepared.push(sandbox.to_string());
        match state.failure {
            Failure::None => {}
            Failure::Exists => {
                return Err(Error::Exists {
                    name: sandbox.to_string(),
                });
            }
            Failure::NotFound => {
                return Err(Error::NotFound {
                    name: sandbox.to_string(),
                });
            }
        }
        Ok(Prepared {
            workspace: Workspace::from_branch(git_common::branch_name_for(sandbox)),
            base: Revision::new("base"),
        })
    }

    fn masked_paths(&self, workspace: &Workspace) -> Vec<PathBuf> {
        self.state()
            .masked
            .push(workspace.branch().as_str().to_string());
        vec![PathBuf::from(".git"), PathBuf::from(".jj")]
    }

    fn bound_root(&self, workspace: &Workspace) -> Result<PathBuf, Error> {
        let mut state = self.state();
        state.bound.push(workspace.branch().as_str().to_string());
        match state.bound_root.clone() {
            Some(root) => {
                std::fs::create_dir_all(&root)?;
                Ok(root)
            }
            None => {
                // Resolution tests use a bound workspace. Keep each test
                // double's root unique and remove it when the double drops.
                let root = self
                    .bound_temp
                    .path()
                    .join(workspace.branch().as_str().replace('/', "-"));
                std::fs::create_dir_all(&root)?;
                Ok(root)
            }
        }
    }

    fn restore_workspace(&self, workspace: &Workspace, revision: &Revision) -> Result<(), Error> {
        self.state().restored_workspaces.push((
            workspace.branch().as_str().to_string(),
            revision.as_str().to_string(),
        ));
        Ok(())
    }

    fn identity(&self, _workspace: &Workspace) -> Result<TreeId, Error> {
        Ok(TreeId::new("tree"))
    }

    fn materialise(
        &self,
        workspace: &Workspace,
        revision: &Revision,
        _into: &Path,
    ) -> Result<(), Error> {
        self.calls
            .record(format!("materialise:{}", revision.as_str()));
        let mut state = self.state();
        self.take_fault(&mut state, Operation::Materialise, FaultPoint::Before)?;
        state.materialised.push((
            workspace.branch().as_str().to_string(),
            revision.as_str().to_string(),
        ));
        self.take_fault(&mut state, Operation::Materialise, FaultPoint::After)
    }

    fn materialise_tree(
        &self,
        _workspace: &Workspace,
        tree: &TreeId,
        into: &Path,
    ) -> Result<(), Error> {
        let mut state = self.state();
        self.take_fault(&mut state, Operation::Materialise, FaultPoint::Before)?;
        state
            .materialised_trees
            .push((tree.as_str().to_string(), into.display().to_string()));
        self.take_fault(&mut state, Operation::Materialise, FaultPoint::After)
    }

    fn snapshot_filter(
        &self,
        _workspace: &Workspace,
        _rules_root: &Path,
    ) -> Result<Arc<dyn SnapshotSelector>, Error> {
        Ok(Arc::new(SelectAll))
    }

    fn ignore_files(&self) -> Arc<dyn SnapshotSelector> {
        Arc::new(SelectAll)
    }

    fn snapshot(
        &self,
        workspace: &Workspace,
        staging: &Path,
        message: &str,
    ) -> Result<Revision, Error> {
        self.calls.record(format!("snapshot:{message}"));
        let mut state = self.state();
        self.take_fault(&mut state, Operation::Snapshot, FaultPoint::Before)?;
        state
            .snapshots
            .push((workspace.branch().as_str().to_string(), message.to_string()));
        state.snapshot_paths.push(staging.display().to_string());
        if state.snapshot_fails {
            return Err(Error::Backend {
                operation: "snapshot".to_string(),
                message: "the test backend refused the snapshot".to_string(),
            });
        }
        let revision = snapshot_revision(workspace, staging, message, &state.sandbox_tip)?;
        state.snapshot_revisions.push(revision.clone());
        state.sandbox_tip = revision.clone();
        state.working_copy = Some(revision.clone());
        if let Some(external) = state.snapshot_races.pop() {
            state.tip = external;
        }
        self.take_fault(&mut state, Operation::Snapshot, FaultPoint::After)?;
        Ok(Revision::new(revision))
    }

    fn sandboxes(&self) -> Result<Vec<String>, Error> {
        Ok(self.state().sandboxes.clone())
    }

    fn delete_branch(&self, sandbox: &str) -> Result<(), Error> {
        self.calls.record(format!("delete-branch:{sandbox}"));
        self.state().deleted.push(sandbox.to_string());
        Ok(())
    }

    fn state_path(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/litterbox/test/store"))
    }

    fn expose(&self, name: &str) -> Result<bool, Error> {
        self.state().exposed.push(name.to_string());
        Ok(true)
    }

    fn prune(&self) -> Result<(), Error> {
        self.state().prunes += 1;
        Ok(())
    }

    fn tip(&self, _workspace: &Workspace) -> Result<Revision, Error> {
        let state = self.state();
        if state.tip_absent {
            return Err(Error::NotFound {
                name: "shared".to_string(),
            });
        }
        Ok(Revision::new(state.tip.clone()))
    }

    fn set_tip(&self, _workspace: &Workspace, revision: &Revision) -> Result<(), Error> {
        self.state().tips_set.push(revision.as_str().to_string());
        Ok(())
    }

    fn synced(&self, _workspace: &Workspace) -> Result<Revision, Error> {
        let mut state = self.state();
        self.take_fault(&mut state, Operation::Synced, FaultPoint::Before)?;
        Ok(Revision::new(state.synced.clone()))
    }

    fn set_synced(&self, _workspace: &Workspace, revision: &Revision) -> Result<(), Error> {
        let mut state = self.state();
        self.take_fault(&mut state, Operation::SetSynced, FaultPoint::Before)?;
        state.synced_set.push(revision.as_str().to_string());
        state.synced = revision.as_str().to_string();
        self.take_fault(&mut state, Operation::SetSynced, FaultPoint::After)
    }

    fn merge(
        &self,
        _base: &Revision,
        _ours: &Revision,
        _theirs: &Revision,
    ) -> Result<Merge, Error> {
        Err(unsupported("merge"))
    }

    fn resolve_begin(&self, _workspace: &Workspace) -> Result<Begun, Error> {
        let mut state = self.state();
        self.take_fault(&mut state, Operation::ResolveBegin, FaultPoint::Before)?;
        let revision = state.resolution.clone();
        self.calls.record(format!("resolve-begin:{revision}"));
        state.sandbox_tip = revision.clone();
        state.working_copy = Some(revision.clone());
        self.take_fault(&mut state, Operation::ResolveBegin, FaultPoint::After)?;
        Ok(Begun {
            revision: Revision::new(revision),
        })
    }

    fn resolve_abandon(&self, _workspace: &Workspace, ours: &Revision) -> Result<Revision, Error> {
        self.calls.record(format!("resolve-abandon:{ours}"));
        let mut state = self.state();
        self.take_fault(&mut state, Operation::ResolveAbandon, FaultPoint::Before)?;
        state.sandbox_tip = ours.as_str().to_string();
        state.working_copy = Some(ours.as_str().to_string());
        self.take_fault(&mut state, Operation::ResolveAbandon, FaultPoint::After)?;
        Ok(Revision::new(ours.as_str().to_string()))
    }

    fn conflicts(&self, revision: &Revision) -> Result<Vec<Conflict>, Error> {
        let state = self.state();
        if let Some(conflicts) = state.conflicts_by_revision.get(revision.as_str()) {
            return Ok(conflicts.clone());
        }
        Ok(state.conflicts.clone())
    }

    fn conflict_sides(
        &self,
        revision: &Revision,
        _path: &Path,
        _base: Option<&Revision>,
    ) -> Result<ConflictSides, Error> {
        self.calls.record(format!("conflict-sides:{revision}"));
        let mut state = self.state();
        self.take_fault(&mut state, Operation::ConflictSides, FaultPoint::Before)?;
        let sides = state.sides.clone().unwrap_or(ConflictSides {
            base: Some(TreeId::new("base-tree")),
            ours: TreeId::new("ours-tree"),
            theirs: TreeId::new("theirs-tree"),
        });
        self.take_fault(&mut state, Operation::ConflictSides, FaultPoint::After)?;
        Ok(sides)
    }

    fn blob(&self, tree: &TreeId, path: &Path) -> Result<Option<Vec<u8>>, Error> {
        let mut state = self.state();
        self.take_fault(&mut state, Operation::Blob, FaultPoint::Before)?;
        let bytes = if state
            .empty_blobs
            .contains(&(tree.as_str().to_string(), path.display().to_string()))
        {
            Vec::new()
        } else {
            format!("{} from {}", path.display(), tree.as_str()).into_bytes()
        };
        self.take_fault(&mut state, Operation::Blob, FaultPoint::After)?;
        Ok(Some(bytes))
    }

    fn resolve(&self, _revision: &Revision, _paths: &[PathBuf]) -> Result<Revision, Error> {
        Err(unsupported("resolve"))
    }

    fn abort(&self, _revision: &Revision) -> Result<(), Error> {
        Err(unsupported("abort"))
    }

    fn history(&self, _workspace: &Workspace) -> Result<Vec<HistoryStep>, Error> {
        Ok(self.state().history.clone())
    }

    fn restore(&self, _workspace: &Workspace, revision: &Revision) -> Result<Restored, Error> {
        let mut state = self.state();
        self.take_fault(&mut state, Operation::Restore, FaultPoint::Before)?;
        let previous = state.tip.clone();
        state
            .restored
            .push((previous, revision.as_str().to_string()));
        state.tip = revision.as_str().to_string();
        state.sandbox_tip = revision.as_str().to_string();
        state.synced = revision.as_str().to_string();
        state.working_copy = Some(revision.as_str().to_string());
        self.take_fault(&mut state, Operation::Restore, FaultPoint::After)?;
        Ok(Restored {
            revision: revision.clone(),
            created: true,
        })
    }

    fn restore_preflight(&self, _workspace: &Workspace, _revision: &Revision) -> Result<(), Error> {
        let state = self.state();
        if state
            .conflicts_by_revision
            .get(&state.tip)
            .is_some_and(|conflicts| !conflicts.is_empty())
        {
            return Err(Error::Backend {
                operation: "restore".to_string(),
                message: "the shared commit is conflicted; resolve it first".to_string(),
            });
        }
        Ok(())
    }

    fn export(&self) -> Result<(), Error> {
        Ok(())
    }

    fn tree(&self, revision: &Revision) -> Result<TreeId, Error> {
        Ok(TreeId::new(
            self.state()
                .trees
                .get(revision.as_str())
                .cloned()
                .unwrap_or_else(|| "tree".to_string()),
        ))
    }

    fn sandbox_tip(&self, _workspace: &Workspace) -> Result<Revision, Error> {
        let state = self.state();
        if state.sandbox_absent {
            return Err(Error::NotFound {
                name: "sandbox".to_string(),
            });
        }
        Ok(Revision::new(state.sandbox_tip.clone()))
    }

    fn working_copy_tip(&self, workspace: &Workspace) -> Result<Revision, Error> {
        self.calls.record("working-copy-tip");
        let mut state = self.state();
        self.take_fault(&mut state, Operation::WorkingCopyTip, FaultPoint::Before)?;
        let revision = state
            .working_copy
            .clone()
            .unwrap_or_else(|| state.sandbox_tip.clone());
        self.take_fault(&mut state, Operation::WorkingCopyTip, FaultPoint::After)?;
        if state.sandbox_absent {
            return Err(Error::NotFound {
                name: workspace.branch().to_string(),
            });
        }
        Ok(Revision::new(revision))
    }

    fn set_sandbox_tip(&self, _workspace: &Workspace, revision: &Revision) -> Result<(), Error> {
        let mut state = self.state();
        self.take_fault(&mut state, Operation::SetSandboxTip, FaultPoint::Before)?;
        state.sandbox_set.push(revision.as_str().to_string());
        state.sandbox_tip = revision.as_str().to_string();
        state.working_copy = Some(revision.as_str().to_string());
        self.take_fault(&mut state, Operation::SetSandboxTip, FaultPoint::After)
    }

    fn advance(
        &self,
        _workspace: &Workspace,
        revision: &Revision,
        expected: &Revision,
    ) -> Result<(), Error> {
        let mut state = self.state();
        self.take_fault(&mut state, Operation::Advance, FaultPoint::Before)?;
        if expected.as_str() != state.tip {
            return Err(Error::Raced);
        }
        state.advanced.push(revision.as_str().to_string());
        state.tip = revision.as_str().to_string();
        self.take_fault(&mut state, Operation::Advance, FaultPoint::After)
    }

    fn deleted_paths(&self, from: &TreeId, to: &TreeId) -> Result<Vec<PathBuf>, Error> {
        let mut state = self.state();
        let key = (from.as_str().to_string(), to.as_str().to_string());
        state.deleted_calls.push(key.clone());
        Ok(state.deleted_paths.get(&key).cloned().unwrap_or_default())
    }

    fn changed_paths(&self, from: &TreeId, to: &TreeId) -> Result<Vec<PathBuf>, Error> {
        let state = self.state();
        let key = (from.as_str().to_string(), to.as_str().to_string());
        let mut paths = state.deleted_paths.get(&key).cloned().unwrap_or_default();
        if let Some(changed) = state.changed_paths.get(&key) {
            paths.extend(changed.iter().cloned());
        }
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    fn observe(&self, _workspace: &Workspace, _staging: &Path) -> Result<TreeId, Error> {
        self.state().observed += 1;
        Ok(TreeId::new(self.state().observed_tree.clone()))
    }

    fn is_ancestor(&self, _ancestor: &Revision, _descendant: &Revision) -> Result<bool, Error> {
        Ok(self.state().ancestor)
    }

    fn ensure_refs(&self, _workspace: &Workspace) -> Result<(), Error> {
        let mut state = self.state();
        state.ensured += 1;
        if state.sandbox_absent && !state.tip_absent {
            let tip = state.tip.clone();
            state.sandbox_tip = tip;
            state.sandbox_absent = false;
        }
        Ok(())
    }

    fn report(&self, _workspace: &Workspace) -> Result<Report, Error> {
        let state = self.state();
        let conflicts = state
            .conflicts_by_revision
            .get(&state.tip)
            .unwrap_or(&state.conflicts)
            .iter()
            .map(|conflict| conflict.path.clone())
            .collect();
        Ok(Report {
            base: Revision::new(state.synced.clone()),
            branch: Revision::new(state.tip.clone()),
            sandbox: (!state.sandbox_absent).then(|| Revision::new(state.sandbox_tip.clone())),
            conflicts,
            worktree: None,
            reflog: None,
            next: None,
        })
    }

    fn stage(&self, _workspace: &Workspace) -> Result<Staged, Error> {
        Ok(Staged {
            path: PathBuf::from("/litterbox/test/reconcile"),
            branch: Revision::new(self.state().tip.clone()),
            conflicts: Vec::new(),
        })
    }

    fn finish(&self, _workspace: &Workspace) -> Result<Finished, Error> {
        Ok(Finished::Landed {
            branch: Revision::new(self.state().tip.clone()),
        })
    }

    fn discard_stage(&self, _workspace: &Workspace) -> Result<(), Error> {
        self.state().staging = None;
        Ok(())
    }

    fn staging(&self, workspace: &Workspace) -> Option<PathBuf> {
        self.calls.record(format!("staging:{}", workspace.branch()));
        self.state().staging.clone()
    }
}

fn unsupported(operation: &str) -> Error {
    Error::Unsupported {
        operation: operation.to_string(),
        backend: "test".to_string(),
        primitive: "nothing".to_string(),
        reason: "not used by orchestration tests".to_string(),
        remedy: "do not call it".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_records_the_call_and_returns_a_branch() {
        let vcs = TestVcs::new();
        let prepared = vcs.prepare("example").expect("prepare");

        assert_eq!(vcs.prepared(), vec!["example"]);
        assert_eq!(prepared.workspace.branch().as_str(), "litterbox/example");
    }

    #[test]
    fn prepare_can_report_exists_or_not_found() {
        let exists = TestVcs::new().failing_prepare_exists();
        let not_found = TestVcs::new().failing_prepare_not_found();

        assert!(matches!(
            exists.prepare("example"),
            Err(Error::Exists { .. })
        ));
        assert!(matches!(
            not_found.prepare("example"),
            Err(Error::NotFound { .. })
        ));
    }

    #[test]
    fn materialise_and_snapshot_are_recorded() {
        let vcs = TestVcs::new();
        let prepared = vcs.prepare("example").expect("prepare");
        let staging = Path::new("/tmp/staging");

        vcs.materialise(&prepared.workspace, &prepared.base, staging)
            .expect("materialise");
        vcs.snapshot(&prepared.workspace, staging, "message")
            .expect("snapshot");

        assert_eq!(
            vcs.materialised(),
            vec![("litterbox/example".to_string(), "base".to_string())]
        );
        assert_eq!(
            vcs.snapshots(),
            vec![("litterbox/example".to_string(), "message".to_string())]
        );
    }

    #[test]
    fn snapshot_revisions_derive_from_content_and_parent() {
        let vcs = TestVcs::new();
        let workspace = Workspace::from_branch("litterbox/example");
        let staging = tempfile::TempDir::new().expect("staging");
        std::fs::write(staging.path().join("file.txt"), "one").expect("one");
        let first = vcs
            .snapshot(&workspace, staging.path(), "message")
            .expect("first");
        std::fs::write(staging.path().join("file.txt"), "two").expect("two");
        let second = vcs
            .snapshot(&workspace, staging.path(), "message")
            .expect("second");

        assert_ne!(first, second);
        assert!(first.as_str().starts_with("snapshot-"));
        assert!(second.as_str().starts_with("snapshot-"));
    }

    #[test]
    fn default_bound_roots_are_unique_and_removed_on_drop() {
        let workspace = Workspace::from_branch("litterbox/demo");
        let first = TestVcs::new();
        let first_root = first.bound_root(&workspace).expect("first root");
        let second = TestVcs::new();
        let second_root = second.bound_root(&workspace).expect("second root");
        assert_ne!(first_root, second_root);

        drop(first);
        assert!(!first_root.exists());
        drop(second);
        assert!(!second_root.exists());
    }

    #[test]
    fn configured_sandboxes_are_returned() {
        let vcs = TestVcs::new().with_sandboxes(&["one", "two"]);

        assert_eq!(vcs.sandboxes().expect("sandboxes"), vec!["one", "two"]);
    }
}
