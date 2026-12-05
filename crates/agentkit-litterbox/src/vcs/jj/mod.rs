//! The jj backend.
//!
//! It shells out to the `jj` binary. The clone is a co-located jj repository
//! at `vcs/jj/<slug>`; each sandbox is one jj workspace. It imports `vcs` and
//! `vcs::git_common` and never `vcs::git`.

mod clone;
mod config;
mod history;
mod ops;
mod restore;

pub use config::JjVcsConfig;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::domain::SandboxError;
use crate::process::{CommandRunner, SystemRunner};
use crate::sandbox::contract::{BindingSupport, SnapshotSelector};
use crate::vcs::git_common::IgnoreFiles;
use crate::vcs::{
    Begun, Capabilities, Conflict, ConflictModel, ConflictSides, Error, ExportSupport, Finished,
    HistoryStep, Merge, Prepared, Report, Restored, Revision, Staged, TreeId, Vcs, Workspace,
};

/// Held while a jj mutation runs: the in-process mutex plus the cross-process
/// clone lock.
struct Guard<'a> {
    _local: std::sync::MutexGuard<'a, ()>,
    _file: clone::Lock,
}

/// A jj-backed VCS.
pub struct JjVcs {
    root: PathBuf,
    host: PathBuf,
    lock: Mutex<()>,
    config: Option<String>,
    runner: Arc<dyn CommandRunner>,
}

fn system_runner() -> SystemRunner {
    SystemRunner::with_budgets(Duration::from_secs(30), Duration::from_secs(5 * 60))
}

/// The clone path for one project.
pub(crate) fn store_path(project_slug: &str) -> PathBuf {
    clone::root(project_slug)
}

impl JjVcs {
    /// Build the backend for one project.
    pub fn open(project_slug: &str, config: Option<String>) -> Result<Self, SandboxError> {
        let host = std::env::current_dir().map_err(SandboxError::Io)?;
        Self::open_at_root(clone::root(project_slug), host, config)
    }

    /// Build a backend over explicit storage and host paths.
    pub(crate) fn open_at_root(
        root: PathBuf,
        host: PathBuf,
        config: Option<String>,
    ) -> Result<Self, SandboxError> {
        let runner: Arc<dyn CommandRunner> = Arc::new(system_runner());
        ops::probe(runner.as_ref(), &host)
            .map_err(|error| SandboxError::Config(error.to_string()))?;
        let vcs = Self {
            root,
            host,
            lock: Mutex::new(()),
            config,
            runner,
        };
        vcs.apply_config()
            .map_err(|error| SandboxError::Config(error.to_string()))?;
        let guard = vcs
            .lock()
            .map_err(|error| SandboxError::Config(error.to_string()))?;
        vcs.sync_bookmarks()
            .map_err(|error| SandboxError::Config(error.to_string()))?;
        drop(guard);
        Ok(vcs)
    }

    fn runner(&self) -> &dyn CommandRunner {
        self.runner.as_ref()
    }

    /// Import Git's authoritative refs and verify that every shared bookmark
    /// names the same single revision. A missing, conflicted, or stale jj view
    /// fails closed instead of being overwritten by a later bookmark mutation.
    fn sync_bookmarks(&self) -> Result<(), Error> {
        if !self.root.join(".jj").is_dir() {
            return Ok(());
        }
        ops::jj_ok(self.runner(), &self.root, &["git", "import"])?;
        let refs = ops::git(
            self.runner(),
            &self.root,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/heads/litterbox/",
            ],
        )?;
        let observed = ops::jj(
            self.runner(),
            &self.root,
            &[
                "log",
                "--no-graph",
                "-r",
                "bookmarks()",
                "-T",
                "bookmarks ++ \"\\t\" ++ commit_id ++ \"\\n\"",
            ],
        )?;
        let mut bookmarks: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for line in observed.lines().filter(|line| !line.trim().is_empty()) {
            let (names, revision) = line.split_once('\t').ok_or_else(|| Error::Backend {
                operation: "reconcile jj bookmarks".to_string(),
                message: format!("malformed jj bookmark row '{line}'"),
            })?;
            for branch in names.split_whitespace() {
                bookmarks.entry(branch).or_default().push(revision);
            }
        }

        for line in refs.lines().filter(|line| !line.trim().is_empty()) {
            let (reference, expected) = line.split_once(' ').ok_or_else(|| Error::Backend {
                operation: "reconcile jj bookmarks".to_string(),
                message: format!("malformed Git ref row '{line}'"),
            })?;
            let branch = reference
                .strip_prefix("refs/heads/")
                .ok_or_else(|| Error::Backend {
                    operation: "reconcile jj bookmarks".to_string(),
                    message: format!("unexpected shared ref '{reference}'"),
                })?;
            let revisions = bookmarks.get(branch).cloned().unwrap_or_default();
            if revisions != [expected] {
                return Err(Error::Backend {
                    operation: "reconcile jj bookmarks".to_string(),
                    message: format!(
                        "Git ref {reference} names {expected}, but jj bookmark {branch} resolves to {}",
                        revisions.join(" and ")
                    ),
                });
            }
        }
        Ok(())
    }

    /// Publish through Git's compare-and-swap, then make jj observe and verify
    /// the landed revision. Repeating an already landed publish is a no-op.
    pub(super) fn update_shared_ref(
        &self,
        reference: &str,
        new: &str,
        expected: &str,
    ) -> Result<(), Error> {
        self.sync_bookmarks()?;
        let current = ops::git(self.runner(), &self.root, &["rev-parse", reference])?;
        if current == new {
            return Ok(());
        }
        ops::git_update_ref(self.runner(), &self.root, reference, new, expected)?;
        self.sync_bookmarks().map_err(|error| Error::Backend {
            operation: "reconcile a published jj bookmark".to_string(),
            message: format!(
                "{reference} may already name {new}; retry the operation to reconcile Git and jj: {error}"
            ),
        })
    }

    /// Apply the per-repo config string the clone includes.
    ///
    /// jj keeps a repository's config under the user's config directory, keyed
    /// by repository id. Unchanged bytes return without the config lock or a
    /// validation subprocess. Changed or removed settings are replaced under
    /// the shared config lock.
    fn apply_config(&self) -> Result<(), Error> {
        if !self.root.join(".jj").is_dir() {
            return Ok(());
        }
        let path = PathBuf::from(ops::jj(
            self.runner(),
            &self.root,
            &["config", "path", "--repo"],
        )?);
        let desired = self.config.as_deref().unwrap_or("");
        if std::fs::read(&path).is_ok_and(|current| current == desired.as_bytes()) {
            return Ok(());
        }
        super::config::replace_locked::<Error>(
            &path.with_extension("litterbox.config.lock"),
            &path,
            desired,
            super::config::ReplacePolicy::IfChanged,
            |temporary| {
                let text = temporary.to_str().ok_or_else(|| Error::Backend {
                    operation: "apply vcs.jj config".to_string(),
                    message: "the config path is not UTF-8".to_string(),
                })?;
                ops::jj(
                    self.runner(),
                    &self.root,
                    &[
                        "--ignore-working-copy",
                        "--config-file",
                        text,
                        "config",
                        "list",
                    ],
                )?;
                Ok(())
            },
            |_| Ok(()),
        )?;
        Ok(())
    }

    fn lock(&self) -> Result<Guard<'_>, Error> {
        self.lock_with_budget(Duration::from_secs(30))
    }

    fn lock_with_budget(&self, timeout: Duration) -> Result<Guard<'_>, Error> {
        let deadline = Instant::now() + timeout;
        let local = loop {
            match self.lock.try_lock() {
                Ok(local) => break local,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(Error::Backend {
                            operation: "lock the jj clone".to_string(),
                            message: format!(
                                "timed out waiting for the local clone lock at {}",
                                self.root.display()
                            ),
                        });
                    }
                    std::thread::sleep(std::cmp::min(Duration::from_millis(10), deadline - now));
                }
            }
        };
        let file = clone::lock_with_timeout(
            &self.root,
            deadline.saturating_duration_since(Instant::now()),
        )?;
        Ok(Guard {
            _local: local,
            _file: file,
        })
    }

    fn workspace(&self, sandbox: &str) -> PathBuf {
        clone::workspace(&self.root, sandbox)
    }

    /// Forget and remove staging state that cannot be a live merge. When the
    /// sandbox list is supplied, staging for a deleted sandbox is also stale.
    fn clean_staging(&self, sandboxes: Option<&[String]>) -> Result<(), Error> {
        let dir = self.root.join("reconcile");
        let registered = ops::workspaces(self.runner(), &self.root)?;
        let mut active: std::collections::HashSet<String> = registered.iter().cloned().collect();
        for name in &registered {
            let Some(sandbox) = name.strip_suffix("-staging") else {
                continue;
            };
            let path = clone::reconcile(&self.root, sandbox);
            let outlived = sandboxes.is_some_and(|names| !names.iter().any(|name| name == sandbox));
            if !path.is_dir() || outlived {
                ops::jj_ok(self.runner(), &self.root, &["workspace", "forget", name])?;
                active.remove(name);
            }
        }

        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(Error::Io(error)),
        };
        for entry in entries {
            let entry = entry.map_err(Error::Io)?;
            let Ok(sandbox) = entry.file_name().into_string() else {
                continue;
            };
            let registration = staging_name(&sandbox);
            let outlived =
                sandboxes.is_some_and(|names| !names.iter().any(|name| name == &sandbox));
            if active.contains(&registration) && !outlived {
                continue;
            }
            remove_path(&entry.path())?;
        }
        Ok(())
    }

    fn write_synced(&self, sandbox: &str, revision: &str) -> Result<(), Error> {
        ops::git(
            self.runner(),
            &self.root,
            &["update-ref", &synced_ref(sandbox), revision],
        )?;
        Ok(())
    }

    fn write_sandbox(&self, sandbox: &str, revision: &str) -> Result<(), Error> {
        ops::git(
            self.runner(),
            &self.root,
            &["update-ref", &sandbox_ref(sandbox), revision],
        )?;
        Ok(())
    }

    fn read_sandbox(&self, sandbox: &str) -> Result<Revision, Error> {
        Ok(Revision::new(ops::git(
            self.runner(),
            &self.root,
            &["rev-parse", &sandbox_ref(sandbox)],
        )?))
    }

    fn read_legacy_sandbox(&self, sandbox: &str) -> Result<Revision, Error> {
        Ok(Revision::new(ops::git(
            self.runner(),
            &self.root,
            &["rev-parse", &legacy_sandbox_ref(sandbox)],
        )?))
    }

    /// Read or migrate the saved revision while the caller holds the clone lock.
    fn sandbox_tip_locked(&self, workspace: &Workspace) -> Result<Revision, Error> {
        let sandbox = sandbox_of(workspace);
        match self.read_sandbox(sandbox) {
            Ok(revision) => Ok(revision),
            Err(_) => {
                if let Ok(saved) = self.read_legacy_sandbox(sandbox) {
                    self.write_sandbox(sandbox, saved.as_str())?;
                    ops::git(
                        self.runner(),
                        &self.root,
                        &["update-ref", "-d", &legacy_sandbox_ref(sandbox)],
                    )?;
                    return Ok(saved);
                }
                let target = self.workspace(sandbox);
                if target.is_dir() {
                    let saved = self.working_copy_tip(workspace)?;
                    self.write_sandbox(sandbox, saved.as_str())?;
                    Ok(saved)
                } else {
                    Err(Error::NotFound {
                        name: sandbox.to_string(),
                    })
                }
            }
        }
    }

    fn archive(&self, spec: &str, into: &Path) -> Result<(), Error> {
        let args = vec![
            "archive".to_string(),
            "--format=tar".to_string(),
            spec.to_string(),
        ];
        let mut consume = move |stdout: &mut dyn std::io::Read| {
            crate::vcs::git_common::archive::unpack_reader(stdout, into)
                .map_err(|error| error.to_string())
        };
        let output = self
            .runner
            .run_stream("git", &args, None, Some(&self.root), 4096, &mut consume)
            .map_err(|message| Error::Backend {
                operation: "materialise".to_string(),
                message,
            })?;
        ops::checked("materialise", &output)
    }
}

fn branch_name(sandbox: &str) -> String {
    format!("litterbox/{sandbox}")
}

fn synced_ref(sandbox: &str) -> String {
    format!("refs/litterbox/synced/{sandbox}")
}

/// The saved sandbox revision, kept apart from the workspace's mutable `@`.
fn sandbox_ref(sandbox: &str) -> String {
    format!("refs/litterbox/workspaces/{sandbox}")
}

fn legacy_sandbox_ref(sandbox: &str) -> String {
    format!("refs/litterbox/sandbox/{sandbox}")
}

fn staging_name(sandbox: &str) -> String {
    format!("{sandbox}-staging")
}

fn remove_path(path: &Path) -> Result<(), Error> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::Io(error)),
    };
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        std::fs::remove_dir_all(path).map_err(Error::Io)
    } else {
        std::fs::remove_file(path).map_err(Error::Io)
    }
}

fn sandbox_of(workspace: &Workspace) -> &str {
    workspace
        .branch()
        .as_str()
        .strip_prefix("litterbox/")
        .unwrap_or_else(|| workspace.branch().as_str())
}

fn unsupported(operation: &str) -> Error {
    Error::Unsupported {
        operation: operation.to_string(),
        backend: "jj".to_string(),
        primitive: "the jj backend".to_string(),
        reason: "it is not implemented in this change".to_string(),
        remedy: "use the git backend for now".to_string(),
    }
}

/// Whether `tree` in the clone holds `path`.
fn path_has(
    runner: &dyn CommandRunner,
    root: &Path,
    tree: &str,
    path: &Path,
) -> Result<bool, Error> {
    let path = path.to_str().ok_or_else(|| Error::Backend {
        operation: "look up a conflict base".to_string(),
        message: "the conflicted path is not UTF-8".to_string(),
    })?;
    Ok(ops::blob(runner, root, tree, path)?.is_some())
}

/// Paths from a NUL-delimited `git diff --name-only -z` result.
fn raw_paths(bytes: &[u8]) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStringExt;

    bytes
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| PathBuf::from(std::ffi::OsString::from_vec(path.to_vec())))
        .collect()
}

/// Selects every path in the full-content pass.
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

/// The tree a directory's contents would produce, through the clone's object
/// database, without committing.
fn tree_from_dir(runner: &dyn CommandRunner, root: &Path, dir: &Path) -> Result<TreeId, Error> {
    tree_from_dir_seeded(runner, root, dir, None)
}

/// The tree a directory produces, optionally starting from `seed`'s entries.
///
/// A bound workspace can contain files tracked in the saved revision that
/// `.gitignore` now matches. jj keeps them, so an empty temporary index would
/// report the clean workspace as dirty.
fn tree_from_dir_seeded(
    runner: &dyn CommandRunner,
    root: &Path,
    dir: &Path,
    seed: Option<&str>,
) -> Result<TreeId, Error> {
    let index = tempfile::NamedTempFile::new().map_err(Error::Io)?;
    // `git add` rejects a pre-created empty index. It must create the index
    // itself; keep the temporary path so it is removed on drop.
    std::fs::remove_file(index.path()).map_err(Error::Io)?;
    let index_text = index.path().to_str().ok_or_else(|| Error::Backend {
        operation: "stage the workspace".to_string(),
        message: "the temporary index path is not UTF-8".to_string(),
    })?;
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    env.insert("GIT_INDEX_FILE".to_string(), index_text.to_string());
    let git_dir = root.join(".git");
    let git_dir_text = git_dir.to_str().ok_or_else(|| Error::Backend {
        operation: "stage the workspace".to_string(),
        message: "the Git directory path is not UTF-8".to_string(),
    })?;
    if let Some(tree) = seed {
        let seeded = ops::output(
            runner,
            "git",
            root,
            &["--git-dir", git_dir_text, "read-tree", tree],
            Some(&env),
        )?;
        ops::checked("seed the workspace index", &seeded)?;
    }
    let dir_text = dir.to_str().ok_or_else(|| Error::Backend {
        operation: "stage the workspace".to_string(),
        message: "the workspace path is not UTF-8".to_string(),
    })?;
    let staged = ops::output(
        runner,
        "git",
        dir,
        &[
            "--git-dir",
            git_dir_text,
            "--work-tree",
            dir_text,
            "add",
            "-A",
            "--",
            ".",
            ":(exclude).jj",
            ":(exclude).git",
            ":(exclude).litterbox.lock",
        ],
        Some(&env),
    )?;
    ops::checked("stage the workspace", &staged)?;
    let written = ops::output(
        runner,
        "git",
        root,
        &["--git-dir", git_dir_text, "write-tree"],
        Some(&env),
    )?;
    ops::checked("write the workspace tree", &written)?;
    if written.stdout_truncated {
        return Err(Error::Backend {
            operation: "write the workspace tree".to_string(),
            message: "the tree id was truncated".to_string(),
        });
    }
    Ok(TreeId::new(written.stdout_text().trim().to_string()))
}

fn copy_tree(from: &Path, to: &Path) -> Result<(), Error> {
    fn hidden(name: &std::ffi::OsStr) -> bool {
        matches!(name.to_str(), Some(".jj" | ".git" | ".litterbox.lock"))
    }
    fn walk(dir: &Path, rel: &Path, out: &mut Vec<(PathBuf, PathBuf)>) -> Result<(), Error> {
        for entry in std::fs::read_dir(dir).map_err(Error::Io)? {
            let entry = entry.map_err(Error::Io)?;
            let name = entry.file_name();
            if hidden(&name) {
                continue;
            }
            let path = entry.path();
            let child = rel.join(&name);
            let metadata = std::fs::symlink_metadata(&path).map_err(Error::Io)?;
            if metadata.file_type().is_symlink() {
                out.push((path, child));
            } else if metadata.is_dir() {
                walk(&path, &child, out)?;
            } else {
                out.push((path, child));
            }
        }
        Ok(())
    }
    fn prune(
        dir: &Path,
        rel: &Path,
        keep: &std::collections::HashSet<PathBuf>,
    ) -> Result<(), Error> {
        for entry in std::fs::read_dir(dir).map_err(Error::Io)? {
            let entry = entry.map_err(Error::Io)?;
            let name = entry.file_name();
            if hidden(&name) {
                continue;
            }
            let path = entry.path();
            let child = rel.join(&name);
            let metadata = std::fs::symlink_metadata(&path).map_err(Error::Io)?;
            if metadata.file_type().is_symlink() {
                if !keep.contains(&child) {
                    std::fs::remove_file(&path).map_err(Error::Io)?;
                }
            } else if metadata.is_dir() {
                prune(&path, &child, keep)?;
                if std::fs::read_dir(&path)
                    .map(|mut entries| entries.next().is_none())
                    .unwrap_or(false)
                {
                    let _ = std::fs::remove_dir(&path);
                }
            } else if !keep.contains(&child) {
                std::fs::remove_file(&path).map_err(Error::Io)?;
            }
        }
        Ok(())
    }
    fn remove_entry(path: &Path) -> Result<(), Error> {
        let metadata = std::fs::symlink_metadata(path).map_err(Error::Io)?;
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            std::fs::remove_dir_all(path).map_err(Error::Io)
        } else {
            std::fs::remove_file(path).map_err(Error::Io)
        }
    }
    fn ensure_directory(path: &Path) -> Result<(), Error> {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(()),
            Ok(_) => {
                remove_entry(path)?;
                std::fs::create_dir(path).map_err(Error::Io)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = path.parent() {
                    ensure_directory(parent)?;
                }
                std::fs::create_dir(path).map_err(Error::Io)
            }
            Err(error) => Err(Error::Io(error)),
        }
    }

    let mut files = Vec::new();
    walk(from, Path::new(""), &mut files)?;
    let keep: std::collections::HashSet<PathBuf> =
        files.iter().map(|(_, rel)| rel.clone()).collect();
    for (source, rel) in &files {
        let target = to.join(rel);
        if let Some(parent) = target.parent() {
            ensure_directory(parent)?;
        }
        let metadata = std::fs::symlink_metadata(source).map_err(Error::Io)?;
        // Replace whatever the destination holds. A pre-existing link would
        // otherwise be followed by `std::fs::copy`, writing through it to its
        // host target.
        if std::fs::symlink_metadata(&target).is_ok() {
            remove_entry(&target)?;
        }
        if metadata.file_type().is_symlink() {
            // A sandbox-controlled link is copied as a link. Never follow it:
            // its target may point anywhere on the host.
            let link = std::fs::read_link(source).map_err(Error::Io)?;
            std::os::unix::fs::symlink(link, &target).map_err(Error::Io)?;
        } else {
            std::fs::copy(source, &target).map_err(Error::Io)?;
        }
    }
    prune(to, Path::new(""), &keep)
}

fn merge_conflicts(
    runner: &dyn CommandRunner,
    root: &Path,
    base: &Revision,
    branch: &Revision,
    sandbox: &Revision,
) -> Result<Vec<PathBuf>, Error> {
    let output = ops::output(
        runner,
        "git",
        root,
        &[
            "merge-tree",
            "--write-tree",
            &format!("--merge-base={}", base.as_str()),
            branch.as_str(),
            sandbox.as_str(),
        ],
        None,
    )?;
    match output.status {
        0 => Ok(Vec::new()),
        1 => Ok(parse_conflict_paths(&output.stdout_text())),
        _ => Err(Error::Backend {
            operation: "report".to_string(),
            message: output.stderr_text().trim().to_string(),
        }),
    }
}

fn parse_conflict_paths(stdout: &str) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for line in stdout.lines() {
        let Some((meta, path)) = line.split_once('\t') else {
            continue;
        };
        if matches!(meta.split_whitespace().last(), Some("1" | "2" | "3"))
            && !paths.iter().any(|seen| seen == Path::new(path))
        {
            paths.push(PathBuf::from(path));
        }
    }
    paths
}

impl Vcs for JjVcs {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            conflict_model: ConflictModel::Blocking,
            op_log: true,
            bindings: BindingSupport::Both,
            export: ExportSupport::GitExport,
        }
    }

    fn prepare(&self, sandbox: &str) -> Result<Prepared, Error> {
        let _guard = self.lock()?;
        clone::ensure(self.runner(), &self.root, &self.host)?;
        self.apply_config()?;
        self.sync_bookmarks()?;
        let workspace = self.workspace(sandbox);
        if workspace.exists() {
            return Err(Error::WorkspaceExists {
                name: sandbox.to_string(),
                path: workspace,
            });
        }
        // The host checkout is the creation source. The clone is only as fresh
        // as its last import, so resolve the host HEAD and bring its commit in
        // when the clone does not hold it.
        let host_head = ops::git(self.runner(), &self.host, &["rev-parse", "HEAD"])?;
        if ops::git(self.runner(), &self.root, &["cat-file", "-e", &host_head]).is_err() {
            let host_path = self.host.to_str().ok_or_else(|| Error::Backend {
                operation: "prepare".to_string(),
                message: "the host path is not UTF-8".to_string(),
            })?;
            ops::git(self.runner(), &self.root, &["fetch", host_path, &host_head])?;
        }
        let base = host_head;
        let branch = branch_name(sandbox);
        let mut bookmarked = false;
        let mut workspace_added = false;
        let result = (|| -> Result<(), Error> {
            ops::jj_ok(
                self.runner(),
                &self.root,
                &["bookmark", "set", &branch, "-r", &base],
            )?;
            bookmarked = true;
            if let Some(parent) = workspace.parent() {
                std::fs::create_dir_all(parent).map_err(Error::Io)?;
            }
            let path = workspace.to_str().ok_or_else(|| Error::Backend {
                operation: "prepare".to_string(),
                message: "the workspace path is not UTF-8".to_string(),
            })?;
            ops::jj_ok(
                self.runner(),
                &self.root,
                &["workspace", "add", "--name", sandbox, "-r", &base, path],
            )?;
            workspace_added = true;
            self.write_synced(sandbox, &base)?;
            self.write_sandbox(sandbox, &base)?;
            Ok(())
        })();
        if let Err(error) = result {
            if workspace_added {
                let _ = ops::jj_ok(self.runner(), &self.root, &["workspace", "forget", sandbox]);
                let _ = std::fs::remove_dir_all(&workspace);
            }
            if bookmarked {
                let _ = ops::jj_ok(self.runner(), &self.root, &["bookmark", "delete", &branch]);
            }
            let _ = ops::git(
                self.runner(),
                &self.root,
                &["update-ref", "-d", &synced_ref(sandbox)],
            );
            let _ = ops::git(
                self.runner(),
                &self.root,
                &["update-ref", "-d", &sandbox_ref(sandbox)],
            );
            return Err(error);
        }
        Ok(Prepared {
            workspace: Workspace::from_branch(branch),
            base: Revision::new(base),
        })
    }

    fn masked_paths(&self, _workspace: &Workspace) -> Vec<PathBuf> {
        vec![PathBuf::from(".jj")]
    }

    fn bound_root(&self, workspace: &Workspace) -> Result<PathBuf, Error> {
        Ok(self.workspace(sandbox_of(workspace)))
    }

    fn restore_workspace(&self, workspace: &Workspace, revision: &Revision) -> Result<(), Error> {
        let sandbox = sandbox_of(workspace);
        let target = self.workspace(sandbox);
        if target.is_dir() {
            return Ok(());
        }
        let _guard = self.lock()?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(Error::Io)?;
        }
        let path = target.to_str().ok_or_else(|| Error::Backend {
            operation: "restore the workspace".to_string(),
            message: "the workspace path is not UTF-8".to_string(),
        })?;
        // The directory can be gone while the workspace is still registered.
        let _ = ops::jj_ok(self.runner(), &self.root, &["workspace", "forget", sandbox]);
        ops::jj_ok(
            self.runner(),
            &self.root,
            &[
                "workspace",
                "add",
                "--name",
                sandbox,
                "-r",
                revision.as_str(),
                path,
            ],
        )?;
        Ok(())
    }

    fn identity(&self, workspace: &Workspace) -> Result<TreeId, Error> {
        let tip = self.tip(workspace)?;
        self.tree(&tip)
    }

    fn blob(&self, tree: &TreeId, path: &Path) -> Result<Option<Vec<u8>>, Error> {
        let Some(path_text) = path.to_str() else {
            return Ok(None);
        };
        ops::blob(self.runner(), &self.root, tree.as_str(), path_text)
    }

    fn materialise(
        &self,
        _workspace: &Workspace,
        revision: &Revision,
        into: &Path,
    ) -> Result<(), Error> {
        self.archive(revision.as_str(), into)
    }

    fn materialise_tree(
        &self,
        _workspace: &Workspace,
        tree: &TreeId,
        into: &Path,
    ) -> Result<(), Error> {
        self.archive(tree.as_str(), into)
    }

    fn snapshot_filter(
        &self,
        _workspace: &Workspace,
        _rules_root: &Path,
    ) -> Result<Arc<dyn SnapshotSelector>, Error> {
        // The second transfer is the full content pass. `IgnoreFiles` is only
        // for the first pass that fetches the ignore inputs; selecting it here
        // would omit every ordinary tracked file.
        Ok(Arc::new(SelectAll))
    }

    fn ignore_files(&self) -> Arc<dyn SnapshotSelector> {
        Arc::new(IgnoreFiles)
    }

    fn snapshot(
        &self,
        workspace: &Workspace,
        staging: &Path,
        message: &str,
    ) -> Result<Revision, Error> {
        let _guard = self.lock()?;
        let sandbox = sandbox_of(workspace);
        let target = self.workspace(sandbox);
        let saved = self.sandbox_tip_locked(workspace)?;
        let observed = self.observe(workspace, staging)?;
        if observed == self.tree(&saved)? {
            return Ok(saved);
        }
        if staging != target {
            copy_tree(staging, &target)?;
        }
        // Snapshot the working copy into a commit and publish it. `@` is
        // mutable: any later command may rewrite it, so move to a fresh child
        // and record the published commit as the saved baseline.
        ops::jj_ok(self.runner(), &target, &["describe", "-m", message])?;
        let published = ops::commit_id(self.runner(), &target, "@")?;
        ops::jj_ok(self.runner(), &target, &["new"])?;
        self.write_sandbox(sandbox, &published)?;
        Ok(Revision::new(published))
    }

    fn sandboxes(&self) -> Result<Vec<String>, Error> {
        if !self.root.join(".jj").is_dir() {
            return Ok(Vec::new());
        }
        let output = ops::git(
            self.runner(),
            &self.root,
            &[
                "for-each-ref",
                "--format=%(refname:short)",
                "refs/heads/litterbox/",
            ],
        )?;
        let mut names: Vec<String> = output
            .lines()
            .filter_map(|line| line.trim().strip_prefix("litterbox/"))
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect();
        names.sort();
        names.dedup();
        Ok(names)
    }

    fn delete_branch(&self, sandbox: &str) -> Result<(), Error> {
        let _guard = self.lock()?;
        self.sync_bookmarks()?;
        let branch = branch_name(sandbox);
        let workspace = self.workspace(sandbox);
        let has_branch = ops::git(
            self.runner(),
            &self.root,
            &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
        )
        .is_ok();
        let has_workspace = workspace.is_dir();
        if !has_branch && !has_workspace {
            return Err(Error::NotFound {
                name: sandbox.to_string(),
            });
        }
        let _ = ops::jj_ok(self.runner(), &self.root, &["workspace", "forget", sandbox]);
        if has_workspace {
            let _ = std::fs::remove_dir_all(&workspace);
        }
        let _ = ops::jj_ok(self.runner(), &self.root, &["bookmark", "delete", &branch]);
        let _ = ops::git(
            self.runner(),
            &self.root,
            &["update-ref", "-d", &synced_ref(sandbox)],
        );
        let _ = ops::git(
            self.runner(),
            &self.root,
            &["update-ref", "-d", &sandbox_ref(sandbox)],
        );
        let _ = ops::git(
            self.runner(),
            &self.root,
            &["update-ref", "-d", &legacy_sandbox_ref(sandbox)],
        );
        Ok(())
    }

    fn state_path(&self) -> Option<PathBuf> {
        Some(self.root.clone())
    }

    fn expose(&self, name: &str) -> Result<bool, Error> {
        let root = self.root.to_str().ok_or_else(|| Error::Backend {
            operation: "expose".to_string(),
            message: "the clone path is not UTF-8".to_string(),
        })?;
        let output = ops::output(
            self.runner(),
            "git",
            &self.host,
            &["remote", "add", name, root],
            None,
        )?;
        if output.success() {
            return Ok(true);
        }
        let existing = ops::git(self.runner(), &self.host, &["remote", "get-url", name])?;
        let existing = Path::new(existing.trim());
        if existing == self.root {
            return Ok(false);
        }
        if !crate::vcs::is_store_path(existing) {
            return Err(Error::Backend {
                operation: "expose".to_string(),
                message: format!(
                    "remote '{name}' already exists with URL '{}', cannot override it with '{}'",
                    existing.display(),
                    self.root.display()
                ),
            });
        }
        // The remote points at the other tool's store, left behind when the
        // workspace changed tools. Repointing is safe: Litterbox created that
        // URL. The Git backend's workspaces refspec is dropped, because jj
        // accepts only refs/heads/ as a fetch source.
        let root = self.root.to_str().ok_or_else(|| Error::Backend {
            operation: "expose".to_string(),
            message: "the clone path is not UTF-8".to_string(),
        })?;
        ops::git(
            self.runner(),
            &self.host,
            &["remote", "set-url", name, root],
        )?;
        let spec = format!("+refs/heads/*:refs/remotes/{name}/*");
        ops::git(
            self.runner(),
            &self.host,
            &[
                "config",
                "--replace-all",
                &format!("remote.{name}.fetch"),
                &spec,
            ],
        )?;
        Ok(true)
    }

    fn prune(&self) -> Result<(), Error> {
        if !self.root.join(".jj").is_dir() {
            return Ok(());
        }
        let _guard = self.lock()?;
        if !self.root.join(".jj").is_dir() {
            return Ok(());
        }
        let names = self.sandboxes()?;
        self.clean_staging(Some(&names))?;
        let dir = self.root.join("workspaces");
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !names.contains(&name) {
                    let _ = ops::jj_ok(self.runner(), &self.root, &["workspace", "forget", &name]);
                    let _ = std::fs::remove_dir_all(entry.path());
                }
            }
        }
        if names.is_empty() {
            let _ = std::fs::remove_dir_all(&self.root);
        }
        Ok(())
    }

    fn tip(&self, workspace: &Workspace) -> Result<Revision, Error> {
        let branch = workspace.branch().as_str();
        Ok(Revision::new(ops::git(
            self.runner(),
            &self.root,
            &["rev-parse", &format!("refs/heads/{branch}")],
        )?))
    }

    fn set_tip(&self, workspace: &Workspace, revision: &Revision) -> Result<(), Error> {
        let _guard = self.lock()?;
        let branch = workspace.branch().as_str();
        let reference = format!("refs/heads/{branch}");
        let current = ops::git(self.runner(), &self.root, &["rev-parse", &reference])?;
        self.update_shared_ref(&reference, revision.as_str(), &current)
    }

    fn synced(&self, workspace: &Workspace) -> Result<Revision, Error> {
        let sandbox = sandbox_of(workspace);
        Ok(Revision::new(ops::git(
            self.runner(),
            &self.root,
            &["rev-parse", &synced_ref(sandbox)],
        )?))
    }

    fn set_synced(&self, workspace: &Workspace, revision: &Revision) -> Result<(), Error> {
        let _guard = self.lock()?;
        self.write_synced(sandbox_of(workspace), revision.as_str())
    }

    fn tree(&self, revision: &Revision) -> Result<TreeId, Error> {
        Ok(TreeId::new(ops::tree_id(
            self.runner(),
            &self.root,
            revision.as_str(),
        )?))
    }

    fn deleted_paths(&self, from: &TreeId, to: &TreeId) -> Result<Vec<PathBuf>, Error> {
        let output = ops::git_raw(
            self.runner(),
            &self.root,
            &[
                "diff",
                "--name-only",
                "-z",
                "--diff-filter=D",
                from.as_str(),
                to.as_str(),
            ],
        )?;
        Ok(raw_paths(&output))
    }

    fn changed_paths(&self, from: &TreeId, to: &TreeId) -> Result<Vec<PathBuf>, Error> {
        let output = ops::git_raw(
            self.runner(),
            &self.root,
            &[
                "diff",
                "--name-only",
                "-z",
                "--diff-filter=DM",
                from.as_str(),
                to.as_str(),
            ],
        )?;
        Ok(raw_paths(&output))
    }

    fn sandbox_tip(&self, workspace: &Workspace) -> Result<Revision, Error> {
        let sandbox = sandbox_of(workspace);
        // A read of the saved ref never touches the workspace: running jj
        // there would snapshot `@` and change the very revision this answers.
        if let Ok(revision) = self.read_sandbox(sandbox) {
            return Ok(revision);
        }
        if !self.workspace(sandbox).is_dir() {
            return Err(Error::NotFound {
                name: sandbox.to_string(),
            });
        }
        // A clone from before the saved ref existed keeps the baseline in `@`.
        // Migrate under the clone lock and re-read after acquiring it.
        let _guard = self.lock()?;
        self.sandbox_tip_locked(workspace)
    }

    fn set_sandbox_tip(&self, workspace: &Workspace, revision: &Revision) -> Result<(), Error> {
        let _guard = self.lock()?;
        let sandbox = sandbox_of(workspace);
        self.write_sandbox(sandbox, revision.as_str())?;
        let target = self.workspace(sandbox);
        if target.is_dir() {
            // Keep `@` a throwaway child, so editing the workspace cannot
            // rewrite the revision that was just recorded.
            ops::jj_ok(self.runner(), &target, &["new", revision.as_str()])?;
        }
        Ok(())
    }

    fn working_copy_tip(&self, workspace: &Workspace) -> Result<Revision, Error> {
        let sandbox = sandbox_of(workspace);
        let target = self.workspace(sandbox);
        if !target.is_dir() {
            return Err(Error::NotFound {
                name: sandbox.to_string(),
            });
        }
        Ok(Revision::new(ops::commit_id(self.runner(), &target, "@")?))
    }

    fn advance(
        &self,
        workspace: &Workspace,
        revision: &Revision,
        expected: &Revision,
    ) -> Result<(), Error> {
        let _guard = self.lock()?;
        let branch = workspace.branch().as_str();
        let reference = format!("refs/heads/{branch}");
        self.update_shared_ref(&reference, revision.as_str(), expected.as_str())
    }

    fn observe(&self, workspace: &Workspace, staging: &Path) -> Result<TreeId, Error> {
        let target = self.workspace(sandbox_of(workspace));
        if staging == target {
            // Bound: read the host directory through a temporary Git index.
            // Running any jj command here would snapshot pending edits into
            // `@`, so a restore would then classify the workspace as clean and
            // discard them without `--discard-work`. Seed the index from the
            // saved tree so tracked-but-ignored files remain included.
            let seed = self
                .read_sandbox(sandbox_of(workspace))
                .ok()
                .map(|revision| ops::tree_id(self.runner(), &self.root, revision.as_str()))
                .transpose()?;
            return tree_from_dir_seeded(self.runner(), &self.root, &target, seed.as_deref());
        }
        tree_from_dir(self.runner(), &self.root, staging)
    }

    fn is_ancestor(&self, ancestor: &Revision, descendant: &Revision) -> Result<bool, Error> {
        let output = ops::output(
            self.runner(),
            "git",
            &self.root,
            &[
                "merge-base",
                "--is-ancestor",
                ancestor.as_str(),
                descendant.as_str(),
            ],
            None,
        )?;
        match output.status {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(Error::Backend {
                operation: "is_ancestor".to_string(),
                message: output.stderr_text().trim().to_string(),
            }),
        }
    }

    fn ensure_refs(&self, workspace: &Workspace) -> Result<(), Error> {
        let _guard = self.lock()?;
        self.sync_bookmarks()?;
        let sandbox = sandbox_of(workspace);
        if ops::git(
            self.runner(),
            &self.root,
            &["rev-parse", "--verify", &synced_ref(sandbox)],
        )
        .is_err()
        {
            let tip = self.tip(workspace)?;
            self.write_synced(sandbox, tip.as_str())?;
        }
        // Migrate either the previous ref layout or the workspace's mutable
        // `@` before a snapshot relies on the durable baseline.
        self.sandbox_tip_locked(workspace)?;
        Ok(())
    }

    fn merge(
        &self,
        _base: &Revision,
        _ours: &Revision,
        _theirs: &Revision,
    ) -> Result<Merge, Error> {
        Err(unsupported("merge"))
    }

    fn resolve_begin(&self, workspace: &Workspace) -> Result<Begun, Error> {
        let _guard = self.lock()?;
        let synced = self.synced(workspace)?;
        let ours = self.sandbox_tip_locked(workspace)?;
        let theirs = self.tip(workspace)?;
        let path = self.workspace(sandbox_of(workspace));
        // The shared side hangs off the actual tip, so the merge keeps its
        // ancestry. The sandbox side is rebuilt on `synced`, so the merge base
        // is the recorded agreement rather than an inferred ancestor.
        ops::jj_ok(
            self.runner(),
            &path,
            &["new", theirs.as_str(), "-m", "litterbox: resolution theirs"],
        )?;
        let theirs_side = ops::commit_id(self.runner(), &path, "@")?;
        ops::jj_ok(
            self.runner(),
            &path,
            &["new", synced.as_str(), "-m", "litterbox: resolution ours"],
        )?;
        ops::jj_ok(self.runner(), &path, &["restore", "--from", ours.as_str()])?;
        let ours_side = ops::commit_id(self.runner(), &path, "@")?;
        ops::jj_ok(
            self.runner(),
            &path,
            &[
                "new",
                &ours_side,
                &theirs_side,
                "-m",
                "litterbox: resolve the divergence",
            ],
        )?;
        Ok(Begun {
            revision: Revision::new(ops::commit_id(self.runner(), &path, "@")?),
        })
    }

    fn resolve_abandon(&self, workspace: &Workspace, ours: &Revision) -> Result<Revision, Error> {
        let _guard = self.lock()?;
        let sandbox = sandbox_of(workspace);
        let path = self.workspace(sandbox);
        // The resolution lived only in `@`; the saved baseline never moved.
        self.write_sandbox(sandbox, ours.as_str())?;
        ops::jj_ok(self.runner(), &path, &["new", ours.as_str()])?;
        Ok(Revision::new(ops::commit_id(self.runner(), &path, "@")?))
    }

    fn conflicts(&self, revision: &Revision) -> Result<Vec<Conflict>, Error> {
        let conflicts = ops::conflicts(self.runner(), &self.root, revision.as_str())?;
        if conflicts.is_empty() {
            return Ok(Vec::new());
        }
        let (base_tree, _, _) = ops::conflict_sides(self.runner(), &self.root, revision.as_str())?;
        conflicts
            .into_iter()
            .map(|(path, sides)| {
                let hunks =
                    ops::conflict_regions(self.runner(), &self.root, revision.as_str(), &path)?;
                // A path the common ancestor does not hold is an add/add: it
                // has content sides but no base side.
                let base = match base_tree.as_deref() {
                    Some(tree) => path_has(self.runner(), &self.root, tree, &path)?,
                    None => false,
                };
                Ok(Conflict {
                    path,
                    hunks,
                    sides,
                    base,
                })
            })
            .collect()
    }

    fn report(&self, workspace: &Workspace) -> Result<Report, Error> {
        let base = self.synced(workspace)?;
        let branch = self.tip(workspace)?;
        let sandbox = self.sandbox_tip(workspace)?;
        let path = clone::reconcile(&self.root, sandbox_of(workspace));
        let worktree = path.is_dir().then_some(path);
        let conflicts = merge_conflicts(self.runner(), &self.root, &base, &branch, &sandbox)?;
        Ok(Report {
            base,
            branch,
            sandbox: Some(sandbox),
            conflicts,
            worktree,
            reflog: None,
            next: None,
        })
    }

    fn stage(&self, workspace: &Workspace) -> Result<Staged, Error> {
        let _guard = self.lock()?;
        let sandbox = sandbox_of(workspace);
        self.clean_staging(None)?;
        let path = clone::reconcile(&self.root, sandbox);
        if path.exists() {
            return Err(Error::WorkspaceExists {
                name: sandbox.to_string(),
                path,
            });
        }
        let base = self.synced(workspace)?;
        let branch = self.tip(workspace)?;
        let sandbox_tip = self.sandbox_tip_locked(workspace)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(Error::Io)?;
        }
        let name = staging_name(sandbox);
        let path_text = path.to_str().ok_or_else(|| Error::Backend {
            operation: "stage the merge".to_string(),
            message: "the staging path is not UTF-8".to_string(),
        })?;
        ops::jj_ok(
            self.runner(),
            &self.root,
            &[
                "workspace",
                "add",
                "--name",
                &name,
                "-r",
                base.as_str(),
                path_text,
            ],
        )?;
        ops::jj_ok(
            self.runner(),
            &path,
            &["new", branch.as_str(), "-m", "litterbox staging: theirs"],
        )?;
        let theirs = ops::commit_id(self.runner(), &path, "@")?;
        ops::jj_ok(
            self.runner(),
            &path,
            &["new", base.as_str(), "-m", "litterbox staging: ours"],
        )?;
        ops::jj_ok(
            self.runner(),
            &path,
            &["restore", "--from", sandbox_tip.as_str()],
        )?;
        let ours = ops::commit_id(self.runner(), &path, "@")?;
        ops::jj_ok(
            self.runner(),
            &path,
            &["new", &theirs, &ours, "-m", "litterbox staging: merge"],
        )?;
        let conflicts = ops::conflicts(self.runner(), &path, "@")?
            .into_iter()
            .map(|(conflicted, _)| conflicted)
            .collect();
        Ok(Staged {
            path,
            branch,
            conflicts,
        })
    }

    fn finish(&self, workspace: &Workspace) -> Result<Finished, Error> {
        let _guard = self.lock()?;
        let sandbox = sandbox_of(workspace);
        let path = clone::reconcile(&self.root, sandbox);
        if !path.is_dir() {
            return Err(Error::Backend {
                operation: "finish the merge".to_string(),
                message: format!("no staging workspace at {}", path.display()),
            });
        }
        if !ops::conflicts(self.runner(), &path, "@")?.is_empty() {
            return Err(Error::Backend {
                operation: "finish the merge".to_string(),
                message: "the staging workspace has unresolved paths".to_string(),
            });
        }
        let merged = ops::commit_id(self.runner(), &path, "@")?;
        let tip = self.tip(workspace)?;
        if !self.is_ancestor(&tip, &Revision::new(&merged))? {
            return Err(Error::Backend {
                operation: "finish the merge".to_string(),
                message: format!(
                    "the staged revision {merged} does not descend from {}",
                    tip.as_str()
                ),
            });
        }
        let reference = format!("refs/heads/{}", workspace.branch().as_str());
        self.update_shared_ref(&reference, &merged, tip.as_str())?;
        let name = staging_name(sandbox);
        let _ = ops::jj_ok(self.runner(), &self.root, &["workspace", "forget", &name]);
        let _ = std::fs::remove_dir_all(&path);
        Ok(Finished::Landed {
            branch: Revision::new(merged),
        })
    }

    fn discard_stage(&self, workspace: &Workspace) -> Result<(), Error> {
        let _guard = self.lock()?;
        let sandbox = sandbox_of(workspace);
        let path = clone::reconcile(&self.root, sandbox);
        let name = staging_name(sandbox);
        let _ = ops::jj_ok(self.runner(), &self.root, &["workspace", "forget", &name]);
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        }
        Ok(())
    }

    fn staging(&self, workspace: &Workspace) -> Option<PathBuf> {
        let path = clone::reconcile(&self.root, sandbox_of(workspace));
        path.is_dir().then_some(path)
    }

    fn conflict_sides(
        &self,
        revision: &Revision,
        path: &Path,
        _base: Option<&Revision>,
    ) -> Result<ConflictSides, Error> {
        let (base, ours, theirs) =
            ops::conflict_sides(self.runner(), &self.root, revision.as_str())?;
        let base = match base {
            Some(tree) if path_has(self.runner(), &self.root, &tree, path)? => {
                Some(TreeId::new(tree))
            }
            _ => None,
        };
        Ok(ConflictSides {
            base,
            ours: TreeId::new(ours),
            theirs: TreeId::new(theirs),
        })
    }

    fn resolve(&self, _revision: &Revision, _paths: &[PathBuf]) -> Result<Revision, Error> {
        Err(unsupported("resolve"))
    }

    fn abort(&self, _revision: &Revision) -> Result<(), Error> {
        Err(unsupported("abort"))
    }

    fn history(&self, workspace: &Workspace) -> Result<Vec<HistoryStep>, Error> {
        let _guard = self.lock()?;
        history::read(self.runner(), &self.root, workspace.branch().as_str())
    }

    fn restore(&self, workspace: &Workspace, revision: &Revision) -> Result<Restored, Error> {
        let _guard = self.lock()?;
        restore::restore(self, workspace, sandbox_of(workspace), revision)
    }

    fn restore_preflight(&self, workspace: &Workspace, revision: &Revision) -> Result<(), Error> {
        restore::preflight(self, workspace, sandbox_of(workspace), revision).map(|_| ())
    }

    fn export(&self) -> Result<(), Error> {
        Ok(())
    }
}

#[cfg(test)]
impl JjVcs {
    /// Build a backend over an explicit clone, for tests without the data dir.
    pub(crate) fn open_at(root: PathBuf, host: PathBuf) -> Result<Self, SandboxError> {
        Self::open_at_root(root, host, None)
    }

    /// Attach a runner for deterministic fault injection.
    pub(crate) fn with_runner(mut self, runner: Arc<dyn CommandRunner>) -> Self {
        self.runner = runner;
        self
    }

    /// Attach a config string for tests that do not go through `open`.
    pub(crate) fn with_config(mut self, config: Option<String>) -> Self {
        self.config = config;
        self
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tempfile::TempDir;

    use super::JjVcs;
    use crate::process::SystemRunner;
    use crate::vcs::{Revision, Vcs, Workspace};

    fn runner() -> SystemRunner {
        super::system_runner()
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
                    line.split('\t').next().is_some_and(|names| {
                        names.split_whitespace().any(|name| name == self.branch)
                    })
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
                    .current_dir(
                        cwd.ok_or_else(|| "the race needs a working directory".to_string())?,
                    )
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
                let output =
                    crate::process::CommandRunner::run(&self.inner, program, args, env, cwd)?;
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
        let path = super::ops::jj(&runner(), &vcs.root, &["config", "path", "--repo"])
            .expect("config path");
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
        let written =
            std::fs::read_to_string(vcs.workspace("demo").join("file.txt")).expect("read");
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
                .contains(&super::staging_name("demo"))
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

        let value =
            super::ops::jj(&runner(), &root, &["config", "get", "ui.color"]).expect("config");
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
        let saved_ref = super::sandbox_ref("demo");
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
        let current = super::sandbox_ref("demo");
        let legacy = super::legacy_sandbox_ref("demo");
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
        let paths = super::raw_paths(b"a\tb.txt\0c\n.txt\0");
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

        super::copy_tree(from.path(), to.path()).expect("copy");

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
                        super::synced_ref("demo"),
                        base.clone(),
                    ],
                ),
                _ => (
                    "git",
                    vec![
                        "update-ref".to_string(),
                        super::sandbox_ref("demo"),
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
                format!("refs/heads/{}", super::branch_name("demo")),
                super::synced_ref("demo"),
                super::sandbox_ref("demo"),
            ] {
                assert!(
                    super::ops::git(&runner(), &root, &["rev-parse", "--verify", &reference])
                        .is_err(),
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
        assert!(registrations.contains(&super::staging_name("demo")));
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
        assert!(!registrations.contains(&super::staging_name("demo")));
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

        let url = super::ops::git(&runner(), host.path(), &["remote", "get-url", "litterbox"])
            .expect("url");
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
}
