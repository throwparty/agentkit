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
#[cfg(test)]
mod tests;
