use std::path::Path;
use std::sync::{Arc, Mutex};

use tempfile::TempDir;

use crate::metadata_store::{
    self, LoadedSandbox, ResolutionPhase, StoredResolution, StoredSandbox,
};
use crate::orchestrator::resolve::Resolver;
use crate::sandbox::contract::{Backend, Error, SandboxRecord, WorkspaceBinding};
use crate::sandbox::selected::Selected;
use crate::testing::vcs::{Operation, TestVcs};
use crate::testing::{CallLog, FaultPoint, TestBackend};
use crate::vcs::{Vcs, Workspace};

fn selected() -> Selected {
    let core: Arc<dyn Backend> = Arc::new(TestBackend::new());
    Selected::new("test", core)
}

fn selected_with(backend: &Arc<TestBackend>) -> Selected {
    Selected::new("test", backend.clone())
}

struct TestRecords {
    calls: CallLog,
    faults: Mutex<Vec<(Option<ResolutionPhase>, FaultPoint)>>,
}

impl TestRecords {
    fn new(calls: CallLog) -> Self {
        Self {
            calls,
            faults: Mutex::new(Vec::new()),
        }
    }

    fn fail_phase(&self, phase: Option<ResolutionPhase>, point: FaultPoint) {
        self.faults
            .lock()
            .expect("record faults")
            .push((phase, point));
    }

    fn take_fault(&self, phase: Option<ResolutionPhase>, point: FaultPoint) -> Result<(), Error> {
        let mut faults = self.faults.lock().expect("record faults");
        if let Some(index) = faults
            .iter()
            .position(|candidate| *candidate == (phase, point))
        {
            faults.remove(index);
            return Err(Error::failed(format!(
                "injected {point:?} metadata-store fault for {phase:?}"
            )));
        }
        Ok(())
    }

    fn store(&self, dir: &Path, name: &str, stored: &StoredSandbox) -> Result<(), Error> {
        let phase = stored.resolution.as_ref().map(|open| open.phase);
        self.calls.record(format!("record:{phase:?}"));
        self.take_fault(phase, FaultPoint::Before)?;
        metadata_store::store_sandbox_at(dir, name, stored)?;
        self.take_fault(phase, FaultPoint::After)
    }
}

fn current(loaded: LoadedSandbox) -> StoredSandbox {
    match loaded {
        LoadedSandbox::Current(stored) => *stored,
        LoadedSandbox::Corrupt { path, reason } => {
            panic!("the record at {} is corrupt: {reason}", path.display())
        }
    }
}

fn stored() -> StoredSandbox {
    StoredSandbox {
        sandbox: SandboxRecord {
            name: "demo".to_string(),
            backend: "test".to_string(),
            project_slug: "project".to_string(),
            data: toml::from_str("steps = []").expect("test backend data"),
        },
        branch_name: "litterbox/demo".to_string(),
        remote: false,
        binding: Some(WorkspaceBinding::Bound),
        vcs: None,
        merge: None,
        resolution: None,
        restore: None,
    }
}

fn vcs_with(branch: &str, conflicts: &[&str], sandbox: &str, left: &[&str]) -> Arc<dyn Vcs> {
    let vcs = TestVcs::new()
        .with_tip(branch)
        .with_sandbox_tip(sandbox)
        .with_synced("synced-revision")
        .with_conflicts_for(branch, conflicts);
    let vcs = if left.is_empty() {
        vcs
    } else {
        vcs.with_conflicts_for("resolution-revision", left)
    };
    Arc::new(vcs)
}

#[tokio::test]
async fn begin_records_the_resolution_and_a_second_begin_is_refused() {
    let dir = TempDir::new().expect("tempdir");
    let stored = stored();
    let selected = selected();
    let vcs = vcs_with("branch-tip", &[], "sandbox-tip", &["file.txt"]);

    let began = Resolver::new(&vcs, &stored, &selected, dir.path())
        .begin()
        .await
        .expect("begin");
    assert_eq!(began.synced.as_str(), "synced-revision");
    assert_eq!(began.conflicts.len(), 1);

    let reloaded = current(
        metadata_store::load_sandbox_at(dir.path(), "demo")
            .expect("load")
            .expect("present"),
    );
    assert_eq!(
        reloaded.resolution.clone().expect("recorded").synced,
        "synced-revision",
        "the record outlives the call"
    );

    let second = Resolver::new(&vcs, &reloaded, &selected, dir.path())
        .begin()
        .await;
    assert!(second.is_err(), "a second begin must fail");
}

#[tokio::test]
async fn copied_publication_is_recorded_before_upload_and_made_resolving_after_it() {
    let dir = TempDir::new().expect("tempdir");
    let mut stored = stored();
    stored.binding = Some(WorkspaceBinding::Copied);
    let calls = CallLog::default();
    let backend = Arc::new(TestBackend::new().with_call_log(calls.clone()));
    let selected = selected_with(&backend);
    let test = Arc::new(
        TestVcs::new()
            .with_call_log(calls.clone())
            .with_tip("branch-tip")
            .with_sandbox_tip("sandbox-tip")
            .with_synced("synced-revision")
            .with_conflicts_for("resolution-revision", &["file.txt"]),
    );
    let vcs: Arc<dyn Vcs> = test.clone();
    let records = TestRecords::new(calls.clone());
    let writer = |dir: &Path, name: &str, stored: &StoredSandbox| records.store(dir, name, stored);

    Resolver::new(&vcs, &stored, &selected, dir.path())
        .with_record_writer(&writer)
        .begin()
        .await
        .expect("begin publishes the recorded conflict");

    let relevant: Vec<String> = calls
        .entries()
        .into_iter()
        .filter(|call| {
            call.starts_with("resolve-begin:")
                || call.starts_with("record:")
                || call.starts_with("materialise:")
                || call.starts_with("upload:")
        })
        .collect();
    assert_eq!(
        relevant,
        vec![
            "record:Some(Preparing)",
            "resolve-begin:resolution-revision",
            "record:Some(Publishing)",
            "materialise:resolution-revision",
            "upload:demo",
            "record:Some(Resolving)",
        ]
    );
    let reloaded = current(
        metadata_store::load_sandbox_at(dir.path(), "demo")
            .expect("load")
            .expect("present"),
    );
    assert_eq!(
        reloaded.resolution.expect("open").phase,
        ResolutionPhase::Resolving
    );
}

#[tokio::test]
async fn preparing_is_durable_before_the_first_backend_mutation() {
    let dir = TempDir::new().expect("tempdir");
    let stored = stored();
    let selected = selected();
    let test = Arc::new(
        TestVcs::new()
            .with_tip("branch-tip")
            .with_sandbox_tip("sandbox-tip")
            .with_synced("synced-revision")
            .with_conflicts_for("resolution-revision", &["file.txt"]),
    );
    let vcs: Arc<dyn Vcs> = test.clone();
    let records = TestRecords::new(CallLog::default());
    records.fail_phase(Some(ResolutionPhase::Preparing), FaultPoint::Before);
    let writer = |dir: &Path, name: &str, stored: &StoredSandbox| records.store(dir, name, stored);

    Resolver::new(&vcs, &stored, &selected, dir.path())
        .with_record_writer(&writer)
        .begin()
        .await
        .expect_err("the preparing journal fails");
    assert!(
        test.calls()
            .entries()
            .iter()
            .all(|call| !call.starts_with("resolve-begin:")),
        "no backend conflict exists without its durable parents"
    );
}

#[tokio::test]
async fn a_publishing_record_failure_retries_from_preparing() {
    let dir = TempDir::new().expect("tempdir");
    let mut stored = stored();
    stored.binding = Some(WorkspaceBinding::Copied);
    let backend = Arc::new(TestBackend::new());
    let selected = selected_with(&backend);
    let test = Arc::new(
        TestVcs::new()
            .with_tip("branch-tip")
            .with_sandbox_tip("sandbox-tip")
            .with_synced("synced-revision")
            .with_conflicts_for("resolution-revision", &["file.txt"]),
    );
    let vcs: Arc<dyn Vcs> = test.clone();
    let records = TestRecords::new(CallLog::default());
    records.fail_phase(Some(ResolutionPhase::Publishing), FaultPoint::Before);
    let writer = |dir: &Path, name: &str, stored: &StoredSandbox| records.store(dir, name, stored);

    Resolver::new(&vcs, &stored, &selected, dir.path())
        .with_record_writer(&writer)
        .begin()
        .await
        .expect_err("the publishing journal fails");
    let reloaded = current(
        metadata_store::load_sandbox_at(dir.path(), "demo")
            .expect("load")
            .expect("present"),
    );
    let preparing = reloaded.resolution.as_ref().expect("Preparing");
    assert_eq!(preparing.phase, ResolutionPhase::Preparing);
    assert!(preparing.conflict.is_empty());

    Resolver::new(&vcs, &reloaded, &selected, dir.path())
        .with_record_writer(&writer)
        .begin()
        .await
        .expect("retry rebuilds and records the conflict");
    let calls = test.calls().entries();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("resolve-abandon:"))
            .count(),
        1,
        "the retry removes any partial merge first"
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("resolve-begin:"))
            .count(),
        2,
        "the retry rebuilds from the recorded parents"
    );
}

#[tokio::test]
async fn publishing_begin_retries_the_same_merge_before_and_after_a_landed_upload() {
    for point in [FaultPoint::Before, FaultPoint::After] {
        let dir = TempDir::new().expect("tempdir");
        let mut stored = stored();
        stored.binding = Some(WorkspaceBinding::Copied);
        let backend = Arc::new(TestBackend::new());
        backend.fail_next_upload(point);
        let selected = selected_with(&backend);
        let test = Arc::new(
            TestVcs::new()
                .with_tip("branch-tip")
                .with_sandbox_tip("sandbox-tip")
                .with_synced("synced-revision")
                .with_conflicts_for("resolution-revision", &["file.txt"]),
        );
        let vcs: Arc<dyn Vcs> = test.clone();

        let error = Resolver::new(&vcs, &stored, &selected, dir.path())
            .begin()
            .await
            .expect_err("the injected publication fault stops begin");
        assert!(
            error
                .to_string()
                .contains("retry `sandbox-reconcile begin`"),
            "{error}"
        );
        assert!(error.to_string().contains("abandon"), "{error}");
        let reloaded = current(
            metadata_store::load_sandbox_at(dir.path(), "demo")
                .expect("load")
                .expect("present"),
        );
        assert_eq!(
            reloaded.resolution.as_ref().expect("Publishing").phase,
            ResolutionPhase::Publishing
        );

        Resolver::new(&vcs, &reloaded, &selected, dir.path())
            .begin()
            .await
            .expect("retry completes publication");
        assert_eq!(
            test.calls()
                .entries()
                .iter()
                .filter(|call| call.starts_with("resolve-begin:"))
                .count(),
            1,
            "retry does not recreate the merge at {point:?}"
        );
        assert!(
            test.snapshots().is_empty(),
            "retry does not snapshot at {point:?}"
        );
        assert_eq!(
            backend
                .calls()
                .entries()
                .iter()
                .filter(|call| call.starts_with("upload:"))
                .count(),
            2,
            "only the publication is retried at {point:?}"
        );
        let finished = current(
            metadata_store::load_sandbox_at(dir.path(), "demo")
                .expect("load")
                .expect("present"),
        );
        assert_eq!(
            finished.resolution.expect("open").phase,
            ResolutionPhase::Resolving
        );
    }
}

#[tokio::test]
async fn a_phase_update_failure_retains_publishing_for_retry() {
    let dir = TempDir::new().expect("tempdir");
    let mut stored = stored();
    stored.binding = Some(WorkspaceBinding::Copied);
    let backend = Arc::new(TestBackend::new());
    let selected = selected_with(&backend);
    let vcs: Arc<dyn Vcs> = Arc::new(
        TestVcs::new()
            .with_tip("branch-tip")
            .with_sandbox_tip("sandbox-tip")
            .with_synced("synced-revision")
            .with_conflicts_for("resolution-revision", &["file.txt"]),
    );
    let records = TestRecords::new(CallLog::default());
    records.fail_phase(Some(ResolutionPhase::Resolving), FaultPoint::Before);
    let writer = |dir: &Path, name: &str, stored: &StoredSandbox| records.store(dir, name, stored);

    let error = Resolver::new(&vcs, &stored, &selected, dir.path())
        .with_record_writer(&writer)
        .begin()
        .await
        .expect_err("the phase update fails after upload");
    assert!(
        error
            .to_string()
            .contains("retry `sandbox-reconcile begin`"),
        "{error}"
    );
    let reloaded = current(
        metadata_store::load_sandbox_at(dir.path(), "demo")
            .expect("load")
            .expect("present"),
    );
    assert_eq!(
        reloaded.resolution.as_ref().expect("Publishing").phase,
        ResolutionPhase::Publishing
    );

    Resolver::new(&vcs, &reloaded, &selected, dir.path())
        .with_record_writer(&writer)
        .begin()
        .await
        .expect("retry");
    let resolved = current(
        metadata_store::load_sandbox_at(dir.path(), "demo")
            .expect("load")
            .expect("present"),
    );
    assert_eq!(
        resolved.resolution.expect("open").phase,
        ResolutionPhase::Resolving
    );
}

#[tokio::test]
async fn begin_snapshots_the_workspace_before_reading_the_sandbox_side() {
    let dir = TempDir::new().expect("tempdir");
    let stored = stored();
    let selected = selected();
    let test = Arc::new(
        TestVcs::new()
            .with_observed_tree("edited")
            .with_conflicts_for("resolution-revision", &["file.txt"]),
    );
    let vcs: Arc<dyn Vcs> = test.clone();

    Resolver::new(&vcs, &stored, &selected, dir.path())
        .begin()
        .await
        .expect("begin");

    assert_eq!(test.snapshots().len(), 1, "the workspace is recorded first");
    let reloaded = current(
        metadata_store::load_sandbox_at(dir.path(), "demo")
            .expect("load")
            .expect("present"),
    );
    let published = test.snapshot_revisions()[0].clone();
    assert_eq!(
        reloaded.resolution.expect("recorded").ours,
        published.as_str(),
        "ours is the generated snapshot revision, not the pre-edit tip"
    );
}

#[tokio::test]
async fn begin_fails_on_a_shared_branch_tip_that_already_conflicts() {
    let dir = TempDir::new().expect("tempdir");
    let selected = selected();
    let mut stored = stored();
    stored.vcs = Some("jj".to_string());
    let vcs = vcs_with("branch-tip", &["file.txt"], "sandbox-tip", &[]);

    let error = Resolver::new(&vcs, &stored, &selected, dir.path())
        .begin()
        .await
        .expect_err("a broken tip is the owner's to fix");

    let message = error.to_string();
    assert!(
        message.contains("resolves only the merge it creates"),
        "{message}"
    );
    assert!(message.contains("jj edit"), "it names the fix: {message}");
    assert!(
        metadata_store::load_sandbox_at(dir.path(), "demo")
            .expect("load")
            .is_none(),
        "a failed begin writes no record"
    );
}

#[tokio::test]
async fn the_error_names_a_git_fix_for_a_git_sandbox() {
    let dir = TempDir::new().expect("tempdir");
    let selected = selected();
    let mut stored = stored();
    stored.vcs = Some("git".to_string());
    let vcs = vcs_with("branch-tip", &["file.txt"], "sandbox-tip", &[]);

    let error = Resolver::new(&vcs, &stored, &selected, dir.path())
        .begin()
        .await
        .expect_err("a broken tip is the owner's to fix");

    let message = error.to_string();
    assert!(
        message.contains("git commit --amend"),
        "the fix matches the tool: {message}"
    );
    assert!(
        !message.contains("jj edit"),
        "a Git sandbox is not told to run jj: {message}"
    );
}

#[tokio::test]
async fn begin_without_a_conflict_reports_the_state() {
    let dir = TempDir::new().expect("tempdir");
    let stored = stored();
    let selected = selected();
    let vcs = vcs_with("branch-tip", &[], "sandbox-tip", &[]);

    let error = Resolver::new(&vcs, &stored, &selected, dir.path())
        .begin()
        .await
        .expect_err("no conflict");
    assert!(
        error.to_string().contains("without a conflict"),
        "the message names the state: {error}"
    );
    assert!(
        metadata_store::load_sandbox_at(dir.path(), "demo")
            .expect("load")
            .is_none_or(|loaded| current(loaded).resolution.is_none()),
        "a failed begin leaves no open resolution"
    );
}

#[tokio::test]
async fn copied_begin_without_a_conflict_does_not_rewrite_the_workspace() {
    let dir = TempDir::new().expect("tempdir");
    let mut stored = stored();
    stored.binding = Some(WorkspaceBinding::Copied);
    let backend = Arc::new(TestBackend::new());
    let selected = selected_with(&backend);
    let test = Arc::new(
        TestVcs::new()
            .with_tip("branch-tip")
            .with_sandbox_tip("sandbox-tip")
            .with_synced("synced-revision"),
    );
    let vcs: Arc<dyn Vcs> = test.clone();

    Resolver::new(&vcs, &stored, &selected, dir.path())
        .begin()
        .await
        .expect_err("no conflict");

    assert!(test.materialised().is_empty(), "no tree is staged");
    assert!(
        !backend
            .calls()
            .entries()
            .iter()
            .any(|call| call.starts_with("upload:")),
        "the copied workspace is not uploaded or rewritten"
    );
    assert!(
        metadata_store::load_sandbox_at(dir.path(), "demo")
            .expect("load")
            .is_none_or(|loaded| current(loaded).resolution.is_none()),
        "no open resolution remains"
    );
}

#[tokio::test]
async fn publishing_blocks_finish_and_abandon_remains_a_recovery_exit() {
    let dir = TempDir::new().expect("tempdir");
    let selected = selected();
    let vcs: Arc<dyn Vcs> = Arc::new(TestVcs::new());
    let mut stored = stored();
    stored.resolution = Some(StoredResolution {
        phase: ResolutionPhase::Publishing,
        resolved: None,
        synced: "synced".to_string(),
        ours: "ours".to_string(),
        conflict: "conflict".to_string(),
        theirs: "theirs".to_string(),
    });
    metadata_store::store_sandbox_at(dir.path(), "demo", &stored).expect("store");

    let error = Resolver::new(&vcs, &stored, &selected, dir.path())
        .finish()
        .expect_err("finish is blocked during publication");
    assert!(
        error.to_string().contains("publication is incomplete"),
        "{error}"
    );

    Resolver::new(&vcs, &stored, &selected, dir.path())
        .abandon()
        .await
        .expect("abandon is allowed");
    let reloaded = current(
        metadata_store::load_sandbox_at(dir.path(), "demo")
            .expect("load")
            .expect("present"),
    );
    assert!(reloaded.resolution.is_none());
}

#[tokio::test]
async fn finish_fails_while_conflicts_remain_and_clears_when_they_are_gone() {
    let dir = TempDir::new().expect("tempdir");
    let selected = selected();
    let dirty = vcs_with("branch-tip", &[], "sandbox-tip", &["file.txt"]);
    let record = stored();
    let resolver = Resolver::new(&dirty, &record, &selected, dir.path());
    resolver.begin().await.expect("begin");
    assert!(
        resolver.finish().is_err(),
        "finish fails while the working copy conflicts"
    );

    let clean = TempDir::new().expect("tempdir");
    let resolved = Arc::new(
        TestVcs::new()
            .with_tip("branch-tip")
            .with_sandbox_tip("sandbox-tip")
            .with_synced("synced-revision")
            .with_conflicts_for("resolution-revision", &["file.txt"]),
    );
    let as_dyn: Arc<dyn Vcs> = resolved.clone();
    let record = stored();
    let resolver = Resolver::new(&as_dyn, &record, &selected, clean.path());
    resolver.begin().await.expect("begin");
    resolved.clear_conflicts("resolution-revision");
    resolver.finish().expect("finish");
    let reloaded = current(
        metadata_store::load_sandbox_at(clean.path(), "demo")
            .expect("load")
            .expect("present"),
    );
    assert!(reloaded.resolution.is_none(), "finish clears it");
}

#[tokio::test]
async fn finish_retries_from_reloaded_finishing_records_without_duplicate_advancement() {
    let cases = [
        (Some(Operation::Advance), FaultPoint::Before),
        (Some(Operation::Advance), FaultPoint::After),
        (Some(Operation::SetSandboxTip), FaultPoint::Before),
        (Some(Operation::SetSandboxTip), FaultPoint::After),
        (Some(Operation::SetSynced), FaultPoint::Before),
        (Some(Operation::SetSynced), FaultPoint::After),
        (None, FaultPoint::Before),
        (None, FaultPoint::After),
    ];

    for (operation, point) in cases {
        let dir = TempDir::new().expect("tempdir");
        let selected = selected();
        let test = Arc::new(
            TestVcs::new()
                .with_tip("branch-tip")
                .with_sandbox_tip("sandbox-tip")
                .with_synced("synced-revision")
                .with_conflicts_for("resolution-revision", &["file.txt"]),
        );
        let vcs: Arc<dyn Vcs> = test.clone();
        let stored = stored();
        let records = TestRecords::new(CallLog::default());
        let writer =
            |dir: &Path, name: &str, stored: &StoredSandbox| records.store(dir, name, stored);
        Resolver::new(&vcs, &stored, &selected, dir.path())
            .with_record_writer(&writer)
            .begin()
            .await
            .expect("begin");
        test.clear_conflicts("resolution-revision");
        if let Some(operation) = operation {
            test.fail_once(operation, point);
        } else {
            records.fail_phase(None, point);
        }

        let initial = current(
            metadata_store::load_sandbox_at(dir.path(), "demo")
                .expect("load")
                .expect("present"),
        );
        let error = Resolver::new(&vcs, &initial, &selected, dir.path())
            .with_record_writer(&writer)
            .finish()
            .expect_err("the injected finish step fails");
        assert!(
            error
                .to_string()
                .contains("retry `sandbox-reconcile finish`"),
            "{operation:?} {point:?}: {error}"
        );

        let reloaded = current(
            metadata_store::load_sandbox_at(dir.path(), "demo")
                .expect("load")
                .expect("present"),
        );
        let cleared_after_error = operation.is_none() && point == FaultPoint::After;
        if cleared_after_error {
            assert!(reloaded.resolution.is_none());
        } else {
            let open = reloaded.resolution.as_ref().expect("Finishing record");
            assert_eq!(open.phase, ResolutionPhase::Finishing);
            assert_eq!(open.resolved.as_deref(), Some("resolution-revision"));
        }

        // A retry must not replace the recorded revision with a new working
        // copy tip, regardless of which write failed in the previous attempt.
        test.move_working_copy("moved-working-copy");
        let retry = Resolver::new(&vcs, &reloaded, &selected, dir.path())
            .with_record_writer(&writer)
            .finish();
        if cleared_after_error {
            assert!(
                retry
                    .expect_err("the cleared record was already final")
                    .to_string()
                    .contains("no resolution")
            );
        } else {
            retry.expect("retry converges");
        }

        assert_eq!(
            test.advanced(),
            vec!["resolution-revision".to_string()],
            "advance landed once for {operation:?} {point:?}"
        );
        let workspace = Workspace::from_branch(&stored.branch_name);
        assert_eq!(
            test.tip(&workspace).expect("tip").as_str(),
            "resolution-revision"
        );
        assert_eq!(
            test.sandbox_tip(&workspace).expect("sandbox tip").as_str(),
            "resolution-revision"
        );
        assert_eq!(
            test.synced(&workspace).expect("synced").as_str(),
            "resolution-revision"
        );
        let finished = current(
            metadata_store::load_sandbox_at(dir.path(), "demo")
                .expect("load")
                .expect("present"),
        );
        assert!(finished.resolution.is_none());
    }
}

#[tokio::test]
async fn finish_refuses_when_the_shared_tip_moved_after_begin() {
    let dir = TempDir::new().expect("tempdir");
    let selected = selected();
    let test = Arc::new(
        TestVcs::new()
            .with_tip("branch-tip")
            .with_sandbox_tip("sandbox-tip")
            .with_synced("synced-revision")
            .with_conflicts_for("resolution-revision", &["file.txt"]),
    );
    let vcs: Arc<dyn Vcs> = test.clone();
    let stored = stored();
    let resolver = Resolver::new(&vcs, &stored, &selected, dir.path());
    resolver.begin().await.expect("begin");
    test.move_tip("moved");
    test.clear_conflicts("resolution-revision");

    let error = resolver.finish().expect_err("the tip moved");
    assert!(error.to_string().contains("shared branch moved"), "{error}");
    assert!(error.to_string().contains("abandon"), "{error}");
    assert!(error.to_string().contains("begin"), "{error}");
    assert!(
        test.advanced().is_empty(),
        "nothing is written over the newer tip"
    );
}

#[tokio::test]
async fn finish_reports_a_path_the_resolution_dropped() {
    let dir = TempDir::new().expect("tempdir");
    let selected = selected();
    let test = Arc::new(
        TestVcs::new()
            .with_tip("branch-tip")
            .with_sandbox_tip("sandbox-tip")
            .with_synced("synced-revision")
            .with_conflicts_for("resolution-revision", &["file.txt"])
            .with_tree("resolution-revision", "resolved-tree")
            .with_tree("branch-tip", "theirs-tree")
            .with_tree("sandbox-tip", "ours-tree")
            .with_observed_tree("ours-tree")
            .with_deleted("ours-tree", "resolved-tree", "ours-only.txt")
            .with_changed("ours-tree", "resolved-tree", "ours-edited.txt"),
    );
    let vcs: Arc<dyn Vcs> = test.clone();

    let record = stored();
    let resolver = Resolver::new(&vcs, &record, &selected, dir.path());
    resolver.begin().await.expect("begin");
    test.clear_conflicts("resolution-revision");
    let finished = resolver.finish().expect("finish");

    assert_eq!(
        finished.dropped_from_ours,
        vec![
            std::path::PathBuf::from("ours-edited.txt"),
            std::path::PathBuf::from("ours-only.txt"),
        ],
        "the report names what the resolution changed or lost"
    );
    assert!(
        finished.dropped_from_theirs.is_empty(),
        "the other side lost nothing"
    );
}

#[tokio::test]
async fn legacy_records_without_cas_facts_refuse_finish_and_abandon_before_writes() {
    for (conflict, theirs) in [("", "theirs"), ("conflict", ""), ("", "")] {
        let dir = TempDir::new().expect("tempdir");
        let selected = selected();
        let test = Arc::new(
            TestVcs::new()
                .with_tip("live-shared-tip")
                .with_sandbox_tip("saved-sandbox-tip"),
        );
        let vcs: Arc<dyn Vcs> = test.clone();
        let mut stored = stored();
        stored.resolution = Some(StoredResolution {
            phase: ResolutionPhase::Resolving,
            resolved: None,
            synced: "synced".to_string(),
            ours: "ours".to_string(),
            conflict: conflict.to_string(),
            theirs: theirs.to_string(),
        });
        metadata_store::store_sandbox_at(dir.path(), "demo", &stored).expect("store");
        let path = dir.path().join("demo.toml");
        let before = std::fs::read_to_string(&path).expect("record");

        let finish = Resolver::new(&vcs, &stored, &selected, dir.path())
            .finish()
            .expect_err("finish refuses incomplete CAS facts");
        let message = finish.to_string();
        if conflict.is_empty() {
            assert!(message.contains("conflict"), "{message}");
        }
        if theirs.is_empty() {
            assert!(message.contains("theirs"), "{message}");
        }
        assert!(message.contains("--discard-resolution"), "{message}");
        assert!(message.contains("--discard-work"), "{message}");
        assert!(message.contains("sandbox-reconcile begin"), "{message}");
        assert!(
            !message.contains("`sandbox-reconcile abandon`"),
            "{message}"
        );
        assert!(test.advanced().is_empty());
        assert!(test.sandbox_set().is_empty());
        assert!(test.synced_set().is_empty());
        assert_eq!(std::fs::read_to_string(&path).expect("record"), before);

        test.calls().clear();
        let abandon = Resolver::new(&vcs, &stored, &selected, dir.path())
            .abandon()
            .await
            .expect_err("abandon also refuses incomplete CAS facts");
        assert!(
            abandon.to_string().contains("litterbox restore"),
            "{abandon}"
        );
        assert!(
            !test
                .calls()
                .entries()
                .iter()
                .any(|call| call.starts_with("resolve-abandon:")),
            "abandon does not reset the working copy"
        );
        assert_eq!(std::fs::read_to_string(&path).expect("record"), before);
    }
}

#[tokio::test]
async fn abandon_clears_the_record() {
    let dir = TempDir::new().expect("tempdir");
    let selected = selected();
    let vcs = vcs_with("branch-tip", &[], "sandbox-tip", &["file.txt"]);
    let record = stored();
    let resolver = Resolver::new(&vcs, &record, &selected, dir.path());
    resolver.begin().await.expect("begin");
    resolver.abandon().await.expect("abandon");

    let reloaded = current(
        metadata_store::load_sandbox_at(dir.path(), "demo")
            .expect("load")
            .expect("present"),
    );
    assert!(reloaded.resolution.is_none());
    assert!(
        Resolver::new(&vcs, &reloaded, &selected, dir.path())
            .abandon()
            .await
            .is_err(),
        "abandon with nothing open fails"
    );
}
