use std::path::Path;

use tempfile::TempDir;

use super::JjVcs;
use crate::process::SystemRunner;
use crate::vcs::{Revision, Vcs, Workspace};

fn runner() -> SystemRunner {
    super::backend::system_runner()
}

fn git(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(args)
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?}");
}

fn repository() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    git(dir.path(), &["init", "-q"]);
    std::fs::write(dir.path().join("README.md"), "hello").expect("write");
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-qm", "init"]);
    dir
}

#[test]
fn the_local_clone_lock_has_a_budget() {
    let host = repository();
    let data = TempDir::new().expect("data");
    let vcs =
        JjVcs::open_at(data.path().join("clone"), host.path().to_path_buf()).expect("backend");
    let _held = vcs.lock.lock().expect("local lock");

    let error = match vcs.lock_with_budget(std::time::Duration::ZERO) {
        Ok(_) => panic!("the held local lock must contend"),
        Err(error) => error,
    };
    match error {
        crate::vcs::Error::Backend { operation, .. } => {
            assert_eq!(operation, "lock the jj clone")
        }
        other => panic!("unexpected lock error: {other:?}"),
    }
}

fn conflicted_vcs() -> (JjVcs, Revision, Revision, TempDir, TempDir) {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }
    let host = repository();
    let data = TempDir::new().expect("data");
    let root = data.path().join("clone");
    let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("backend");
    vcs.prepare("demo").expect("prepare");

    std::fs::write(root.join("file.txt"), numbered("base")).expect("write");
    jj(&root, &["describe", "-m", "base"]);
    let base = super::ops::commit_id(&runner(), &root, "@").expect("base id");
    jj(&root, &["new", &base, "-m", "theirs"]);
    std::fs::write(root.join("file.txt"), numbered("theirs")).expect("write");
    let theirs = super::ops::commit_id(&runner(), &root, "@").expect("theirs id");
    jj(&root, &["new", &base, "-m", "ours"]);
    std::fs::write(root.join("file.txt"), numbered("ours")).expect("write");
    let ours = super::ops::commit_id(&runner(), &root, "@").expect("ours id");
    jj(&root, &["new", &ours, &theirs, "-m", "merge"]);
    let merge = super::ops::commit_id(&runner(), &root, "@").expect("merge id");
    (vcs, Revision::new(merge), Revision::new(base), host, data)
}

fn root_commit(root: &Path, parent: &str, message: &str) -> String {
    jj(root, &["new", parent, "-m", message]);
    std::fs::write(root.join(format!("{message}.txt")), message).expect("write commit");
    super::ops::commit_id(&runner(), root, "@").expect("commit id")
}

struct ForbiddenRunner {
    inner: SystemRunner,
    calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl ForbiddenRunner {
    fn new(calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> Self {
        Self {
            inner: runner(),
            calls,
        }
    }
}

impl crate::process::CommandRunner for ForbiddenRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        env: Option<&std::collections::BTreeMap<String, String>>,
        cwd: Option<&Path>,
    ) -> Result<crate::process::CommandOutput, String> {
        let command = format!("{program} {}", args.join(" "));
        if program == "jj"
            && (matches!(
                args.first().map(String::as_str),
                Some("undo" | "revert" | "abandon")
            ) || matches!(
                args.get(0..2),
                Some([operation, command]) if operation == "op" && command == "restore"
            ))
        {
            return Err(format!("repository-wide command is forbidden: {command}"));
        }
        self.calls.lock().expect("command log").push(command);
        crate::process::CommandRunner::run(&self.inner, program, args, env, cwd)
    }
}

#[derive(Clone, Copy, Debug)]
enum BookmarkView {
    Control,
    Missing,
    Multiple,
    Failure,
}

struct BookmarkViewRunner {
    inner: SystemRunner,
    branch: String,
    view: BookmarkView,
}

impl crate::process::CommandRunner for BookmarkViewRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        env: Option<&std::collections::BTreeMap<String, String>>,
        cwd: Option<&Path>,
    ) -> Result<crate::process::CommandOutput, String> {
        if program == "jj" && args.get(3).is_some_and(|arg| arg == "bookmarks()") {
            if matches!(self.view, BookmarkView::Failure) {
                return Err("injected bookmark query failure".to_string());
            }
            let mut output =
                crate::process::CommandRunner::run(&self.inner, program, args, env, cwd)?;
            let owns = |line: &str| {
                line.split('\t')
                    .next()
                    .is_some_and(|names| names.split_whitespace().any(|name| name == self.branch))
            };
            let rows: Vec<String> = output
                .stdout_text()
                .lines()
                .filter(|line| !matches!(self.view, BookmarkView::Missing) || !owns(line))
                .map(str::to_string)
                .collect();
            let mut text = rows.join("\n");
            if matches!(self.view, BookmarkView::Multiple) {
                for row in output.stdout_text().lines().filter(|line| owns(line)) {
                    text.push('\n');
                    text.push_str(row);
                }
            }
            text.push('\n');
            output.stdout = text.into_bytes();
            return Ok(output);
        }
        crate::process::CommandRunner::run(&self.inner, program, args, env, cwd)
    }
}

struct FailingRunner {
    inner: SystemRunner,
    program: String,
    args: Vec<String>,
    message: String,
}

impl FailingRunner {
    fn new(program: &str, args: Vec<String>, message: &str) -> Self {
        Self {
            inner: runner(),
            program: program.to_string(),
            args,
            message: message.to_string(),
        }
    }
}

impl crate::process::CommandRunner for FailingRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        env: Option<&std::collections::BTreeMap<String, String>>,
        cwd: Option<&Path>,
    ) -> Result<crate::process::CommandOutput, String> {
        if program == self.program && args == self.args {
            return Ok(crate::process::CommandOutput {
                status: 1,
                stderr: self.message.as_bytes().to_vec(),
                ..crate::process::CommandOutput::default()
            });
        }
        crate::process::CommandRunner::run(&self.inner, program, args, env, cwd)
    }
}

struct RaceRunner {
    inner: SystemRunner,
    reference: String,
    external: String,
    fired: std::sync::atomic::AtomicBool,
}

impl RaceRunner {
    fn new(reference: String, external: String) -> Self {
        Self {
            inner: runner(),
            reference,
            external,
            fired: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl crate::process::CommandRunner for RaceRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        env: Option<&std::collections::BTreeMap<String, String>>,
        cwd: Option<&Path>,
    ) -> Result<crate::process::CommandOutput, String> {
        if program == "git"
            && args.len() >= 2
            && args[0] == "update-ref"
            && args[1] == self.reference
            && !self.fired.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let status = std::process::Command::new("git")
                .current_dir(cwd.ok_or_else(|| "the race needs a working directory".to_string())?)
                .args(["update-ref", &self.reference, &self.external])
                .status()
                .map_err(|error| error.to_string())?;
            if !status.success() {
                return Err("could not inject the external ref update".to_string());
            }
        }
        crate::process::CommandRunner::run(&self.inner, program, args, env, cwd)
    }
}

struct ImportFailureRunner {
    inner: SystemRunner,
    reference: String,
    updated: std::sync::atomic::AtomicBool,
    failed: std::sync::atomic::AtomicBool,
}

impl ImportFailureRunner {
    fn new(reference: String) -> Self {
        Self {
            inner: runner(),
            reference,
            updated: std::sync::atomic::AtomicBool::new(false),
            failed: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl crate::process::CommandRunner for ImportFailureRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        env: Option<&std::collections::BTreeMap<String, String>>,
        cwd: Option<&Path>,
    ) -> Result<crate::process::CommandOutput, String> {
        if program == "git"
            && args.len() >= 2
            && args[0] == "update-ref"
            && args[1] == self.reference
        {
            let output = crate::process::CommandRunner::run(&self.inner, program, args, env, cwd)?;
            if output.success() {
                self.updated
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            return Ok(output);
        }
        if program == "jj"
            && args == ["git", "import"]
            && self.updated.load(std::sync::atomic::Ordering::SeqCst)
            && !self.failed.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(crate::process::CommandOutput {
                status: 1,
                stderr: b"injected import failure".to_vec(),
                ..crate::process::CommandOutput::default()
            });
        }
        crate::process::CommandRunner::run(&self.inner, program, args, env, cwd)
    }
}

struct CountingRunner {
    inner: SystemRunner,
    validations: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl CountingRunner {
    fn new(validations: std::sync::Arc<std::sync::atomic::AtomicUsize>) -> Self {
        Self {
            inner: runner(),
            validations,
        }
    }
}

impl crate::process::CommandRunner for CountingRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        env: Option<&std::collections::BTreeMap<String, String>>,
        cwd: Option<&Path>,
    ) -> Result<crate::process::CommandOutput, String> {
        if program == "jj" && args.windows(2).any(|args| args == ["config", "list"]) {
            self.validations
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        crate::process::CommandRunner::run(&self.inner, program, args, env, cwd)
    }
}

#[test]
fn unchanged_config_open_skips_candidate_validation() {
    let host = repository();
    let data = TempDir::new().expect("data");
    let root = data.path().join("clone");
    let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf())
        .expect("backend")
        .with_config(Some("[ui]\ncolor = \"never\"\n".to_string()));
    vcs.prepare("demo").expect("prepare");
    let validations = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let vcs = vcs.with_runner(std::sync::Arc::new(CountingRunner::new(
        std::sync::Arc::clone(&validations),
    )));

    vcs.apply_config().expect("unchanged config");
    assert_eq!(validations.load(std::sync::atomic::Ordering::SeqCst), 0);

    let vcs = vcs.with_config(Some("[ui]\ncolor = \"always\"\n".to_string()));
    vcs.apply_config().expect("changed config");
    assert_eq!(validations.load(std::sync::atomic::Ordering::SeqCst), 1);
    vcs.apply_config().expect("unchanged replacement");
    assert_eq!(validations.load(std::sync::atomic::Ordering::SeqCst), 1);

    let vcs = vcs.with_config(None);
    vcs.apply_config().expect("clear config");
    assert_eq!(validations.load(std::sync::atomic::Ordering::SeqCst), 2);
    let path =
        super::ops::jj(&runner(), &vcs.root, &["config", "path", "--repo"]).expect("config path");
    assert_eq!(std::fs::read_to_string(path).expect("overlay"), "");
}

#[test]
fn concurrent_config_opens_validate_one_replacement() {
    let host = repository();
    let data = TempDir::new().expect("data");
    let root = data.path().join("clone");
    let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("backend");
    vcs.prepare("demo").expect("prepare");
    let validations = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let first = JjVcs::open_at(root.clone(), host.path().to_path_buf())
        .expect("first")
        .with_config(Some("[ui]\ncolor = \"always\"\n".to_string()))
        .with_runner(std::sync::Arc::new(CountingRunner::new(
            std::sync::Arc::clone(&validations),
        )));
    let second = JjVcs::open_at(root, host.path().to_path_buf())
        .expect("second")
        .with_config(Some("[ui]\ncolor = \"always\"\n".to_string()))
        .with_runner(std::sync::Arc::new(CountingRunner::new(
            std::sync::Arc::clone(&validations),
        )));

    std::thread::scope(|scope| {
        scope.spawn(|| first.apply_config().expect("first config"));
        scope.spawn(|| second.apply_config().expect("second config"));
    });
    assert_eq!(validations.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn restore_adds_one_forward_commit() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let root = data.path().join("clone");
    let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("backend");
    let workspace = vcs.prepare("demo").expect("prepare").workspace;
    let base = vcs.tip(&workspace).expect("base").as_str().to_string();

    jj(&root, &["new", &base, "-m", "one"]);
    std::fs::write(root.join("file.txt"), "one\n").expect("write");
    let one = super::ops::commit_id(&runner(), &root, "@").expect("one");
    vcs.set_tip(&workspace, &Revision::new(one.clone()))
        .expect("tip");
    jj(&root, &["new", &one, "-m", "two"]);
    std::fs::write(root.join("file.txt"), "two\n").expect("write");
    let two = super::ops::commit_id(&runner(), &root, "@").expect("two");
    vcs.set_tip(&workspace, &Revision::new(two.clone()))
        .expect("second tip");

    let restored = vcs
        .restore(&workspace, &Revision::new(one.clone()))
        .expect("restore");
    assert!(restored.created);
    assert_ne!(restored.revision.as_str(), one, "restore adds a revision");
    assert_eq!(
        super::ops::git(
            &runner(),
            &root,
            &["rev-parse", &format!("{}^", restored.revision.as_str())],
        )
        .expect("restore parent"),
        two,
        "the restore commit descends from the pre-restore tip"
    );
    let working = super::ops::commit_id(&runner(), &vcs.workspace("demo"), "@")
        .expect("working copy after restore");
    assert_eq!(
        super::ops::git(&runner(), &root, &["rev-parse", &format!("{working}^")])
            .expect("working copy parent"),
        restored.revision.as_str(),
        "the working copy is a child of the restore commit"
    );
    assert_eq!(vcs.tip(&workspace).expect("tip"), restored.revision);
    assert_eq!(
        vcs.sandbox_tip(&workspace).expect("sandbox tip"),
        restored.revision
    );
    assert_eq!(vcs.synced(&workspace).expect("synced"), restored.revision);
    let written = std::fs::read_to_string(vcs.workspace("demo").join("file.txt")).expect("read");
    assert_eq!(written, "one\n");
    assert!(
        vcs.conflicts(&restored.revision)
            .expect("conflicts")
            .is_empty(),
        "the restore commit is clean"
    );

    let bound = vcs.workspace("demo");
    std::fs::write(bound.join("pending.txt"), "pending\n").expect("pending file");
    std::fs::write(bound.join("file.txt"), "pending\n").expect("pending edit");
    let target_tree = vcs.tree(&Revision::new(one.clone())).expect("target tree");
    let again = vcs
        .restore(&workspace, &Revision::new(one))
        .expect("second restore");
    assert!(!again.created, "the tree already matches");
    assert_eq!(again.revision, restored.revision);
    assert!(!bound.join("pending.txt").exists());
    assert_eq!(
        std::fs::read_to_string(bound.join("file.txt")).expect("restored content"),
        "one\n"
    );
    let observed = vcs.observe(&workspace, &bound).expect("observed tree");
    assert_eq!(observed, target_tree);
    let working_tip = super::ops::commit_id(&runner(), &bound, "@").expect("working tip");
    assert_eq!(
        vcs.tree(&Revision::new(working_tip)).expect("working tree"),
        target_tree
    );
}

#[test]
fn restore_preflight_rejects_a_missing_workspace_without_moving_refs() {
    let host = repository();
    let data = TempDir::new().expect("data");
    let vcs =
        JjVcs::open_at(data.path().join("clone"), host.path().to_path_buf()).expect("backend");
    let workspace = vcs.prepare("demo").expect("prepare").workspace;
    let target = vcs.tip(&workspace).expect("target");
    let before = (
        vcs.tip(&workspace).expect("tip"),
        vcs.sandbox_tip(&workspace).expect("sandbox"),
        vcs.synced(&workspace).expect("synced"),
    );
    std::fs::remove_dir_all(vcs.workspace("demo")).expect("remove workspace");

    let error = vcs
        .restore_preflight(&workspace, &target)
        .expect_err("missing workspace");
    assert!(error.to_string().contains("absent"));
    let after = (
        vcs.tip(&workspace).expect("tip"),
        vcs.sandbox_tip(&workspace).expect("sandbox"),
        vcs.synced(&workspace).expect("synced"),
    );
    assert_eq!(after, before);
}

#[test]
fn restore_preflight_rejects_an_unknown_revision_without_moving_refs() {
    let host = repository();
    let data = TempDir::new().expect("data");
    let vcs =
        JjVcs::open_at(data.path().join("clone"), host.path().to_path_buf()).expect("backend");
    let workspace = vcs.prepare("demo").expect("prepare").workspace;
    let before = (
        vcs.tip(&workspace).expect("tip"),
        vcs.sandbox_tip(&workspace).expect("sandbox"),
        vcs.synced(&workspace).expect("synced"),
    );

    let error = vcs
        .restore_preflight(&workspace, &Revision::new("0".repeat(40)))
        .expect_err("unknown revision");
    assert!(
        matches!(error, crate::vcs::Error::Backend { .. }),
        "{error:?}"
    );
    let after = (
        vcs.tip(&workspace).expect("tip"),
        vcs.sandbox_tip(&workspace).expect("sandbox"),
        vcs.synced(&workspace).expect("synced"),
    );
    assert_eq!(after, before);
}

#[test]
fn restore_preflight_rejects_a_conflicted_tip_without_moving_refs() {
    let (vcs, merge, base, _host, _data) = conflicted_vcs();
    let workspace = Workspace::from_branch("litterbox/demo");
    vcs.set_tip(&workspace, &merge).expect("conflicted tip");
    let before = (
        vcs.tip(&workspace).expect("tip"),
        vcs.sandbox_tip(&workspace).expect("sandbox"),
        vcs.synced(&workspace).expect("synced"),
    );

    let error = vcs
        .restore_preflight(&workspace, &base)
        .expect_err("conflicted tip");
    assert!(error.to_string().contains("conflicted"));
    let after = (
        vcs.tip(&workspace).expect("tip"),
        vcs.sandbox_tip(&workspace).expect("sandbox"),
        vcs.synced(&workspace).expect("synced"),
    );
    assert_eq!(after, before);
}

#[test]
fn restore_preflight_leaves_dirty_work_to_the_orchestrator() {
    let host = repository();
    let data = TempDir::new().expect("data");
    let vcs =
        JjVcs::open_at(data.path().join("clone"), host.path().to_path_buf()).expect("backend");
    let workspace = vcs.prepare("demo").expect("prepare").workspace;
    let target = vcs.tip(&workspace).expect("target");
    let pending = vcs.workspace("demo").join("pending.txt");
    std::fs::write(&pending, "pending").expect("dirty workspace");

    vcs.restore_preflight(&workspace, &target)
        .expect("dirty work is the orchestrator's decision");
    assert_eq!(
        std::fs::read_to_string(pending).expect("pending"),
        "pending"
    );
}

#[test]
fn bookmark_desync_refuses_before_compare_and_swap() {
    for view in [
        BookmarkView::Control,
        BookmarkView::Missing,
        BookmarkView::Multiple,
        BookmarkView::Failure,
    ] {
        let host = repository();
        let data = TempDir::new().expect("data");
        let root = data.path().join("clone");
        let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("backend");
        let workspace = vcs.prepare("demo").expect("prepare").workspace;
        let expected = vcs.tip(&workspace).expect("expected");
        let candidate = root_commit(&root, expected.as_str(), "candidate");
        assert_eq!(
            vcs.tip(&workspace).expect("fixture ref"),
            expected,
            "building a candidate does not move the shared ref"
        );
        let branch = workspace.branch().as_str().to_string();
        let vcs = vcs.with_runner(std::sync::Arc::new(BookmarkViewRunner {
            inner: runner(),
            branch,
            view,
        }));

        let result = vcs.advance(&workspace, &Revision::new(candidate.clone()), &expected);
        if matches!(view, BookmarkView::Control) {
            result.expect("a consistent view publishes");
            assert_eq!(
                vcs.tip(&workspace).expect("published"),
                Revision::new(candidate)
            );
        } else {
            result.expect_err("a desynchronised view fails closed");
            assert_eq!(
                vcs.tip(&workspace).expect("unchanged Git ref"),
                expected,
                "the failed check happens before CAS: {view:?}"
            );
        }
    }
}

#[test]
fn advance_returns_raced_when_the_shared_ref_moves() {
    let host = repository();
    let data = TempDir::new().expect("data");
    let root = data.path().join("clone");
    let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("backend");
    let workspace = vcs.prepare("demo").expect("prepare").workspace;
    let expected = vcs.tip(&workspace).expect("expected");
    let candidate = root_commit(&root, expected.as_str(), "candidate");
    let external = root_commit(&root, expected.as_str(), "external");
    let sandbox = vcs.sandbox_tip(&workspace).expect("sandbox");
    let synced = vcs.synced(&workspace).expect("synced");
    let reference = format!("refs/heads/{}", workspace.branch().as_str());
    let vcs = vcs.with_runner(std::sync::Arc::new(RaceRunner::new(
        reference,
        external.clone(),
    )));

    let error = vcs
        .advance(&workspace, &Revision::new(candidate), &expected)
        .expect_err("stale expected ref");
    assert!(matches!(error, crate::vcs::Error::Raced));
    assert_eq!(
        vcs.tip(&workspace).expect("shared"),
        Revision::new(external)
    );
    assert_eq!(vcs.sandbox_tip(&workspace).expect("sandbox"), sandbox);
    assert_eq!(vcs.synced(&workspace).expect("synced"), synced);
}

#[test]
fn finish_returns_raced_and_keeps_staging_when_the_shared_ref_moves() {
    let host = repository();
    let data = TempDir::new().expect("data");
    let root = data.path().join("clone");
    let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("backend");
    let workspace = vcs.prepare("demo").expect("prepare").workspace;
    let staged = vcs.stage(&workspace).expect("stage");
    let expected = vcs.tip(&workspace).expect("expected");
    let external = root_commit(&root, expected.as_str(), "external");
    let sandbox = vcs.sandbox_tip(&workspace).expect("sandbox");
    let synced = vcs.synced(&workspace).expect("synced");
    let reference = format!("refs/heads/{}", workspace.branch().as_str());
    let vcs = vcs.with_runner(std::sync::Arc::new(RaceRunner::new(
        reference,
        external.clone(),
    )));

    let error = vcs.finish(&workspace).expect_err("stale expected ref");
    assert!(matches!(error, crate::vcs::Error::Raced));
    assert_eq!(
        vcs.tip(&workspace).expect("shared"),
        Revision::new(external)
    );
    assert_eq!(vcs.sandbox_tip(&workspace).expect("sandbox"), sandbox);
    assert_eq!(vcs.synced(&workspace).expect("synced"), synced);
    assert!(staged.path.is_dir(), "staging remains for inspection");
    assert!(
        super::ops::workspaces(&runner(), &vcs.root)
            .expect("workspaces")
            .contains(&super::workspaces::staging_name("demo"))
    );
}

#[test]
fn restore_returns_raced_without_moving_bookkeeping_refs() {
    let host = repository();
    let data = TempDir::new().expect("data");
    let root = data.path().join("clone");
    let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("backend");
    let workspace = vcs.prepare("demo").expect("prepare").workspace;
    let expected = vcs.tip(&workspace).expect("expected");
    let target = root_commit(&root, expected.as_str(), "target");
    let external = root_commit(&root, expected.as_str(), "external");
    let sandbox = vcs.sandbox_tip(&workspace).expect("sandbox");
    let synced = vcs.synced(&workspace).expect("synced");
    let reference = format!("refs/heads/{}", workspace.branch().as_str());
    let vcs = vcs.with_runner(std::sync::Arc::new(RaceRunner::new(
        reference,
        external.clone(),
    )));

    let error = vcs
        .restore(&workspace, &Revision::new(target))
        .expect_err("stale expected ref");
    assert!(matches!(error, crate::vcs::Error::Raced));
    assert_eq!(
        vcs.tip(&workspace).expect("shared"),
        Revision::new(external)
    );
    assert_eq!(vcs.sandbox_tip(&workspace).expect("sandbox"), sandbox);
    assert_eq!(vcs.synced(&workspace).expect("synced"), synced);
}

#[test]
fn failed_import_is_retried_by_ensure_refs() {
    let host = repository();
    let data = TempDir::new().expect("data");
    let root = data.path().join("clone");
    let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("backend");
    let workspace = vcs.prepare("demo").expect("prepare").workspace;
    let expected = vcs.tip(&workspace).expect("expected");
    let candidate = root_commit(&root, expected.as_str(), "candidate");
    let reference = format!("refs/heads/{}", workspace.branch().as_str());
    let vcs = vcs.with_runner(std::sync::Arc::new(ImportFailureRunner::new(
        reference.clone(),
    )));

    let error = vcs
        .advance(&workspace, &Revision::new(candidate.clone()), &expected)
        .expect_err("import failure");
    assert!(error.to_string().contains("retry"));
    assert_eq!(
        vcs.tip(&workspace).expect("Git publish landed"),
        Revision::new(candidate.clone())
    );
    vcs.ensure_refs(&workspace).expect("reconcile import");
    let bookmark = super::ops::commit_id(
        &runner(),
        &vcs.root,
        &format!("bookmarks({})", workspace.branch().as_str()),
    )
    .expect("recovered bookmark");
    assert_eq!(bookmark, candidate);
}

#[test]
fn reopen_reconciles_and_retries_a_partial_publish() {
    let host = repository();
    let data = TempDir::new().expect("data");
    let root = data.path().join("clone");
    let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("backend");
    let workspace = vcs.prepare("demo").expect("prepare").workspace;
    let expected = vcs.tip(&workspace).expect("expected");
    let candidate = root_commit(&root, expected.as_str(), "candidate");
    let reference = format!("refs/heads/{}", workspace.branch().as_str());
    git(&root, &["update-ref", &reference, &candidate]);

    let reopened = JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("reopen");
    let bookmark = super::ops::commit_id(
        &runner(),
        &root,
        &format!("bookmarks({})", workspace.branch().as_str()),
    )
    .expect("reconciled bookmark");
    assert_eq!(bookmark, candidate);
    reopened
        .advance(&workspace, &Revision::new(candidate.clone()), &expected)
        .expect("an already landed publish is idempotent");
    assert_eq!(
        reopened.tip(&workspace).expect("shared"),
        Revision::new(candidate)
    );
}

#[test]
fn restore_leaves_the_other_sandbox_untouched() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let root = data.path().join("clone");
    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf())
        .expect("backend")
        .with_runner(std::sync::Arc::new(ForbiddenRunner::new(calls.clone())));
    let demo = vcs.prepare("demo").expect("demo").workspace;
    let other = vcs.prepare("other").expect("other").workspace;

    let demo_path = vcs.workspace("demo");
    jj(&demo_path, &["describe", "-m", "target"]);
    std::fs::write(demo_path.join("file.txt"), "target\n").expect("target content");
    let target = super::ops::commit_id(&runner(), &demo_path, "@").expect("target");
    jj(&demo_path, &["new", "-m", "current"]);
    std::fs::write(demo_path.join("file.txt"), "current\n").expect("current content");
    let current = super::ops::commit_id(&runner(), &demo_path, "@").expect("current");
    vcs.set_tip(&demo, &Revision::new(current.clone()))
        .expect("demo tip");
    vcs.set_sandbox_tip(&demo, &Revision::new(current))
        .expect("demo saved");

    let other_path = vcs.workspace("other");
    std::fs::write(other_path.join("other.txt"), "other\n").expect("other content");
    jj(&other_path, &["describe", "-m", "other"]);
    let other_commit = super::ops::commit_id(&runner(), &other_path, "@").expect("other");
    vcs.set_tip(&other, &Revision::new(other_commit.clone()))
        .expect("other tip");
    vcs.set_sandbox_tip(&other, &Revision::new(other_commit))
        .expect("other saved");
    let before = (
        vcs.tip(&other).expect("other shared"),
        vcs.sandbox_tip(&other).expect("other sandbox"),
        vcs.synced(&other).expect("other synced"),
        super::ops::commit_id(&runner(), &other_path, "@").expect("other working"),
    );
    let other_operation = operation_id(&root);
    calls.lock().expect("command log").clear();

    vcs.restore(&demo, &Revision::new(target))
        .expect("restore only demo");

    let after = (
        vcs.tip(&other).expect("other shared"),
        vcs.sandbox_tip(&other).expect("other sandbox"),
        vcs.synced(&other).expect("other synced"),
        super::ops::commit_id(&runner(), &other_path, "@").expect("other working"),
    );
    assert_eq!(after, before);
    assert_eq!(
        std::fs::read_to_string(other_path.join("other.txt")).expect("other bytes"),
        "other\n"
    );
    let operations = super::ops::jj(
        &runner(),
        &root,
        &["op", "log", "--no-graph", "-T", "self.id() ++ \"\\n\""],
    )
    .expect("operation log");
    let other_operation = other_operation
        .split_whitespace()
        .last()
        .expect("operation id");
    assert!(
        operations
            .lines()
            .filter_map(|line| line.split_whitespace().last())
            .any(|operation| operation == other_operation),
        "the prior operation remains in the log"
    );
    assert!(!calls.lock().expect("command log").is_empty());
}

#[test]
fn history_is_scoped_to_the_sandbox_bookmark() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let root = data.path().join("clone");
    let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("backend");
    let demo = vcs.prepare("demo").expect("demo").workspace;
    let other = vcs.prepare("other").expect("other").workspace;
    let base = vcs.tip(&demo).expect("base").as_str().to_string();

    jj(&root, &["new", &base, "-m", "one"]);
    let one = super::ops::commit_id(&runner(), &root, "@").expect("one");
    jj(&root, &["new", &one, "-m", "two"]);
    let two = super::ops::commit_id(&runner(), &root, "@").expect("two");
    vcs.set_tip(&demo, &Revision::new(one.clone()))
        .expect("one");
    vcs.set_tip(&demo, &Revision::new(two.clone()))
        .expect("two");

    jj(&root, &["new", &base, "-m", "other"]);
    let other_commit = super::ops::commit_id(&runner(), &root, "@").expect("other");
    vcs.set_tip(&other, &Revision::new(other_commit.clone()))
        .expect("other");

    let before = super::ops::jj(
        &runner(),
        &root,
        &[
            "--ignore-working-copy",
            "op",
            "log",
            "--limit",
            "1",
            "-T",
            "self.id()",
        ],
    )
    .expect("op log");
    let steps = vcs.history(&demo).expect("history");
    let after = super::ops::jj(
        &runner(),
        &root,
        &[
            "--ignore-working-copy",
            "op",
            "log",
            "--limit",
            "1",
            "-T",
            "self.id()",
        ],
    )
    .expect("op log");

    assert_eq!(before, after, "history writes no operation");
    assert_eq!(steps[0].revision.as_str(), two, "{steps:?}");
    assert!(
        steps.iter().any(|step| step.revision.as_str() == one),
        "{steps:?}"
    );
    assert!(
        steps
            .iter()
            .all(|step| step.revision.as_str() != other_commit),
        "another bookmark's commit is not a demo step: {steps:?}"
    );
}

#[test]
fn the_config_string_is_applied_to_the_clone() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let root = data.path().join("clone");
    let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf())
        .expect("backend")
        .with_config(Some("[ui]\ncolor = \"never\"\n".to_string()));
    vcs.prepare("demo").expect("prepare");

    let value = super::ops::jj(&runner(), &root, &["config", "get", "ui.color"]).expect("config");
    assert!(value.contains("never"), "{value}");
}

#[test]
fn an_invalid_config_is_refused_when_the_clone_is_prepared() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let vcs = JjVcs::open_at(data.path().join("clone"), host.path().to_path_buf())
        .expect("backend")
        .with_config(Some("not toml".to_string()));
    let error = vcs.prepare("demo").expect_err("invalid config");
    assert!(error.to_string().contains("config"), "{error}");
}

fn numbered(label: &str) -> String {
    let mut text = String::new();
    for index in 1..=24 {
        if index == 1 || index == 20 {
            text.push_str(&format!("{label} {index}\n"));
        } else {
            text.push_str(&format!("filler {index}\n"));
        }
    }
    text
}

fn jj(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("jj")
        .current_dir(dir)
        .args(args)
        .status()
        .expect("jj runs");
    assert!(status.success(), "jj {args:?}");
}

fn operation_id(root: &Path) -> String {
    super::ops::jj(
        &runner(),
        root,
        &[
            "--ignore-working-copy",
            "op",
            "log",
            "--limit",
            "1",
            "-T",
            "self.id()",
        ],
    )
    .expect("operation id")
}

#[test]
fn resolve_begin_writes_a_conflicted_merge() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let root = data.path().join("clone");
    let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("backend");
    let prepared = vcs.prepare("demo").expect("prepare");
    let workspace = prepared.workspace.clone();

    std::fs::write(root.join("file.txt"), numbered("base")).expect("write");
    jj(&root, &["describe", "-m", "base"]);
    let base = super::ops::commit_id(&runner(), &root, "@").expect("base id");

    jj(&root, &["new", &base, "-m", "ours"]);
    std::fs::write(root.join("file.txt"), numbered("ours")).expect("write");
    let ours = super::ops::commit_id(&runner(), &root, "@").expect("ours id");

    jj(&root, &["new", &base, "-m", "theirs"]);
    std::fs::write(root.join("file.txt"), numbered("theirs")).expect("write");
    let theirs = super::ops::commit_id(&runner(), &root, "@").expect("theirs id");

    vcs.set_synced(&workspace, &Revision::new(base))
        .expect("synced");
    vcs.set_sandbox_tip(&workspace, &Revision::new(ours.clone()))
        .expect("sandbox tip");
    vcs.set_tip(&workspace, &Revision::new(theirs))
        .expect("branch tip");

    let begun = vcs.resolve_begin(&workspace).expect("begin");
    let revision = begun.revision;
    let conflicts = vcs.conflicts(&revision).expect("conflicts");
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(conflicts[0].path, Path::new("file.txt"));
    assert_eq!(conflicts[0].sides, 2);
    assert_eq!(
        vcs.working_copy_tip(&workspace).expect("working copy tip"),
        revision,
        "the working copy holds the conflict"
    );
    assert_eq!(
        vcs.sandbox_tip(&workspace).expect("sandbox tip"),
        Revision::new(ours.clone()),
        "the saved baseline is not rewritten by the resolution"
    );

    let restored = vcs
        .resolve_abandon(&workspace, &Revision::new(ours.clone()))
        .expect("abandon");
    assert!(
        vcs.conflicts(&restored).expect("conflicts").is_empty(),
        "the restored revision carries no conflict"
    );
    assert_eq!(
        vcs.working_copy_tip(&workspace).expect("working copy tip"),
        restored,
        "the working copy is back on the sandbox side"
    );
    assert_eq!(
        vcs.sandbox_tip(&workspace).expect("sandbox tip"),
        Revision::new(ours),
        "abandon restores the saved baseline"
    );

    vcs.set_tip(&workspace, &revision).expect("conflicted tip");
    let error = vcs
        .restore(&workspace, &restored)
        .expect_err("a conflicted shared commit is refused");
    assert!(error.to_string().contains("conflicted"), "{error}");
}

#[test]
fn a_blob_reads_one_path_from_one_tree() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let vcs = JjVcs::open_at(data.path().join("clone"), host.path().to_path_buf())
        .expect("backend")
        .with_runner(std::sync::Arc::new(runner()));
    let prepared = vcs.prepare("demo").expect("prepare");
    let tree = vcs.tree(&prepared.base).expect("tree");

    let content = vcs
        .blob(&tree, Path::new("README.md"))
        .expect("blob")
        .expect("the file is in the tree");
    assert_eq!(content, b"hello");

    let absent = vcs.blob(&tree, Path::new("absent.txt")).expect("blob");
    assert!(absent.is_none(), "a path the tree does not hold is None");

    let output = TempDir::new().expect("output");
    vcs.materialise(&prepared.workspace, &prepared.base, output.path())
        .expect("streamed archive unpack");
    assert_eq!(
        std::fs::read_to_string(output.path().join("README.md")).expect("materialised file"),
        "hello"
    );
}

#[test]
fn conflicts_report_their_sides_and_regions() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let root = data.path().join("clone");
    let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("backend");
    vcs.prepare("demo").expect("prepare");

    std::fs::write(root.join("file.txt"), numbered("base")).expect("write");
    jj(&root, &["describe", "-m", "base"]);
    let base = super::ops::commit_id(&runner(), &root, "@").expect("base id");

    jj(&root, &["new", &base, "-m", "theirs"]);
    std::fs::write(root.join("file.txt"), numbered("theirs")).expect("write");
    let theirs = super::ops::commit_id(&runner(), &root, "@").expect("theirs id");

    jj(&root, &["new", &base, "-m", "ours"]);
    std::fs::write(root.join("file.txt"), numbered("ours")).expect("write");
    let ours = super::ops::commit_id(&runner(), &root, "@").expect("ours id");

    jj(&root, &["new", &ours, &theirs, "-m", "merge"]);
    let merge = super::ops::commit_id(&runner(), &root, "@").expect("merge id");

    let conflicts = vcs
        .conflicts(&Revision::new(merge.clone()))
        .expect("conflicts");
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(conflicts[0].path, Path::new("file.txt"));
    assert_eq!(conflicts[0].sides, 2, "both sides changed the file");
    assert_eq!(conflicts[0].hunks, 2, "each side rewrote two regions");
    assert!(conflicts[0].base, "the merge has a common ancestor");

    let sides = vcs
        .conflict_sides(&Revision::new(merge), Path::new("file.txt"), None)
        .expect("sides");
    let side = |tree: &crate::vcs::TreeId| {
        String::from_utf8(
            vcs.blob(tree, Path::new("file.txt"))
                .expect("blob")
                .expect("present"),
        )
        .expect("utf8")
    };
    assert!(
        side(&sides.ours).starts_with("ours 1"),
        "{}",
        side(&sides.ours)
    );
    assert!(side(&sides.theirs).starts_with("theirs 1"));
    assert!(side(sides.base.as_ref().expect("base")).starts_with("base 1"));

    let clean = vcs.conflicts(&Revision::new(ours)).expect("clean");
    assert!(clean.is_empty(), "an unconflicted revision reports nothing");
}

#[test]
fn conflicts_propagates_side_lookup_failure() {
    let (vcs, merge, _, _host, _data) = conflicted_vcs();
    let args = vec![
        "rev-parse".to_string(),
        format!("{}^1^{{tree}}", merge.as_str()),
    ];
    let vcs = vcs.with_runner(std::sync::Arc::new(FailingRunner::new(
        "git",
        args,
        "injected side lookup failure",
    )));

    let error = vcs.conflicts(&merge).expect_err("side failure");
    assert!(error.to_string().contains("injected side lookup failure"));
}

#[test]
fn conflicts_propagates_base_path_lookup_failure() {
    let (vcs, merge, base, _host, _data) = conflicted_vcs();
    let base_tree = vcs.tree(&base).expect("base tree");
    let args = vec![
        "show".to_string(),
        format!("{}:file.txt", base_tree.as_str()),
    ];
    let vcs = vcs.with_runner(std::sync::Arc::new(FailingRunner::new(
        "git",
        args,
        "injected base path failure",
    )));

    let error = vcs.conflicts(&merge).expect_err("base path failure");
    assert!(error.to_string().contains("injected base path failure"));
}

#[test]
fn observing_a_bound_workspace_does_not_snapshot_pending_edits() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let vcs =
        JjVcs::open_at(data.path().join("clone"), host.path().to_path_buf()).expect("backend");
    let prepared = vcs.prepare("demo").expect("prepare");
    let workspace = prepared.workspace.clone();
    let base_tree = vcs.tree(&prepared.base).expect("base tree");
    let saved = vcs.sandbox_tip(&workspace).expect("saved");

    std::fs::write(vcs.workspace("demo").join("pending.txt"), "pending\n").expect("write");
    let observed = vcs
        .observe(&workspace, &vcs.workspace("demo"))
        .expect("observe");

    assert_ne!(observed, base_tree, "the pending edit is visible");
    assert_eq!(
        vcs.sandbox_tip(&workspace).expect("saved"),
        saved,
        "the observation did not snapshot the edit"
    );
    assert!(
        vcs.workspace("demo").join("pending.txt").exists(),
        "the edit is still in the workspace"
    );
}

#[test]
fn ensure_refs_migrates_the_saved_ref_from_the_working_copy() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let root = data.path().join("clone");
    let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("backend");
    let workspace = vcs.prepare("demo").expect("prepare").workspace;
    let saved_ref = super::refs::sandbox_ref("demo");
    let working = vcs.working_copy_tip(&workspace).expect("working copy");
    super::ops::git(&runner(), &root, &["update-ref", "-d", &saved_ref])
        .expect("delete the saved ref");

    vcs.ensure_refs(&workspace).expect("migrate");

    assert_eq!(vcs.sandbox_tip(&workspace).expect("saved"), working);
}

#[test]
fn the_previous_saved_ref_layout_migrates_to_workspaces() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let root = data.path().join("clone");
    let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("backend");
    let workspace = vcs.prepare("demo").expect("prepare").workspace;
    let saved = vcs.sandbox_tip(&workspace).expect("saved");
    let current = super::refs::sandbox_ref("demo");
    let legacy = super::refs::legacy_sandbox_ref("demo");
    super::ops::git(&runner(), &root, &["update-ref", &legacy, saved.as_str()])
        .expect("write the legacy ref");
    super::ops::git(&runner(), &root, &["update-ref", "-d", &current])
        .expect("remove the current ref");

    assert_eq!(vcs.sandbox_tip(&workspace).expect("migrate"), saved);
    assert_eq!(
        super::ops::git(&runner(), &root, &["rev-parse", &current]).expect("current ref"),
        saved.as_str()
    );
    assert!(
        super::ops::git(&runner(), &root, &["rev-parse", &legacy]).is_err(),
        "the legacy ref is removed"
    );
}

#[test]
fn raw_paths_preserve_exotic_bytes() {
    let paths = super::tree::raw_paths(b"a\tb.txt\0c\n.txt\0");
    assert_eq!(paths.len(), 2);
    assert_eq!(paths[0], Path::new("a\tb.txt"));
    assert_eq!(paths[1], Path::new("c\n.txt"));
}

#[test]
fn a_tracked_ignored_file_keeps_a_bound_workspace_clean() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    std::fs::write(host.path().join(".gitignore"), "ignored.txt\n").expect("write");
    std::fs::write(host.path().join("ignored.txt"), "tracked\n").expect("write");
    git(host.path(), &["add", "-f", "ignored.txt", ".gitignore"]);
    git(host.path(), &["commit", "-qm", "ignored"]);

    let data = TempDir::new().expect("data");
    let vcs =
        JjVcs::open_at(data.path().join("clone"), host.path().to_path_buf()).expect("backend");
    let prepared = vcs.prepare("demo").expect("prepare");
    let workspace = prepared.workspace.clone();
    let base_tree = vcs.tree(&prepared.base).expect("base tree");

    let observed = vcs
        .observe(&workspace, &vcs.workspace("demo"))
        .expect("observe");

    assert_eq!(
        observed, base_tree,
        "a tracked path matched by .gitignore stays in the tree"
    );

    let operation = operation_id(&vcs.root);
    let unchanged = vcs
        .snapshot(&workspace, &vcs.workspace("demo"), "identical")
        .expect("bound unchanged snapshot");
    assert_eq!(unchanged, prepared.base);
    assert_eq!(vcs.sandbox_tip(&workspace).expect("saved"), prepared.base);
    assert_eq!(operation_id(&vcs.root), operation);
}

#[test]
fn copying_replaces_destination_symlinks_without_following_them() {
    let from = TempDir::new().expect("from");
    let to = TempDir::new().expect("to");
    let outside = TempDir::new().expect("outside");
    std::fs::create_dir_all(from.path().join("sub")).expect("from sub");
    std::fs::write(from.path().join("file.txt"), "new").expect("from file");
    std::fs::write(from.path().join("sub").join("file.txt"), "nested").expect("from nested");
    std::fs::write(outside.path().join("host.txt"), "outside").expect("outside host");
    std::os::unix::fs::symlink(outside.path().join("host.txt"), to.path().join("file.txt"))
        .expect("file link");
    std::os::unix::fs::symlink(outside.path(), to.path().join("sub")).expect("dir link");

    super::tree::copy_tree(from.path(), to.path()).expect("copy");

    assert_eq!(
        std::fs::read_to_string(outside.path().join("host.txt")).expect("host"),
        "outside",
        "the link target was not written through"
    );
    assert_eq!(
        std::fs::read_to_string(to.path().join("file.txt")).expect("file"),
        "new"
    );
    assert!(
        !std::fs::symlink_metadata(to.path().join("file.txt"))
            .expect("metadata")
            .file_type()
            .is_symlink(),
        "the destination link was replaced"
    );
    assert_eq!(
        std::fs::read_to_string(outside.path().join("host.txt")).expect("outside"),
        "outside",
        "a linked destination parent did not redirect the copy"
    );
    assert!(
        !outside.path().join("file.txt").exists(),
        "the copy did not escape through the linked parent"
    );
    assert!(
        !std::fs::symlink_metadata(to.path().join("sub"))
            .expect("metadata")
            .file_type()
            .is_symlink(),
        "the parent link was replaced with a directory"
    );
    assert_eq!(
        std::fs::read_to_string(to.path().join("sub").join("file.txt")).expect("nested"),
        "nested"
    );
}

#[test]
fn a_missing_workspace_is_restored_at_the_saved_revision() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let vcs =
        JjVcs::open_at(data.path().join("clone"), host.path().to_path_buf()).expect("backend");
    let prepared = vcs.prepare("demo").expect("prepare");
    let workspace = prepared.workspace.clone();
    let base = vcs.tip(&workspace).expect("base");

    std::fs::remove_dir_all(vcs.workspace("demo")).expect("remove");
    assert!(!vcs.workspace("demo").is_dir());

    vcs.restore_workspace(&workspace, &base)
        .expect("restore the workspace");

    assert!(vcs.workspace("demo").is_dir(), "the directory is back");
    assert_eq!(vcs.sandbox_tip(&workspace).expect("saved"), base);
    let working = vcs.working_copy_tip(&workspace).expect("working copy");
    assert_eq!(
        vcs.tree(&working).expect("working tree"),
        vcs.tree(&base).expect("base tree")
    );
}

#[test]
fn an_add_add_conflict_reports_no_base() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let root = data.path().join("clone");
    let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("backend");
    vcs.prepare("demo").expect("prepare");

    jj(&root, &["describe", "-m", "base"]);
    let base = super::ops::commit_id(&runner(), &root, "@").expect("base id");

    jj(&root, &["new", &base, "-m", "ours"]);
    std::fs::write(root.join("added.txt"), "ours\n").expect("write");
    let ours = super::ops::commit_id(&runner(), &root, "@").expect("ours id");

    jj(&root, &["new", &base, "-m", "theirs"]);
    std::fs::write(root.join("added.txt"), "theirs\n").expect("write");
    let theirs = super::ops::commit_id(&runner(), &root, "@").expect("theirs id");

    jj(&root, &["new", &ours, &theirs, "-m", "merge"]);
    let merge = super::ops::commit_id(&runner(), &root, "@").expect("merge id");

    let conflicts = vcs
        .conflicts(&Revision::new(merge.clone()))
        .expect("conflicts");
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(conflicts[0].path, Path::new("added.txt"));
    assert!(
        !conflicts[0].base,
        "the common ancestor holds no version of the path"
    );

    let sides = vcs
        .conflict_sides(&Revision::new(merge), Path::new("added.txt"), None)
        .expect("sides");
    assert!(sides.base.is_none(), "an add/add has no base side");
}

#[test]
fn prepare_rolls_back_every_partial_creation_step() {
    for step in ["workspace-add", "write-synced", "write-sandbox"] {
        let host = repository();
        let data = TempDir::new().expect("data");
        let root = data.path().join("clone");
        let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("backend");
        let base =
            super::ops::git(&runner(), host.path(), &["rev-parse", "HEAD"]).expect("host head");
        let workspace = vcs.workspace("demo");
        let (program, args) = match step {
            "workspace-add" => (
                "jj",
                vec![
                    "workspace".to_string(),
                    "add".to_string(),
                    "--name".to_string(),
                    "demo".to_string(),
                    "-r".to_string(),
                    base.clone(),
                    workspace.display().to_string(),
                ],
            ),
            "write-synced" => (
                "git",
                vec![
                    "update-ref".to_string(),
                    super::refs::synced_ref("demo"),
                    base.clone(),
                ],
            ),
            _ => (
                "git",
                vec![
                    "update-ref".to_string(),
                    super::refs::sandbox_ref("demo"),
                    base.clone(),
                ],
            ),
        };
        let vcs = vcs.with_runner(std::sync::Arc::new(FailingRunner::new(
            program,
            args,
            &format!("injected {step} failure"),
        )));

        vcs.prepare("demo").expect_err("injected prepare failure");
        assert!(!workspace.exists(), "{step}: workspace directory removed");
        assert!(
            !super::ops::workspaces(&runner(), &root)
                .expect("workspace list")
                .iter()
                .any(|name| name == "demo"),
            "{step}: workspace registration removed"
        );
        for reference in [
            format!("refs/heads/{}", super::refs::branch_name("demo")),
            super::refs::synced_ref("demo"),
            super::refs::sandbox_ref("demo"),
        ] {
            assert!(
                super::ops::git(&runner(), &root, &["rev-parse", "--verify", &reference]).is_err(),
                "{step}: {reference} removed"
            );
        }
    }
}

#[test]
fn a_sandbox_prepares_snapshots_and_advances() {
    // jj needs an identity to snapshot the working copy.
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let vcs =
        JjVcs::open_at(data.path().join("clone"), host.path().to_path_buf()).expect("backend");

    let prepared = vcs.prepare("demo").expect("prepare");
    let workspace = prepared.workspace.clone();
    assert_eq!(vcs.tip(&workspace).expect("tip"), prepared.base);
    assert_eq!(vcs.synced(&workspace).expect("synced"), prepared.base);
    assert_eq!(vcs.tree(&prepared.base).expect("tree").as_str().len(), 40);
    assert_eq!(
        vcs.identity(&workspace).expect("identity"),
        vcs.tree(&prepared.base).expect("tree")
    );

    let staging = TempDir::new().expect("staging");
    std::fs::write(staging.path().join("README.md"), "hello").expect("write");
    std::fs::write(staging.path().join("new.txt"), "new").expect("write");
    let snapshot = vcs
        .snapshot(&workspace, staging.path(), "snap")
        .expect("snapshot");
    assert_ne!(snapshot, prepared.base);
    assert_eq!(vcs.sandbox_tip(&workspace).expect("sandbox tip"), snapshot);

    vcs.advance(&workspace, &snapshot, &prepared.base)
        .expect("advance");
    assert_eq!(vcs.tip(&workspace).expect("tip"), snapshot);
    vcs.set_synced(&workspace, &snapshot)
        .expect("record synced");
    assert_eq!(vcs.synced(&workspace).expect("synced"), snapshot);

    let error = vcs.prepare("demo").expect_err("duplicate workspace");
    match &error {
        crate::vcs::Error::WorkspaceExists { name, path } => {
            assert_eq!(name, "demo");
            assert_eq!(path, &vcs.workspace("demo"));
        }
        other => panic!("expected a path-bearing workspace error, got {other:?}"),
    }
    assert!(
        error
            .to_string()
            .contains(&vcs.workspace("demo").display().to_string()),
        "{error}"
    );
}

#[test]
fn a_snapshot_never_rewrites_the_published_revision() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let vcs =
        JjVcs::open_at(data.path().join("clone"), host.path().to_path_buf()).expect("backend");
    let prepared = vcs.prepare("demo").expect("prepare");
    let workspace = prepared.workspace.clone();

    let staging = TempDir::new().expect("staging");
    std::fs::write(staging.path().join("README.md"), "one").expect("write");
    let first = vcs
        .snapshot(&workspace, staging.path(), "one")
        .expect("snapshot");
    vcs.advance(&workspace, &first, &prepared.base)
        .expect("advance");
    vcs.set_synced(&workspace, &first).expect("synced");

    let operation = operation_id(&vcs.root);
    let unchanged = vcs
        .snapshot(&workspace, staging.path(), "an identical snapshot")
        .expect("unchanged snapshot");
    assert_eq!(unchanged, first);
    assert_eq!(vcs.sandbox_tip(&workspace).expect("saved"), first);
    assert_eq!(
        operation_id(&vcs.root),
        operation,
        "an identical tree writes no jj operation"
    );

    // An edit in the workspace is not the saved baseline, and reading the
    // baseline must not snapshot that edit into it.
    std::fs::write(vcs.workspace("demo").join("README.md"), "two").expect("write");
    assert_eq!(
        vcs.sandbox_tip(&workspace).expect("saved"),
        first,
        "reading the baseline does not snapshot the working copy"
    );
    let working = vcs.working_copy_tip(&workspace).expect("working");
    assert_ne!(working, first, "the edit is in the working copy");
    assert_ne!(
        vcs.tree(&working).expect("working tree"),
        vcs.tree(&first).expect("saved tree")
    );

    // The next snapshot publishes a descendant rather than rewriting the
    // revision the shared branch already points at.
    std::fs::write(staging.path().join("README.md"), "two").expect("write");
    let second = vcs
        .snapshot(&workspace, staging.path(), "two")
        .expect("second snapshot");
    assert_ne!(second, first);
    assert!(
        vcs.is_ancestor(&first, &second).expect("ancestry"),
        "the published revision survives the later snapshot"
    );
    let parent = super::ops::git(
        &runner(),
        &vcs.root,
        &["rev-parse", &format!("{}^1", second.as_str())],
    )
    .expect("second snapshot parent");
    assert_eq!(
        parent,
        first.as_str(),
        "the real edit builds directly on the last real snapshot"
    );
    assert_eq!(vcs.sandbox_tip(&workspace).expect("saved"), second);
}

#[test]
fn staging_matches_merge_tree_and_discards() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let vcs =
        JjVcs::open_at(data.path().join("clone"), host.path().to_path_buf()).expect("backend");
    let prepared = vcs.prepare("demo").expect("prepare");
    let workspace = prepared.workspace.clone();

    let staging = TempDir::new().expect("staging");
    std::fs::write(staging.path().join("README.md"), "hello").expect("write");
    std::fs::write(staging.path().join("file.txt"), "sandbox\n").expect("write");
    let sandbox = vcs
        .snapshot(&workspace, staging.path(), "sandbox")
        .expect("snapshot");

    super::ops::jj_ok(
        &runner(),
        &vcs.root,
        &["new", prepared.base.as_str(), "-m", "user"],
    )
    .expect("new");
    std::fs::write(vcs.root.join("file.txt"), "user\n").expect("write");
    super::ops::jj_ok(
        &runner(),
        &vcs.root,
        &["bookmark", "set", "litterbox/demo", "-r", "@"],
    )
    .expect("bookmark");
    let branch = vcs.tip(&workspace).expect("tip");
    assert_ne!(branch, prepared.base);
    assert_ne!(branch, sandbox);

    let report = vcs.report(&workspace).expect("report");
    assert_eq!(report.conflicts, vec![std::path::PathBuf::from("file.txt")]);
    assert!(report.worktree.is_none(), "nothing is staged yet");

    let staged = vcs.stage(&workspace).expect("stage");
    assert_eq!(staged.conflicts, vec![std::path::PathBuf::from("file.txt")]);
    assert!(staged.path.is_dir());

    let second = vcs.stage(&workspace).expect_err("a second stage refuses");
    match &second {
        crate::vcs::Error::WorkspaceExists { name, path } => {
            assert_eq!(name, "demo");
            assert_eq!(path, &staged.path);
        }
        other => panic!("expected a path-bearing workspace error, got {other:?}"),
    }
    assert!(
        second
            .to_string()
            .contains(&staged.path.display().to_string())
    );

    vcs.discard_stage(&workspace).expect("discard");
    assert!(!super::clone::reconcile(&vcs.root, "demo").exists());

    let removed = vcs.stage(&workspace).expect("stage again");
    std::fs::remove_dir_all(&removed.path).expect("remove the staging directory");
    let registrations = super::ops::workspaces(&runner(), &vcs.root).expect("workspaces");
    assert!(registrations.contains(&super::workspaces::staging_name("demo")));
    let recovered = vcs
        .stage(&workspace)
        .expect("a removed staging directory is forgotten before staging");
    assert!(recovered.path.is_dir());
    vcs.discard_stage(&workspace).expect("discard recovered");

    let orphan = super::clone::reconcile(&vcs.root, "demo");
    std::fs::create_dir_all(&orphan).expect("physical orphan");
    std::fs::write(orphan.join("orphan.txt"), "orphan").expect("orphan file");
    let staged = vcs
        .stage(&workspace)
        .expect("an unregistered staging directory is removed");
    assert!(!staged.path.join("orphan.txt").exists());
    vcs.discard_stage(&workspace).expect("discard final stage");
}

#[test]
fn prune_removes_staging_that_outlived_its_sandbox() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let vcs =
        JjVcs::open_at(data.path().join("clone"), host.path().to_path_buf()).expect("backend");
    let prepared = vcs.prepare("demo").expect("demo");
    let workspace = prepared.workspace.clone();
    vcs.prepare("other").expect("another live sandbox");

    let staging = TempDir::new().expect("snapshot staging");
    std::fs::write(staging.path().join("sandbox.txt"), "sandbox").expect("write");
    vcs.snapshot(&workspace, staging.path(), "sandbox")
        .expect("snapshot");
    super::ops::jj_ok(
        &runner(),
        &vcs.root,
        &["new", prepared.base.as_str(), "-m", "user"],
    )
    .expect("user commit");
    super::ops::jj_ok(
        &runner(),
        &vcs.root,
        &["bookmark", "set", "litterbox/demo", "-r", "@"],
    )
    .expect("user bookmark");
    let staged = vcs.stage(&workspace).expect("stage");

    vcs.delete_branch("demo").expect("delete the sandbox");
    assert!(staged.path.is_dir(), "deletion leaves staging for prune");
    vcs.prune().expect("prune outlived staging");

    assert!(!staged.path.exists());
    let registrations = super::ops::workspaces(&runner(), &vcs.root).expect("workspaces");
    assert!(!registrations.contains(&super::workspaces::staging_name("demo")));
    assert!(vcs.root.join(".jj").is_dir(), "the other sandbox remains");
    assert!(vcs.workspace("other").is_dir());
}

#[test]
fn a_sandbox_is_listed_exposed_deleted_and_pruned() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let vcs =
        JjVcs::open_at(data.path().join("clone"), host.path().to_path_buf()).expect("backend");
    vcs.prepare("demo").expect("prepare");

    assert_eq!(vcs.sandboxes().expect("list"), vec!["demo".to_string()]);
    assert!(vcs.expose("litterbox").expect("expose"));
    assert!(!vcs.expose("litterbox").expect("already present"));

    vcs.delete_branch("demo").expect("delete");
    assert!(vcs.sandboxes().expect("list").is_empty());
    assert!(
        vcs.delete_branch("demo").is_err(),
        "a gone sandbox is NotFound"
    );

    vcs.prune().expect("prune");
    assert!(!vcs.root.join(".jj").exists(), "the clone is released");
}

#[test]
fn expose_repoints_a_remote_left_by_the_other_tool() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let root = data.path().join("clone");
    let vcs = JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("backend");
    let stale = agentkit_common::data_dir("litterbox")
        .join("vcs")
        .join("git")
        .join("agentkit-test");
    git(
        host.path(),
        &["remote", "add", "litterbox", stale.to_str().expect("utf8")],
    );
    git(
        host.path(),
        &[
            "config",
            "--add",
            "remote.litterbox.fetch",
            "+refs/litterbox/workspaces/*:refs/remotes/litterbox/workspaces/*",
        ],
    );

    assert!(vcs.expose("litterbox").expect("repoint the remote"));

    let url =
        super::ops::git(&runner(), host.path(), &["remote", "get-url", "litterbox"]).expect("url");
    assert_eq!(
        Path::new(url.trim()),
        root,
        "the stale store URL is replaced"
    );
    let specs = super::ops::git(
        &runner(),
        host.path(),
        &["config", "--get-all", "remote.litterbox.fetch"],
    )
    .expect("specs");
    assert_eq!(
        specs.lines().collect::<Vec<_>>(),
        vec!["+refs/heads/*:refs/remotes/litterbox/*"],
        "the Git backend's workspaces refspec is dropped"
    );
}

#[test]
fn expose_refuses_a_remote_that_is_not_litterboxs() {
    unsafe {
        std::env::set_var("JJ_USER", "Test");
        std::env::set_var("JJ_EMAIL", "test@example.com");
    }

    let host = repository();
    let data = TempDir::new().expect("data");
    let vcs =
        JjVcs::open_at(data.path().join("clone"), host.path().to_path_buf()).expect("backend");
    let elsewhere = TempDir::new().expect("elsewhere");
    git(
        host.path(),
        &[
            "remote",
            "add",
            "litterbox",
            elsewhere.path().to_str().expect("utf8"),
        ],
    );

    let error = vcs
        .expose("litterbox")
        .expect_err("a user's remote is not ours");
    assert!(error.to_string().contains("cannot override"), "{error}");
}

#[cfg(unix)]
#[test]
fn copying_a_tree_replaces_a_symlinked_destination_directory() {
    let outside = TempDir::new().expect("outside");
    std::fs::create_dir_all(outside.path().join("nested")).expect("outside nested");
    std::fs::write(outside.path().join("nested/file.txt"), "outside").expect("outside file");
    let from = TempDir::new().expect("from");
    std::fs::create_dir_all(from.path().join("sub/nested")).expect("source nested");
    std::fs::write(from.path().join("sub/nested/file.txt"), "inside").expect("source file");
    let to = TempDir::new().expect("to");
    std::os::unix::fs::symlink(outside.path(), to.path().join("sub")).expect("linked destination");

    super::tree::copy_tree(from.path(), to.path()).expect("copy");

    assert_eq!(
        std::fs::read_to_string(outside.path().join("nested/file.txt")).expect("outside intact"),
        "outside",
        "a link in the destination never carries a write outside the tree"
    );
    assert_eq!(
        std::fs::read_to_string(to.path().join("sub/nested/file.txt")).expect("copied file"),
        "inside"
    );
}
