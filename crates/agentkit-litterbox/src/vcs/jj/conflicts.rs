//! What a merge would conflict on, read from the clone via Git.

use std::path::{Path, PathBuf};

use crate::process::CommandRunner;
use crate::vcs::{Error, Revision};

use super::ops;

pub(super) fn merge_conflicts(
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

pub(super) fn parse_conflict_paths(stdout: &str) -> Vec<PathBuf> {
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
