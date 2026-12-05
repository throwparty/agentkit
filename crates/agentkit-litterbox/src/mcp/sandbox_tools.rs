//! The file and command tools implemented inside a sandbox.

use std::path::Path;

use glob::{MatchOptions, Pattern};

use crate::orchestrator::SandboxIo;
use crate::orchestrator::outcome::Performed;
use crate::sandbox::contract::{Error, Execution};

use super::tool_error::{Tool, ToolError};

#[allow(clippy::result_large_err)]
pub(super) async fn ls_in_sandbox<P: SandboxIo + ?Sized>(
    io: &P,
    name: &str,
    path: &str,
    recursive: bool,
) -> Result<Performed<Vec<String>>, ToolError> {
    let workspace = io
        .workspace(name)
        .await
        .map_err(|error| ToolError::sandbox(Tool::Ls, error))?;
    let sandbox_path = resolve_sandbox_path(&workspace, path);
    let script = if recursive {
        format!("find {} -mindepth 1 -print", shell_escape(&sandbox_path))
    } else {
        format!("ls -1A {}", shell_escape(&sandbox_path))
    };
    let command = script_argv(io, name, Tool::Ls, script).await?;
    let performed = exec_in_sandbox(io, name, &command)
        .await
        .map_err(|error| ToolError::sandbox(Tool::Ls, error))?;
    if performed.value.exit_code != 0 {
        return Err(ToolError::classify(
            Tool::Ls,
            &sandbox_path,
            &performed.value,
        ));
    }
    Ok(performed.map(|result| parse_ls_output(&result.stdout, &sandbox_path, recursive)))
}

pub(super) fn parse_ls_output(output: &str, base: &str, recursive: bool) -> Vec<String> {
    let mut entries: Vec<String> = output
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.is_empty())
        .map(|line| {
            if recursive {
                if let Some(stripped) = line.strip_prefix(base) {
                    stripped.strip_prefix('/').unwrap_or(stripped).to_string()
                } else {
                    line.to_string()
                }
            } else {
                line.to_string()
            }
        })
        .collect();
    entries.sort();
    entries
}
#[allow(clippy::result_large_err)]
pub(super) async fn read_in_sandbox<P: SandboxIo + ?Sized>(
    io: &P,
    name: &str,
    path: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<Performed<String>, ToolError> {
    let workspace = io
        .workspace(name)
        .await
        .map_err(|error| ToolError::sandbox(Tool::Read, error))?;
    let sandbox_path = resolve_sandbox_path(&workspace, path);
    let command = script_argv(
        io,
        name,
        Tool::Read,
        format!("cat -- {}", shell_escape(&sandbox_path)),
    )
    .await?;
    let performed = exec_in_sandbox(io, name, &command)
        .await
        .map_err(|error| ToolError::sandbox(Tool::Read, error))?;
    if performed.value.exit_code != 0 {
        return Err(ToolError::classify(
            Tool::Read,
            &sandbox_path,
            &performed.value,
        ));
    }
    Ok(performed.map(|result| slice_content(&result.stdout, offset, limit)))
}

#[allow(clippy::result_large_err)]
pub(super) async fn write_in_sandbox<P: SandboxIo + ?Sized>(
    io: &P,
    name: &str,
    path: &str,
    content: &str,
) -> Result<Performed<()>, ToolError> {
    let workspace = io
        .workspace(name)
        .await
        .map_err(|error| ToolError::sandbox(Tool::Write, error))?;
    let sandbox_path = resolve_sandbox_path(&workspace, path);
    let command = script_argv(
        io,
        name,
        Tool::Write,
        format!(
            "printf %s {} > {}",
            shell_escape(content),
            shell_escape(&sandbox_path)
        ),
    )
    .await?;
    let performed = exec_in_sandbox(io, name, &command)
        .await
        .map_err(|error| ToolError::sandbox(Tool::Write, error))?;
    if performed.value.exit_code != 0 {
        return Err(ToolError::classify(
            Tool::Write,
            &sandbox_path,
            &performed.value,
        ));
    }
    Ok(performed.map(|_| ()))
}

#[allow(clippy::result_large_err)]
pub(super) async fn patch_in_sandbox<P: SandboxIo + ?Sized>(
    io: &P,
    name: &str,
    path: &str,
    diff: &str,
) -> Result<Performed<()>, ToolError> {
    // Read current file content
    let read = read_in_sandbox(io, name, path, None, None)
        .await
        .map_err(|error| ToolError::patch_read(path, error))?;
    let recovery = read.recovery;
    let original_content = read.value;

    // Parse and apply patch using diffy
    let patch = diffy::Patch::from_str(diff)
        .map_err(|error| ToolError::invalid_patch(error.to_string()))?;

    let patched_content = diffy::apply(&original_content, &patch)
        .map_err(|error| ToolError::patch_apply(path, error.to_string()))?;

    // Write patched content back
    let written = write_in_sandbox(io, name, path, &patched_content)
        .await
        .map_err(|error| ToolError::patch_write(path, error))?;

    Ok(written.map(|_| ()).or_recovery(recovery))
}

#[allow(clippy::result_large_err)]
pub(super) async fn bash_in_sandbox<P: SandboxIo + ?Sized>(
    io: &P,
    name: &str,
    command: &str,
    workdir: Option<&str>,
    timeout: Option<u64>,
) -> Result<Performed<Execution>, ToolError> {
    let workspace = io
        .workspace(name)
        .await
        .map_err(|error| ToolError::sandbox(Tool::Bash, error))?;
    let shell = io
        .shell(name)
        .await
        .map_err(|error| ToolError::sandbox(Tool::Bash, error))?;
    let script = build_bash_script(command, workdir, timeout, &workspace, &shell);
    let mut argv = shell;
    argv.push(script);
    exec_in_sandbox(io, name, &argv)
        .await
        .map_err(|error| ToolError::sandbox(Tool::Bash, error))
}

/// The script the sandbox's shell evaluates, with the timeout applied by the
/// same shell the sandbox runs.
pub(super) fn build_bash_script(
    command: &str,
    workdir: Option<&str>,
    timeout: Option<u64>,
    workspace: &str,
    shell: &[String],
) -> String {
    let command = if let Some(workdir) = workdir {
        let sandbox_path = resolve_sandbox_path(workspace, workdir);
        format!("cd {} && {}", shell_escape(&sandbox_path), command)
    } else {
        command.to_string()
    };

    if let Some(timeout) = timeout {
        let shell = shell
            .iter()
            .map(|argument| shell_word(argument))
            .collect::<Vec<_>>()
            .join(" ");
        format!("timeout {}s {} {}", timeout, shell, shell_escape(&command))
    } else {
        command
    }
}

/// A shell word that needs no quoting is left alone; anything else is escaped.
pub(super) fn shell_word(value: &str) -> String {
    let plain = !value.is_empty()
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || matches!(character, '_' | '-' | '.' | '/' | '+' | ':' | '=' | '~')
        });
    if plain {
        value.to_string()
    } else {
        shell_escape(value)
    }
}

pub(super) async fn exec_in_sandbox<P: SandboxIo + ?Sized>(
    io: &P,
    name: &str,
    command: &[String],
) -> Result<Performed<Execution>, Error> {
    io.exec(name, command).await
}

/// A script for the sandbox's own shell.
///
/// The backend mounts that shell into the sandbox, so a tool that runs a script
/// asks for it rather than assuming `sh -c` resolves there.
#[allow(clippy::result_large_err)]
pub(super) async fn script_argv<P: SandboxIo + ?Sized>(
    io: &P,
    name: &str,
    tool: Tool,
    script: String,
) -> Result<Vec<String>, ToolError> {
    let mut argv = io
        .shell(name)
        .await
        .map_err(|error| ToolError::sandbox(tool, error))?;
    argv.push(script);
    Ok(argv)
}

pub(super) fn resolve_sandbox_path(workspace: &str, path: &str) -> String {
    if path.starts_with('/') {
        path.to_string()
    } else {
        format!("{workspace}/{path}")
    }
}

pub(super) fn shell_escape(value: &str) -> String {
    let mut escaped = String::from("'");
    for ch in value.chars() {
        if ch == '\'' {
            escaped.push_str("'\"'\"'");
        } else {
            escaped.push(ch);
        }
    }
    escaped.push('\'');
    escaped
}

pub(super) fn slice_content(content: &str, offset: Option<usize>, limit: Option<usize>) -> String {
    let start = offset.unwrap_or(0);
    let max = limit.unwrap_or(usize::MAX);
    if max == 0 {
        return String::new();
    }

    let mut result = String::new();
    for (index, segment) in content.split_inclusive('\n').enumerate() {
        if index >= start {
            if index - start >= max {
                break;
            }
            result.push_str(segment);
        }
    }
    result
}

#[allow(clippy::result_large_err)]
pub(super) async fn glob_in_sandbox<P: SandboxIo + ?Sized>(
    io: &P,
    name: &str,
    pattern: &str,
    base_path: Option<&str>,
) -> Result<Performed<Vec<String>>, ToolError> {
    let workspace = io
        .workspace(name)
        .await
        .map_err(|error| ToolError::sandbox(Tool::Glob, error))?;
    let base = base_path
        .map(|path| resolve_sandbox_path(&workspace, path))
        .unwrap_or_else(|| workspace.clone());
    let command = script_argv(
        io,
        name,
        Tool::Glob,
        format!("find {} -mindepth 1 -print", shell_escape(&base)),
    )
    .await?;
    let performed = exec_in_sandbox(io, name, &command)
        .await
        .map_err(|error| ToolError::sandbox(Tool::Glob, error))?;
    if performed.value.exit_code != 0 {
        return Err(ToolError::classify(Tool::Glob, &base, &performed.value));
    }

    let pattern_is_absolute = Path::new(pattern).is_absolute();
    let pattern = Pattern::new(pattern)
        .map_err(|error| ToolError::invalid_pattern(Tool::Glob, pattern, error.to_string()))?;
    let options = MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: false,
    };

    let mut entries = Vec::new();
    for entry in parse_find_output(&performed.value.stdout) {
        let relative = strip_base_prefix(&entry, &base);
        let candidate = if pattern_is_absolute {
            entry.as_str()
        } else {
            relative.as_str()
        };
        if pattern.matches_with(candidate, options) {
            let display = if pattern_is_absolute { entry } else { relative };
            entries.push(display);
        }
    }

    entries.sort();
    Ok(performed.map(|_| entries))
}

pub(super) fn parse_find_output(output: &str) -> Vec<String> {
    output
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.is_empty())
        .map(|line| line.to_string())
        .collect()
}

pub(super) fn strip_base_prefix(path: &str, base: &str) -> String {
    if let Some(stripped) = path.strip_prefix(base) {
        stripped.strip_prefix('/').unwrap_or(stripped).to_string()
    } else {
        path.to_string()
    }
}

#[allow(clippy::result_large_err)]
pub(super) async fn grep_in_sandbox<P: SandboxIo + ?Sized>(
    io: &P,
    name: &str,
    pattern: &str,
    path: &str,
    include: Option<&str>,
) -> Result<Performed<Vec<String>>, ToolError> {
    let workspace = io
        .workspace(name)
        .await
        .map_err(|error| ToolError::sandbox(Tool::Grep, error))?;
    let sandbox_path = resolve_sandbox_path(&workspace, path);
    let command = script_argv(
        io,
        name,
        Tool::Grep,
        build_grep_command(pattern, &sandbox_path, include),
    )
    .await?;
    let performed = exec_in_sandbox(io, name, &command)
        .await
        .map_err(|error| ToolError::sandbox(Tool::Grep, error))?;
    if performed.value.exit_code == 0 {
        return Ok(performed.map(|result| parse_grep_output(&result.stdout)));
    }
    if performed.value.exit_code == 1 && performed.value.stderr.trim().is_empty() {
        return Ok(performed.map(|_| Vec::new()));
    }
    Err(classify_grep_failure(
        &sandbox_path,
        pattern,
        &performed.value,
    ))
}

pub(super) fn build_grep_command(pattern: &str, path: &str, include: Option<&str>) -> String {
    let mut parts = vec!["grep".to_string(), "-R".to_string(), "-n".to_string()];
    if let Some(include) = include {
        parts.push(format!("--include={}", shell_escape(include)));
    }
    parts.push("--".to_string());
    parts.push(shell_escape(pattern));
    parts.push(shell_escape(path));
    parts.join(" ")
}

#[allow(clippy::result_large_err)]
pub(super) fn classify_grep_failure(path: &str, pattern: &str, result: &Execution) -> ToolError {
    let stderr = result.stderr.trim();
    let stdout = result.stdout.trim();
    let message = if !stderr.is_empty() { stderr } else { stdout };
    if message.contains("Unmatched") || message.contains("Invalid") {
        ToolError::invalid_pattern(Tool::Grep, pattern, message.to_string())
    } else {
        ToolError::classify(Tool::Grep, path, result)
    }
}

pub(super) fn parse_grep_output(output: &str) -> Vec<String> {
    output
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.is_empty())
        .map(|line| line.to_string())
        .collect()
}
