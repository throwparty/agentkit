//! Behaviour tests for the host commands.

use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

use crate::vcs::{Revision, Vcs};

use super::GitVcs;

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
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

fn git_output(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(args)
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn repository() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    git(dir.path(), &["init", "-q", "-b", "main"]);
    fs::write(dir.path().join("file.txt"), "base\n").expect("write");
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-qm", "base"]);
    dir
}

/// A synced base, a sandbox change and a user rewrite that conflicts with it.
fn diverged() -> (TempDir, TempDir, GitVcs, crate::vcs::Workspace) {
    let dir = repository();
    let root = TempDir::new().expect("reconcile root");
    let vcs = GitVcs::open(dir.path())
        .expect("vcs")
        .set_store_slug("project".to_string())
        .with_reconcile_root(root.path().to_path_buf());
    let prepared = vcs.prepare("example").expect("prepare");

    let staging = TempDir::new().expect("staging");
    vcs.materialise(&prepared.workspace, &prepared.base, staging.path())
        .expect("materialise");
    fs::write(staging.path().join("file.txt"), "sandbox\n").expect("write");
    vcs.snapshot(&prepared.workspace, staging.path(), "snapshot")
        .expect("snapshot");

    // `synced` stays at the base, as it does while a divergence is held.
    vcs.set_synced(&prepared.workspace, &prepared.base)
        .expect("synced");

    git(dir.path(), &["checkout", "-q", "-b", "user"]);
    fs::write(dir.path().join("file.txt"), "user\n").expect("write");
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-qm", "rewrite"]);
    let rewritten = git_output(dir.path(), &["rev-parse", "HEAD"]);
    git(
        dir.path(),
        &["update-ref", "refs/heads/litterbox/example", &rewritten],
    );

    (dir, root, vcs, prepared.workspace)
}

#[test]
fn a_branch_checked_out_in_a_worktree_refuses_restore() {
    let dir = repository();
    git(dir.path(), &["branch", "litterbox/example"]);
    let linked = TempDir::new().expect("linked");
    let worktree = linked.path().join("worktree");
    git(
        dir.path(),
        &[
            "worktree",
            "add",
            worktree.to_str().expect("utf8"),
            "litterbox/example",
        ],
    );

    let vcs = GitVcs::open(dir.path()).expect("vcs");
    let workspace = crate::vcs::Workspace::from_branch("litterbox/example");
    let target = Revision::new(git_output(dir.path(), &["rev-parse", "HEAD"]));
    let error = vcs
        .restore_preflight(&workspace, &target)
        .expect_err("the branch is checked out");

    let message = error.to_string();
    assert!(message.contains("checked out"), "{message}");
    assert!(
        message.contains(worktree.to_str().expect("utf8")),
        "the refusal names the worktree: {message}"
    );

    let from_linked = GitVcs::open(&worktree).expect("vcs from the linked worktree");
    let error = from_linked
        .restore_preflight(&workspace, &target)
        .expect_err("the sibling checkout is still found");
    assert!(error.to_string().contains("checked out"), "{error}");
}

#[test]
fn a_marker_file_reports_a_base_when_the_path_is_in_the_base() {
    let dir = repository();
    fs::write(dir.path().join("conflicted.txt"), "base\n").expect("write");
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-qm", "base"]);
    let base = git_output(dir.path(), &["rev-parse", "HEAD"]);

    fs::write(
        dir.path().join("conflicted.txt"),
        "<<<<<<< x\nours\n=======\ntheirs\n>>>>>>> y\n",
    )
    .expect("write");
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-qm", "conflict"]);

    let conflicts =
        super::reconcile::marker_conflicts(dir.path(), "HEAD", Some(&base)).expect("scan");
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert!(conflicts[0].base, "the path exists in the recorded base");
}

#[test]
fn a_marker_file_with_a_colon_in_its_name_is_reported() {
    let dir = repository();
    fs::write(dir.path().join("a:b.txt"), "<<<<<<< x\nours\n").expect("write");
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-qm", "conflict"]);

    let conflicts = super::reconcile::marker_conflicts(dir.path(), "HEAD", None).expect("scan");
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(conflicts[0].path, Path::new("a:b.txt"));
}

#[test]
fn the_report_finds_the_conflict_with_the_recorded_base() {
    let (dir, _root, vcs, workspace) = diverged();

    let report = vcs.report(&workspace).expect("report");

    assert_eq!(report.conflicts, vec![std::path::PathBuf::from("file.txt")]);
    assert!(report.reflog.is_some());
    assert!(report.worktree.is_none());
    assert_eq!(
        report.base.as_str(),
        git_output(dir.path(), &["rev-parse", "refs/litterbox/synced/example"])
    );
}

#[test]
fn staging_leaves_a_conflicted_worktree_and_the_checkout_alone() {
    let (dir, root, vcs, workspace) = diverged();
    let checkout_before = fs::read_to_string(dir.path().join("file.txt")).expect("read");

    let staged = vcs.stage(&workspace).expect("stage");

    assert_eq!(staged.conflicts, vec![std::path::PathBuf::from("file.txt")]);
    assert_eq!(staged.path, root.path().join("project/example"));
    assert!(staged.path.is_dir());
    let conflict = fs::read_to_string(staged.path.join("file.txt")).expect("read");
    assert!(conflict.contains("<<<<<<<"), "{conflict}");
    assert!(conflict.contains("======="), "{conflict}");
    assert!(conflict.contains(">>>>>>>"), "{conflict}");
    assert!(conflict.contains("user"), "{conflict}");
    assert!(conflict.contains("sandbox"), "{conflict}");

    let status = git_output(&staged.path, &["status", "--porcelain"]);
    assert!(status.contains("UU file.txt"), "{status}");
    let merge_head = git_output(&staged.path, &["rev-parse", "--git-path", "MERGE_HEAD"]);
    let merge_head = if Path::new(&merge_head).is_absolute() {
        std::path::PathBuf::from(merge_head)
    } else {
        staged.path.join(merge_head)
    };
    assert!(merge_head.exists(), "MERGE_HEAD is written");

    assert_eq!(
        fs::read_to_string(dir.path().join("file.txt")).expect("read"),
        checkout_before,
        "the user's checkout is untouched"
    );

    let again = vcs.stage(&workspace).expect_err("second stage");
    assert!(again.to_string().contains("already exists"), "{again}");
}

/// Disjoint changes that `merge-tree` can combine without a conflict.
fn cleanly_diverged() -> (TempDir, TempDir, GitVcs, crate::vcs::Workspace) {
    let dir = repository();
    let root = TempDir::new().expect("reconcile root");
    let vcs = GitVcs::open(dir.path())
        .expect("vcs")
        .set_store_slug("project".to_string())
        .with_reconcile_root(root.path().to_path_buf());
    let prepared = vcs.prepare("example").expect("prepare");

    let staging = TempDir::new().expect("staging");
    vcs.materialise(&prepared.workspace, &prepared.base, staging.path())
        .expect("materialise");
    fs::write(staging.path().join("sandbox.txt"), "sandbox\n").expect("write");
    vcs.snapshot(&prepared.workspace, staging.path(), "snapshot")
        .expect("snapshot");
    vcs.set_synced(&prepared.workspace, &prepared.base)
        .expect("synced");

    git(dir.path(), &["checkout", "-q", "-b", "user"]);
    fs::write(dir.path().join("user.txt"), "user\n").expect("write");
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-qm", "rewrite"]);
    let rewritten = git_output(dir.path(), &["rev-parse", "HEAD"]);
    git(
        dir.path(),
        &["update-ref", "refs/heads/litterbox/example", &rewritten],
    );

    (dir, root, vcs, prepared.workspace)
}

#[test]
fn a_clean_merge_is_staged_and_finished_with_both_parents() {
    let (dir, _root, vcs, workspace) = cleanly_diverged();

    let staged = vcs.stage(&workspace).expect("stage");
    assert!(staged.conflicts.is_empty(), "{:?}", staged.conflicts);
    assert_eq!(
        fs::read_to_string(staged.path.join("sandbox.txt")).expect("sandbox"),
        "sandbox\n"
    );
    assert_eq!(
        fs::read_to_string(staged.path.join("user.txt")).expect("user"),
        "user\n"
    );
    assert!(
        !dir.path().join("sandbox.txt").exists(),
        "the user's checkout is untouched"
    );

    git(&staged.path, &["commit", "-qm", "merge"]);
    let merge = git_output(&staged.path, &["rev-parse", "HEAD"]);
    let parents = git_output(&staged.path, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    let fields: Vec<&str> = parents.split_whitespace().collect();
    assert_eq!(fields.len(), 3, "{fields:?}");
    assert_eq!(fields[0], merge);
    assert_eq!(fields[1], staged.branch.as_str());
    assert_eq!(
        fields[2],
        vcs.sandbox_tip(&workspace).expect("sandbox").as_str()
    );

    let finished = vcs.finish(&workspace).expect("finish");
    match finished {
        crate::vcs::Finished::Landed { branch } => assert_eq!(branch.as_str(), merge),
        other => panic!("expected a landing, got {other:?}"),
    }
    assert!(!dir.path().join("sandbox.txt").exists());
}

fn staged_for_parent_checks() -> (
    TempDir,
    TempDir,
    GitVcs,
    crate::vcs::Workspace,
    crate::vcs::Staged,
) {
    let (dir, root, vcs, workspace) = cleanly_diverged();
    let staged = vcs.stage(&workspace).expect("stage");
    (dir, root, vcs, workspace, staged)
}

fn remove_merge_head(path: &Path) {
    let merge_head = git_output(path, &["rev-parse", "--git-path", "MERGE_HEAD"]);
    let merge_head = if Path::new(&merge_head).is_absolute() {
        std::path::PathBuf::from(merge_head)
    } else {
        path.join(merge_head)
    };
    let _ = fs::remove_file(merge_head);
}

fn commit_with_parents(path: &Path, first: &str, second: &str) {
    let tree = git_output(path, &["write-tree"]);
    let commit = git_output(
        path,
        &[
            "commit-tree",
            &tree,
            "-p",
            first,
            "-p",
            second,
            "-m",
            "incorrect parents",
        ],
    );
    git(path, &["reset", "--hard", &commit]);
    remove_merge_head(path);
    assert_eq!(git_output(path, &["status", "--porcelain"]), "");
}

#[test]
fn finish_refuses_a_clean_worktree_with_an_unfinished_merge() {
    let (_dir, _root, vcs, workspace, staged) = staged_for_parent_checks();
    let before = vcs.tip(&workspace).expect("tip");
    git(&staged.path, &["read-tree", "-u", "--reset", "HEAD"]);
    assert_eq!(git_output(&staged.path, &["status", "--porcelain"]), "");
    assert_eq!(
        git_output(&staged.path, &["rev-parse", "--verify", "MERGE_HEAD"]),
        vcs.sandbox_tip(&workspace).expect("sandbox").as_str()
    );

    let error = vcs.finish(&workspace).expect_err("unfinished merge");
    assert!(error.to_string().contains("unfinished merge"), "{error}");
    assert_eq!(vcs.tip(&workspace).expect("unchanged"), before);
}

#[test]
fn finish_refuses_an_incorrect_first_parent() {
    let (_dir, _root, vcs, workspace, staged) = staged_for_parent_checks();
    let before = vcs.tip(&workspace).expect("tip");
    let sandbox = vcs.sandbox_tip(&workspace).expect("sandbox");
    commit_with_parents(&staged.path, sandbox.as_str(), staged.branch.as_str());

    let error = vcs.finish(&workspace).expect_err("first parent");
    assert!(error.to_string().contains("first parent"), "{error}");
    assert_eq!(vcs.tip(&workspace).expect("unchanged"), before);
}

#[test]
fn finish_refuses_an_incorrect_second_parent() {
    let (_dir, _root, vcs, workspace, staged) = staged_for_parent_checks();
    let before = vcs.tip(&workspace).expect("tip");
    let base = vcs.synced(&workspace).expect("synced");
    commit_with_parents(&staged.path, staged.branch.as_str(), base.as_str());

    let error = vcs.finish(&workspace).expect_err("second parent");
    assert!(error.to_string().contains("second parent"), "{error}");
    assert_eq!(vcs.tip(&workspace).expect("unchanged"), before);
}

#[test]
fn finish_lands_the_merge_and_removes_the_worktree() {
    let (dir, _root, vcs, workspace) = diverged();
    let staged = vcs.stage(&workspace).expect("stage");

    let unfinished = vcs.finish(&workspace).expect_err("unresolved");
    assert!(
        unfinished.to_string().contains("uncommitted"),
        "{unfinished}"
    );

    fs::write(staged.path.join("file.txt"), "resolved\n").expect("write");
    git(&staged.path, &["add", "file.txt"]);
    git(&staged.path, &["commit", "-qm", "resolve"]);
    let merge = git_output(&staged.path, &["rev-parse", "HEAD"]);

    let finished = vcs.finish(&workspace).expect("finish");
    match finished {
        crate::vcs::Finished::Landed { branch } => assert_eq!(branch.as_str(), merge),
        other => panic!("expected a landing, got {other:?}"),
    }

    assert_eq!(
        vcs.tip(&workspace).expect("tip").as_str(),
        merge,
        "the branch is fast-forwarded"
    );
    assert!(!staged.path.exists(), "the worktree is removed");
    assert!(!staged.path.exists());
    assert!(
        !git_output(
            dir.path(),
            &["branch", "--list", "litterbox-reconcile/example"]
        )
        .contains("litterbox-reconcile/example")
    );
}

#[test]
fn discard_removes_the_worktree_and_leaves_the_branch() {
    let (dir, _root, vcs, workspace) = diverged();
    let before = vcs.tip(&workspace).expect("tip");
    let staged = vcs.stage(&workspace).expect("stage");

    vcs.discard_stage(&workspace).expect("discard");

    assert!(!staged.path.exists());
    assert_eq!(
        vcs.tip(&workspace).expect("tip").as_str(),
        before.as_str(),
        "the branch is untouched"
    );
    assert!(
        !git_output(
            dir.path(),
            &["branch", "--list", "litterbox-reconcile/example"]
        )
        .contains("litterbox-reconcile/example")
    );
}
