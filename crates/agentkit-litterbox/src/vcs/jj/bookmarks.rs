//! Reconciling jj bookmarks with the shared Git refs, and the repo config.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::vcs::Error;

use super::JjVcs;
use super::ops;

impl JjVcs {
    /// Import Git's authoritative refs and verify that every shared bookmark
    /// names the same single revision. A missing, conflicted, or stale jj view
    /// fails closed instead of being overwritten by a later bookmark mutation.
    pub(super) fn sync_bookmarks(&self) -> Result<(), Error> {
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


    /// Apply the per-repo config string the clone includes.
    ///
    /// jj keeps a repository's config under the user's config directory, keyed
    /// by repository id. Unchanged bytes return without the config lock or a
    /// validation subprocess. Changed or removed settings are replaced under
    /// the shared config lock.
    pub(super) fn apply_config(&self) -> Result<(), Error> {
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
        crate::vcs::config::replace_locked::<Error>(
            &path.with_extension("litterbox.config.lock"),
            &path,
            desired,
            crate::vcs::config::ReplacePolicy::IfChanged,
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
}
