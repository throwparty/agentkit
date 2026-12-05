//! The subprocess driver: run `jj` and `git` and read their facts.
//!
//! jj 0.47 is already installed; `jj-lib` has no stable API, so the backend
//! speaks the command line. Facts come from templates and `rev-parse`, never
//! from parsing a human display.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::process::{CommandOutput, CommandRunner};
use crate::vcs::Error;

/// The oldest jj this backend speaks to.
const MINIMUM: (u32, u32) = (0, 40);
/// Structured output is bounded and rejected, never parsed, at the cap.
const STRUCTURED_LIMIT: usize = 1024 * 1024;
/// Captured diagnostics retain the same bounded prefix as sandbox exec.
const DIAGNOSTIC_LIMIT: usize = 4096;

/// Run a command through the caller's bounded runner.
pub(super) fn output(
    runner: &dyn CommandRunner,
    program: &str,
    cwd: &Path,
    args: &[&str],
    env: Option<&BTreeMap<String, String>>,
) -> Result<CommandOutput, Error> {
    let args_owned: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    let output = runner
        .run_captured(
            program,
            &args_owned,
            env,
            Some(cwd),
            STRUCTURED_LIMIT,
            DIAGNOSTIC_LIMIT,
        )
        .map_err(|error| Error::Backend {
            operation: format!("run {program}"),
            message: format!("could not run {program}: {error}"),
        })?;
    if output.stdout_truncated {
        return Err(Error::Backend {
            operation: format!("{program} {}", args.join(" ")),
            message: format!(
                "stdout exceeded the {STRUCTURED_LIMIT}-byte fact limit; refusing to parse truncated output"
            ),
        });
    }
    Ok(output)
}

fn run(
    runner: &dyn CommandRunner,
    program: &str,
    cwd: &Path,
    args: &[&str],
) -> Result<CommandOutput, Error> {
    output(runner, program, cwd, args, None)
}

pub(super) fn checked(operation: &str, output: &CommandOutput) -> Result<(), Error> {
    if output.success() {
        return Ok(());
    }
    Err(Error::Backend {
        operation: operation.to_string(),
        message: output.stderr_text().trim().to_string(),
    })
}

fn text(output: &CommandOutput) -> String {
    output.stdout_text().trim().to_string()
}

/// Run a jj command and return its trimmed stdout.
pub fn jj(runner: &dyn CommandRunner, cwd: &Path, args: &[&str]) -> Result<String, Error> {
    let output = run(runner, "jj", cwd, args)?;
    checked(&format!("jj {}", args.join(" ")), &output)?;
    Ok(text(&output))
}

/// Run a jj command and discard its stdout.
pub fn jj_ok(runner: &dyn CommandRunner, cwd: &Path, args: &[&str]) -> Result<(), Error> {
    let output = run(runner, "jj", cwd, args)?;
    checked(&format!("jj {}", args.join(" ")), &output)
}

/// Run a git command and return its trimmed stdout.
pub fn git(runner: &dyn CommandRunner, cwd: &Path, args: &[&str]) -> Result<String, Error> {
    let output = run(runner, "git", cwd, args)?;
    checked(&format!("git {}", args.join(" ")), &output)?;
    Ok(text(&output))
}

/// Run a git command and return its stdout bytes unchanged.
///
/// Diff and listing commands use NUL-delimited output so exotic path bytes
/// survive; converting through a `String` would quote or replace them.
pub fn git_raw(runner: &dyn CommandRunner, cwd: &Path, args: &[&str]) -> Result<Vec<u8>, Error> {
    let output = run(runner, "git", cwd, args)?;
    checked(&format!("git {}", args.join(" ")), &output)?;
    Ok(output.stdout)
}

/// Move a ref only if it still points at `expected`.
pub fn git_update_ref(
    runner: &dyn CommandRunner,
    cwd: &Path,
    reference: &str,
    new: &str,
    expected: &str,
) -> Result<(), Error> {
    let output = run(
        runner,
        "git",
        cwd,
        &["update-ref", reference, new, expected],
    )?;
    if output.success() {
        return Ok(());
    }
    let stderr = output.stderr_text();
    if stderr.contains("cannot lock ref") || stderr.contains("is at") {
        return Err(Error::Raced);
    }
    Err(Error::Backend {
        operation: format!("git update-ref {reference}"),
        message: stderr.trim().to_string(),
    })
}

/// The commit id a revset resolves to.
pub fn commit_id(runner: &dyn CommandRunner, cwd: &Path, revset: &str) -> Result<String, Error> {
    jj(
        runner,
        cwd,
        &["log", "--no-graph", "-r", revset, "-T", "commit_id"],
    )
}

/// The tree id of a revision, through the clone's Git backend.
pub fn tree_id(runner: &dyn CommandRunner, cwd: &Path, revision: &str) -> Result<String, Error> {
    git(runner, cwd, &["rev-parse", &format!("{revision}^{{tree}}")])
}

/// The content of one path inside a tree, through the clone's Git backend.
///
/// A path the tree does not hold answers `None`; other failures are propagated.
pub fn blob(
    runner: &dyn CommandRunner,
    cwd: &Path,
    tree: &str,
    path: &str,
) -> Result<Option<Vec<u8>>, Error> {
    let spec = format!("{tree}:{path}");
    let output = run(runner, "git", cwd, &["show", &spec])?;
    if output.success() {
        return Ok(Some(output.stdout));
    }
    let stderr = output.stderr_text();
    let missing = stderr.contains("does not exist in")
        || stderr.contains("exists on disk, but not in")
        || stderr.contains("not found in");
    if missing {
        return Ok(None);
    }
    Err(Error::Backend {
        operation: format!("read {spec}"),
        message: stderr.trim().to_string(),
    })
}

/// The trees of the first parent, the second parent and their merge base.
///
/// The first parent is the sandbox side. A revision that is not a merge has no
/// sides to report. Parents without a merge base legitimately have no base.
pub fn conflict_sides(
    runner: &dyn CommandRunner,
    cwd: &Path,
    revision: &str,
) -> Result<(Option<String>, String, String), Error> {
    let ours = git(
        runner,
        cwd,
        &["rev-parse", &format!("{revision}^1^{{tree}}")],
    )?;
    let theirs = git(
        runner,
        cwd,
        &["rev-parse", &format!("{revision}^2^{{tree}}")],
    )?;
    let merged_base = run(
        runner,
        "git",
        cwd,
        &[
            "merge-base",
            &format!("{revision}^1"),
            &format!("{revision}^2"),
        ],
    )?;
    let base = if merged_base.success() {
        let commit = text(&merged_base);
        Some(git(
            runner,
            cwd,
            &["rev-parse", &format!("{commit}^{{tree}}")],
        )?)
    } else if merged_base.status == 1 && merged_base.stderr_text().trim().is_empty() {
        None
    } else {
        return Err(Error::Backend {
            operation: format!("find the merge base for {revision}"),
            message: merged_base.stderr_text().trim().to_string(),
        });
    };
    Ok((base, ours, theirs))
}

/// The conflicted paths a revision carries, with their side counts.
///
/// jj exits non-zero and says "No conflicts found" when the revision is clean,
/// which is not an error. Each line reads `path    N-sided conflict`.
pub fn conflicts(
    runner: &dyn CommandRunner,
    cwd: &Path,
    revision: &str,
) -> Result<Vec<(PathBuf, usize)>, Error> {
    let output = run(
        runner,
        "jj",
        cwd,
        &["--ignore-working-copy", "resolve", "--list", "-r", revision],
    )?;
    if !output.success() {
        let stderr = output.stderr_text();
        if stderr.contains("No conflicts found") {
            return Ok(Vec::new());
        }
        return Err(Error::Backend {
            operation: format!("jj resolve --list -r {revision}"),
            message: stderr.trim().to_string(),
        });
    }
    let stdout = output.stdout_text();
    let mut conflicts = Vec::new();
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (path, rest) = match line.rsplit_once("  ") {
            Some((path, rest)) => (path.trim_end(), rest),
            None => (line, ""),
        };
        conflicts.push((PathBuf::from(path), sides(rest)));
    }
    Ok(conflicts)
}

/// The side count from the words after the path, defaulting to two.
fn sides(rest: &str) -> usize {
    rest.split(|character: char| !character.is_ascii_digit())
        .find(|digits| !digits.is_empty())
        .and_then(|digits| digits.parse().ok())
        .unwrap_or(2)
}

/// The number of conflict regions a path holds in a revision.
///
/// jj materialises the markers for `jj file show`, so a region is a line that
/// opens a conflict. Failure to read the path fails the whole listing.
pub fn conflict_regions(
    runner: &dyn CommandRunner,
    cwd: &Path,
    revision: &str,
    path: &Path,
) -> Result<usize, Error> {
    let path_text = path.to_str().ok_or_else(|| Error::Backend {
        operation: "read conflict regions".to_string(),
        message: "the conflicted path is not UTF-8".to_string(),
    })?;
    let output = run(
        runner,
        "jj",
        cwd,
        &[
            "--ignore-working-copy",
            "file",
            "show",
            "-r",
            revision,
            path_text,
        ],
    )?;
    checked(
        &format!("read conflict regions in {}", path.display()),
        &output,
    )?;
    Ok(output
        .stdout_text()
        .lines()
        .filter(|line| line.starts_with("<<<<<<<"))
        .count())
}

/// Registered jj workspace names. Roots are deliberately not rendered: jj
/// returns an error placeholder for a registration whose directory is gone.
pub fn workspaces(runner: &dyn CommandRunner, cwd: &Path) -> Result<Vec<String>, Error> {
    let output = jj(
        runner,
        cwd,
        &[
            "--ignore-working-copy",
            "workspace",
            "list",
            "-T",
            "name ++ \"\\n\"",
        ],
    )?;
    Ok(output
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect())
}

fn parse_version(text: &str) -> Option<(u32, u32)> {
    let raw = text.split_whitespace().last()?;
    let mut parts = raw.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    Some((major, minor))
}

/// Check the `jj` on PATH is present and new enough.
pub fn probe(runner: &dyn CommandRunner, cwd: &Path) -> Result<(), Error> {
    let output = run(runner, "jj", cwd, &["--version"])?;
    if !output.success() {
        return Err(Error::Backend {
            operation: "probe jj".to_string(),
            message: "the jj binary is not usable".to_string(),
        });
    }
    let version = text(&output);
    match parse_version(&version) {
        Some(found) if found >= MINIMUM => Ok(()),
        Some(found) => Err(Error::Backend {
            operation: "probe jj".to_string(),
            message: format!(
                "jj {}.{} is older than the required {}.{}",
                found.0, found.1, MINIMUM.0, MINIMUM.1
            ),
        }),
        None => Err(Error::Backend {
            operation: "probe jj".to_string(),
            message: format!("could not read the jj version from '{version}'"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use tempfile::TempDir;

    use crate::process::{CommandOutput, CommandRunner, SystemRunner};

    fn runner() -> SystemRunner {
        SystemRunner::with_budgets(Duration::from_secs(30), Duration::from_secs(60))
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
    fn facts_come_from_the_clone() {
        let host = repository();
        let data = TempDir::new().expect("data");
        let root = data.path().join("project");
        super::super::clone::ensure(&runner(), &root, host.path()).expect("clone");

        let base = super::commit_id(&runner(), &root, "@-").expect("commit id");
        assert_eq!(base.len(), 40, "{base}");

        let tree = super::tree_id(&runner(), &root, &base).expect("tree id");
        assert_eq!(tree.len(), 40, "{tree}");

        assert!(
            super::conflicts(&runner(), &root, &base)
                .expect("clean")
                .is_empty(),
            "a clean revision has no conflicted paths"
        );

        super::probe(&runner(), &root).expect("the installed jj is new enough");
    }

    #[test]
    fn the_version_parses() {
        assert_eq!(super::parse_version("jj 0.47.1"), Some((0, 47)));
        assert_eq!(super::parse_version("jj 1.2.0"), Some((1, 2)));
        assert_eq!(super::parse_version("nonsense"), None);
    }

    struct Scripted(Result<CommandOutput, String>);

    impl CommandRunner for Scripted {
        fn run(
            &self,
            _program: &str,
            _args: &[String],
            _env: Option<&std::collections::BTreeMap<String, String>>,
            _cwd: Option<&Path>,
        ) -> Result<CommandOutput, String> {
            self.0.clone()
        }
    }

    #[test]
    fn probe_reports_missing_unusable_old_and_malformed_jj_versions() {
        let cases = vec![
            (
                Scripted(Err("jj is not installed".to_string())),
                "run jj",
                "not installed",
            ),
            (
                Scripted(Ok(CommandOutput {
                    status: 1,
                    ..CommandOutput::default()
                })),
                "probe jj",
                "not usable",
            ),
            (
                Scripted(Ok(CommandOutput {
                    status: 0,
                    stdout: b"jj 0.39.9".to_vec(),
                    ..CommandOutput::default()
                })),
                "probe jj",
                "older than the required 0.40",
            ),
            (
                Scripted(Ok(CommandOutput {
                    status: 0,
                    stdout: b"nonsense".to_vec(),
                    ..CommandOutput::default()
                })),
                "probe jj",
                "could not read the jj version",
            ),
        ];
        for (runner, expected_operation, diagnostic) in cases {
            let error = super::probe(&runner, Path::new("."))
                .expect_err("the prerequisite failure is reported");
            match error {
                crate::vcs::Error::Backend { operation, message } => {
                    assert_eq!(operation, expected_operation);
                    assert!(message.contains(diagnostic), "{message}");
                }
                other => panic!("unexpected probe error: {other:?}"),
            }
        }
    }

    #[test]
    fn the_side_count_parses() {
        assert_eq!(super::sides("2-sided conflict"), 2);
        assert_eq!(super::sides("3-sided conflict"), 3);
        assert_eq!(super::sides(""), 2);
    }

    struct Truncated;

    impl CommandRunner for Truncated {
        fn run(
            &self,
            _program: &str,
            _args: &[String],
            _env: Option<&std::collections::BTreeMap<String, String>>,
            _cwd: Option<&Path>,
        ) -> Result<CommandOutput, String> {
            Ok(CommandOutput {
                status: 0,
                stdout: b"partial".to_vec(),
                stdout_truncated: true,
                ..CommandOutput::default()
            })
        }
    }

    #[test]
    fn truncated_structured_output_is_rejected() {
        let error = super::git(&Truncated, Path::new("."), &["rev-parse", "HEAD"])
            .expect_err("partial facts are not parsed");
        assert!(error.to_string().contains("truncated"), "{error}");
    }

    fn jj(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("jj")
            .current_dir(dir)
            .args(args)
            .status()
            .expect("jj runs");
        assert!(status.success(), "jj {args:?}");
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

    #[test]
    fn a_conflicted_revision_reports_its_sides_and_regions() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        jj(root, &["git", "init", "--colocate", "."]);
        jj(root, &["config", "set", "--repo", "user.name", "Test"]);
        jj(
            root,
            &["config", "set", "--repo", "user.email", "test@example.com"],
        );

        std::fs::write(root.join("file.txt"), numbered("base")).expect("write");
        jj(root, &["describe", "-m", "base"]);
        let base = super::commit_id(&runner(), root, "@").expect("base id");

        jj(root, &["new", &base, "-m", "theirs"]);
        std::fs::write(root.join("file.txt"), numbered("theirs")).expect("write");
        let theirs = super::commit_id(&runner(), root, "@").expect("theirs id");

        jj(root, &["new", &base, "-m", "ours"]);
        std::fs::write(root.join("file.txt"), numbered("ours")).expect("write");
        let ours = super::commit_id(&runner(), root, "@").expect("ours id");

        jj(root, &["new", &theirs, &ours, "-m", "merge"]);
        let merge = super::commit_id(&runner(), root, "@").expect("merge id");

        let conflicts = super::conflicts(&runner(), root, &merge).expect("conflicts");
        assert_eq!(conflicts.len(), 1, "{conflicts:?}");
        assert_eq!(conflicts[0].0, Path::new("file.txt"));
        assert_eq!(conflicts[0].1, 2, "both sides changed the same regions");
        assert_eq!(
            super::conflict_regions(&runner(), root, &merge, &conflicts[0].0).expect("regions"),
            2,
            "each side rewrote two regions"
        );
    }
}
