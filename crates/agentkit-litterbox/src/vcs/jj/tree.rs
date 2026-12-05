//! Trees: staging a directory into the clone's object database, and copying
//! one tree over another.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::process::CommandRunner;
use crate::sandbox::contract::SnapshotSelector;
use crate::vcs::{Error, TreeId};

use super::ops;

/// Whether `tree` in the clone holds `path`.
pub(super) fn path_has(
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
pub(super) fn raw_paths(bytes: &[u8]) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStringExt;

    bytes
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| PathBuf::from(std::ffi::OsString::from_vec(path.to_vec())))
        .collect()
}

/// Selects every path in the full-content pass.
pub(super) struct SelectAll;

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
pub(super) fn tree_from_dir(
    runner: &dyn CommandRunner,
    root: &Path,
    dir: &Path,
) -> Result<TreeId, Error> {
    tree_from_dir_seeded(runner, root, dir, None)
}

/// The tree a directory produces, optionally starting from `seed`'s entries.
///
/// A bound workspace can contain files tracked in the saved revision that
/// `.gitignore` now matches. jj keeps them, so an empty temporary index would
/// report the clean workspace as dirty.
pub(super) fn tree_from_dir_seeded(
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

pub(super) fn copy_tree(from: &Path, to: &Path) -> Result<(), Error> {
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
    /// Create `relative` beneath `root`, replacing links in any component.
    ///
    /// `symlink_metadata` does not follow the final component but does follow
    /// intermediate ones, so a link at any depth would carry a later create
    /// outside the workspace. Walk from the trusted root instead.
    fn ensure_directory(root: &Path, relative: &Path) -> Result<(), Error> {
        let mut path = root.to_path_buf();
        for component in relative.components() {
            path.push(component);
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
                Ok(_) => {
                    remove_entry(&path)?;
                    std::fs::create_dir(&path).map_err(Error::Io)?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir(&path).map_err(Error::Io)?;
                }
                Err(error) => return Err(Error::Io(error)),
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    walk(from, Path::new(""), &mut files)?;
    let keep: std::collections::HashSet<PathBuf> =
        files.iter().map(|(_, rel)| rel.clone()).collect();
    for (source, rel) in &files {
        let target = to.join(rel);
        if let Some(parent) = rel.parent() {
            ensure_directory(to, parent)?;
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
