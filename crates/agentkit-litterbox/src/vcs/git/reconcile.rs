//! The host commands: report the divergence and stage the merge.
//!
//! These run the `git` binary because libgit2 cannot merge with an explicit
//! base or write a conflicted working tree with markers. Every command runs
//! with an empty hooks path.

use std::path::{Path, PathBuf};

use crate::process::CommandOutput;
use crate::vcs::{Error as VcsError, Finished, Report, Revision, Staged};

/// Where a sandbox's staging worktree lives.
pub(crate) fn worktree_path(root: &Path, project: &str, sandbox: &str) -> PathBuf {
    root.join(project).join(sandbox)
}

/// Run `git` in `repo` with hooks disabled.
fn git(repo: &Path, args: &[&str]) -> Result<CommandOutput, VcsError> {
    git_with(repo, &[], args)
}

fn git_with(
    repo: &Path,
    identity: &[(&str, &str)],
    args: &[&str],
) -> Result<CommandOutput, VcsError> {
    let hooks = tempfile::tempdir().map_err(VcsError::Io)?;
    let mut command = vec![
        "-C".to_string(),
        repo.display().to_string(),
        "-c".to_string(),
        format!("core.hooksPath={}", hooks.path().display()),
    ];
    for (key, value) in identity {
        command.extend(["-c".to_string(), format!("{key}={value}")]);
    }
    command.extend(args.iter().map(|arg| (*arg).to_string()));
    crate::vcs::git_common::command::run(None, &command).map_err(|error| VcsError::Backend {
        operation: "run git".to_string(),
        message: format!("could not run git: {error}"),
    })
}

/// The identity a synthetic commit is authored with.
///
/// The repository's configured identity is preferred, as it is for the
/// snapshots and restores libgit2 writes. A host with no identity configured,
/// such as a CI runner, falls back to Litterbox rather than failing the
/// resolution.
fn identity(repo: &Path) -> (String, String) {
    let litterbox = || ("Litterbox".to_string(), "noreply@example.com".to_string());
    let Ok(repository) = git2::Repository::open(repo) else {
        return litterbox();
    };
    match repository.signature() {
        Ok(signature) => {
            let name = signature.name().unwrap_or("").trim();
            let email = signature.email().unwrap_or("").trim();
            if name.is_empty() || email.is_empty() {
                litterbox()
            } else {
                (name.to_string(), email.to_string())
            }
        }
        Err(_) => litterbox(),
    }
}

/// Run `git` with an explicit author and committer identity.
fn git_as(repo: &Path, name: &str, email: &str, args: &[&str]) -> Result<CommandOutput, VcsError> {
    git_with(repo, &[("user.name", name), ("user.email", email)], args)
}

fn failed(operation: &str, output: &CommandOutput) -> VcsError {
    VcsError::Backend {
        operation: operation.to_string(),
        message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
    }
}

fn text(output: &CommandOutput) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Create the conflicted merge revision for a sandbox and report it.
///
/// The first parent is the sandbox branch, so the sides read `ours` from the
/// sandbox and `theirs` from the shared branch. The tree comes from
/// `merge-tree`, which writes markers without needing a worktree.
pub(crate) fn begin(
    repo: &Path,
    base: &Revision,
    ours: &Revision,
    theirs: &Revision,
) -> Result<Revision, VcsError> {
    let merged = git(
        repo,
        &[
            "merge-tree",
            "--write-tree",
            &format!("--merge-base={}", base.as_str()),
            ours.as_str(),
            theirs.as_str(),
        ],
    )?;
    let stdout = String::from_utf8_lossy(&merged.stdout);
    let tree = stdout.lines().next().unwrap_or_default().trim().to_string();
    if tree.is_empty() {
        return Err(failed("create the conflict tree", &merged));
    }
    let (name, email) = identity(repo);
    let commit = git_as(
        repo,
        &name,
        &email,
        &[
            "commit-tree",
            &tree,
            "-p",
            ours.as_str(),
            "-p",
            theirs.as_str(),
            "-m",
            "litterbox: resolve the divergence",
        ],
    )?;
    if !commit.success() {
        return Err(failed("create the conflict revision", &commit));
    }
    Ok(Revision::new(text(&commit)))
}

/// The conflicted paths in a committed tree, read from its markers.
///
/// Git has no conflicted commit, so a marker tree is the only evidence that a
/// conflict reached history. A region opens at `<<<<<<<`, and `|||||||` marks a
/// common base. The scan is the safety net behind the host staging path.
pub(crate) fn marker_conflicts(
    repo: &Path,
    revision: &str,
    base: Option<&str>,
) -> Result<Vec<crate::vcs::Conflict>, VcsError> {
    // List the paths with markers first, NUL-delimited so a colon in a path
    // is not a field separator, then scan each file's content through `show`.
    let listed = git(
        repo,
        &[
            "grep",
            "--no-color",
            "-z",
            "-l",
            "-I",
            "-E",
            r"^(<<<<<<<|\|\|\|\|\|\|\|)",
            revision,
            "--",
            ".",
        ],
    )?;
    if !listed.success() && listed.status != 1 {
        return Err(failed("scan the revision for conflict markers", &listed));
    }

    let mut found: Vec<crate::vcs::Conflict> = Vec::new();
    for record in listed.stdout.split(|byte| *byte == 0) {
        if record.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(record);
        let Some((_, path)) = text.split_once(':') else {
            continue;
        };
        // A path the grep listed exists in the revision. If it cannot be read,
        // its marker count is unknown: refusing is the only safe answer, since
        // treating it as clean would let a restore skip the conflict.
        let shown = git(repo, &["show", &format!("{revision}:{path}")]).map_err(|error| {
            VcsError::Backend {
                operation: "read a conflicted path".to_string(),
                message: format!("{path}: {error}"),
            }
        })?;
        if !shown.success() {
            return Err(VcsError::Backend {
                operation: "read a conflicted path".to_string(),
                message: format!("{path}: {}", shown.stderr_text().trim()),
            });
        }
        let content = String::from_utf8_lossy(&shown.stdout);
        let hunks = content
            .lines()
            .filter(|line| line.starts_with("<<<<<<<"))
            .count();
        if hunks == 0 {
            continue;
        }
        // The base is available when the path exists in the tree the conflict
        // was built against. A diff3 marker is a presentation choice.
        let base = base.is_some_and(|base| {
            git(repo, &["cat-file", "-e", &format!("{base}:{path}")])
                .is_ok_and(|output| output.success())
        });
        found.push(crate::vcs::Conflict {
            path: PathBuf::from(path),
            hunks,
            sides: 2,
            base,
        });
    }
    Ok(found)
}

/// The conflict paths in a `merge-tree` result.
fn conflict_paths(stdout: &str) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for line in stdout.lines() {
        let Some((meta, path)) = line.split_once('\t') else {
            continue;
        };
        let stage = meta.split_whitespace().last();
        if matches!(stage, Some("1" | "2" | "3"))
            && !paths.iter().any(|seen| seen == Path::new(path))
        {
            paths.push(PathBuf::from(path));
        }
    }
    paths
}

/// Report the divergence without writing a ref or a checkout file.
pub(crate) fn report(
    repo: &Path,
    synced: &Revision,
    branch: &Revision,
    sandbox: &Revision,
    reflog: String,
    worktree: Option<PathBuf>,
) -> Result<Report, VcsError> {
    let base = format!("--merge-base={}", synced.as_str());
    let output = git(
        repo,
        &[
            "merge-tree",
            "--write-tree",
            &base,
            branch.as_str(),
            sandbox.as_str(),
        ],
    )?;

    let conflicts = match output.status {
        0 => Vec::new(),
        1 => conflict_paths(&String::from_utf8_lossy(&output.stdout)),
        _ => return Err(failed("report the divergence", &output)),
    };

    Ok(Report {
        base: synced.clone(),
        branch: branch.clone(),
        sandbox: Some(sandbox.clone()),
        conflicts,
        worktree,
        reflog: Some(reflog),
        next: None,
    })
}

/// Create the staging worktree and stop with the conflict in place.
pub(crate) fn stage(
    repo: &Path,
    path: &Path,
    synced: &Revision,
    branch: &Revision,
    sandbox: &Revision,
    temp_branch: &str,
) -> Result<Staged, VcsError> {
    if path.exists() {
        return Err(VcsError::Backend {
            operation: "stage the merge".to_string(),
            message: format!(
                "a staging worktree already exists at {}; finish or discard it first",
                path.display()
            ),
        });
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(VcsError::Io)?;
    }
    let path_text = path.to_str().ok_or_else(|| VcsError::Backend {
        operation: "stage the merge".to_string(),
        message: "the staging path is not UTF-8".to_string(),
    })?;

    let added = git(
        repo,
        &[
            "worktree",
            "add",
            "-b",
            temp_branch,
            path_text,
            branch.as_str(),
        ],
    )?;
    if !added.success() {
        return Err(failed("create the staging worktree", &added));
    }

    let result = stage_in(path, synced, branch, sandbox);
    if result.is_err() {
        let _ = git(repo, &["worktree", "remove", "--force", path_text]);
        let _ = git(repo, &["branch", "-D", temp_branch]);
    }
    result
}

fn stage_in(
    path: &Path,
    synced: &Revision,
    branch: &Revision,
    sandbox: &Revision,
) -> Result<Staged, VcsError> {
    let merge_base = format!("--merge-base={}", synced.as_str());
    let merged = git(
        path,
        &[
            "merge-tree",
            "--write-tree",
            &merge_base,
            branch.as_str(),
            sandbox.as_str(),
        ],
    )?;
    match merged.status {
        // A clean content merge: write its tree into the worktree. `read-tree
        // -m` below only knows tree/index merges and would leave stages for
        // edits that merge cleanly.
        0 => {
            let tree = String::from_utf8_lossy(&merged.stdout)
                .lines()
                .next()
                .unwrap_or_default()
                .trim()
                .to_string();
            let written = git(path, &["read-tree", "-u", "--reset", &tree])?;
            if !written.success() {
                return Err(failed("write the merged tree", &written));
            }
        }
        // Genuine conflicts: populate index stages and the conflicted working
        // tree so the user can resolve them.
        1 => {
            let merged = git(
                path,
                &[
                    "read-tree",
                    "-m",
                    synced.as_str(),
                    branch.as_str(),
                    sandbox.as_str(),
                ],
            )?;
            if !merged.success() {
                return Err(failed("merge the sandbox branch", &merged));
            }

            let checked_out = git(path, &["checkout", "--conflict=merge", "--", "."])?;
            if !checked_out.success() {
                return Err(failed("write the conflicted working tree", &checked_out));
            }
        }
        _ => return Err(failed("merge the sandbox branch", &merged)),
    }

    let git_dir = git(path, &["rev-parse", "--git-dir"])?;
    if !git_dir.success() {
        return Err(failed("find the worktree git dir", &git_dir));
    }
    let git_dir = PathBuf::from(text(&git_dir));
    let git_dir = if git_dir.is_absolute() {
        git_dir
    } else {
        path.join(git_dir)
    };
    std::fs::write(
        git_dir.join("MERGE_HEAD"),
        format!("{}\n", sandbox.as_str()),
    )
    .map_err(VcsError::Io)?;
    std::fs::write(
        git_dir.join("MERGE_MSG"),
        "litterbox: merge the sandbox branch\n",
    )
    .map_err(VcsError::Io)?;

    let unmerged = git(path, &["diff", "--name-only", "--diff-filter=U"])?;
    if !unmerged.success() {
        return Err(failed("list the conflicts", &unmerged));
    }
    let conflicts = String::from_utf8_lossy(&unmerged.stdout)
        .lines()
        .map(PathBuf::from)
        .collect();

    Ok(Staged {
        path: path.to_path_buf(),
        branch: branch.clone(),
        conflicts,
    })
}

/// Whether any worktree holds `refs/heads/<branch>`.
fn worktree_holds(repo: &Path, branch: &str) -> Result<bool, VcsError> {
    let output = git(repo, &["worktree", "list", "--porcelain"])?;
    if !output.success() {
        return Err(failed("list worktrees", &output));
    }
    let wanted = format!("branch refs/heads/{branch}");
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line.trim() == wanted))
}

/// Finish a staged merge.
pub(crate) fn finish(
    repo: &Path,
    path: &Path,
    branch: &str,
    branch_tip: &Revision,
    sandbox_tip: &Revision,
    temp_branch: &str,
) -> Result<Finished, VcsError> {
    if !path.is_dir() {
        return Err(VcsError::Backend {
            operation: "finish the merge".to_string(),
            message: format!("no staging worktree at {}", path.display()),
        });
    }
    let path_text = path.to_str().ok_or_else(|| VcsError::Backend {
        operation: "finish the merge".to_string(),
        message: "the staging path is not UTF-8".to_string(),
    })?;

    let status = git(path, &["status", "--porcelain"])?;
    if !status.success() {
        return Err(failed("read the staging worktree", &status));
    }
    let unmerged = git(path, &["diff", "--name-only", "--diff-filter=U"])?;
    if !unmerged.success() {
        return Err(failed("read the staging worktree", &unmerged));
    }
    if !status.stdout.is_empty() || !unmerged.stdout.is_empty() {
        return Err(VcsError::Backend {
            operation: "finish the merge".to_string(),
            message: "the staging worktree has uncommitted or unresolved paths".to_string(),
        });
    }

    let head = git(path, &["rev-parse", "HEAD"])?;
    if !head.success() {
        return Err(failed("read the merge commit", &head));
    }
    let head = text(&head);

    // `status --porcelain` can be empty while MERGE_HEAD is still present, for
    // example when the chosen tree equals the branch's original tree. Reject
    // that, and require a real merge commit whose first parent is the branch
    // and whose second is the sandbox revision captured at staging.
    let merge_head = git(path, &["rev-parse", "-q", "--verify", "MERGE_HEAD"])?;
    if merge_head.success() {
        return Err(VcsError::Backend {
            operation: "finish the merge".to_string(),
            message: "the staging worktree still has an unfinished merge".to_string(),
        });
    }
    let first_parent = git(path, &["rev-parse", "HEAD^1"])?;
    if !first_parent.success() || text(&first_parent) != branch_tip.as_str() {
        return Err(VcsError::Backend {
            operation: "finish the merge".to_string(),
            message: format!(
                "the staged commit's first parent is not the shared branch tip {branch_tip}"
            ),
        });
    }
    let second_parent = git(path, &["rev-parse", "HEAD^2"])?;
    if !second_parent.success() || text(&second_parent) != sandbox_tip.as_str() {
        return Err(VcsError::Backend {
            operation: "finish the merge".to_string(),
            message: format!(
                "the staged commit's second parent is not the sandbox revision {sandbox_tip}"
            ),
        });
    }

    if head != branch_tip.as_str() {
        let contains = git(
            repo,
            &["merge-base", "--is-ancestor", branch_tip.as_str(), &head],
        )?;
        if !contains.success() {
            return Err(VcsError::Backend {
                operation: "finish the merge".to_string(),
                message: format!("the merge commit {head} does not descend from {branch_tip}"),
            });
        }
    }

    if head != branch_tip.as_str() && worktree_holds(repo, branch)? {
        return Ok(Finished::Deferred {
            command: format!("git merge --ff-only {head}"),
        });
    }

    if head != branch_tip.as_str() {
        let moved = git(
            repo,
            &[
                "update-ref",
                &format!("refs/heads/{branch}"),
                &head,
                branch_tip.as_str(),
            ],
        )?;
        if !moved.success() {
            return Err(failed("move the branch", &moved));
        }
    }

    let _ = git(repo, &["worktree", "remove", path_text]);
    let _ = git(repo, &["branch", "-D", temp_branch]);

    Ok(Finished::Landed {
        branch: Revision::new(head),
    })
}

/// Remove a staging worktree and its temporary branch.
pub(crate) fn discard(repo: &Path, path: &Path, temp_branch: &str) -> Result<(), VcsError> {
    if let Some(path) = path.to_str()
        && path_is_dir(path)
    {
        let _ = git(repo, &["worktree", "remove", "--force", path]);
    }
    let _ = git(repo, &["branch", "-D", temp_branch]);
    let _ = git(repo, &["worktree", "prune"]);
    Ok(())
}

fn path_is_dir(path: &str) -> bool {
    Path::new(path).is_dir()
}
