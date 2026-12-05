//! The `Vcs` implementation. It is the only place a sandbox's jj operations
//! are reached through the contract; the concerns behind it are separate
//! modules.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::sandbox::contract::{BindingSupport, SnapshotSelector};
use crate::vcs::git_common::IgnoreFiles;
use crate::vcs::{
    Begun, Capabilities, Conflict, ConflictModel, ConflictSides, Error, ExportSupport, Finished,
    HistoryStep, Merge, Prepared, Report, Restored, Revision, Staged, TreeId, Vcs, Workspace,
};

use super::backend::JjVcs;
use super::conflicts::merge_conflicts;
use super::refs::{branch_name, sandbox_of, synced_ref};
use super::tree::{SelectAll, copy_tree, path_has, raw_paths, tree_from_dir, tree_from_dir_seeded};
use super::workspaces::staging_name;
use super::{clone, history, ops, restore};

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
            self.delete_refs(sandbox);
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
        self.delete_refs(sandbox);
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

fn unsupported(operation: &str) -> Error {
    Error::Unsupported {
        operation: operation.to_string(),
        backend: "jj".to_string(),
        primitive: "the jj backend".to_string(),
        reason: "the jj backend does not expose this operation".to_string(),
        remedy: "use the git backend".to_string(),
    }
}
