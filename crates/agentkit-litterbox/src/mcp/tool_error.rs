//! The tool failures the MCP surface reports.

use rmcp::ErrorData as McpError;

use super::error::map_contract;
use crate::sandbox::contract::{Error, Execution};

/// The tool that produced a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tool {
    Ls,
    Read,
    Write,
    Patch,
    Bash,
    Glob,
    Grep,
}

/// Why a tool failed, independent of which tool it was.
#[derive(Debug)]
pub(super) enum ToolFailure {
    Sandbox(Error),
    NotFound { path: String },
    PermissionDenied { path: String },
    Failed { path: String, message: String },
    InvalidPattern { pattern: String, message: String },
    InvalidPatch { source: String },
    PatchRead { path: String, source: String },
    PatchWrite { path: String, source: String },
    PatchApply { path: String, source: String },
}

/// One tool failure: the tool that raised it and what went wrong.
#[derive(Debug)]
pub(super) struct ToolError {
    pub(super) tool: Tool,
    pub(super) failure: ToolFailure,
}

impl ToolError {
    pub(super) fn sandbox(tool: Tool, error: Error) -> Self {
        Self {
            tool,
            failure: ToolFailure::Sandbox(error),
        }
    }

    pub(super) fn classify(tool: Tool, path: &str, result: &Execution) -> Self {
        let stderr = result.stderr.trim();
        let stdout = result.stdout.trim();
        let message = if !stderr.is_empty() { stderr } else { stdout };
        let failure = if message.contains("No such file or directory") {
            ToolFailure::NotFound {
                path: path.to_string(),
            }
        } else if message.contains("Permission denied") {
            ToolFailure::PermissionDenied {
                path: path.to_string(),
            }
        } else if message.is_empty() {
            ToolFailure::Failed {
                path: path.to_string(),
                message: format!("exit code {}", result.exit_code),
            }
        } else {
            ToolFailure::Failed {
                path: path.to_string(),
                message: message.to_string(),
            }
        };
        Self { tool, failure }
    }

    pub(super) fn invalid_pattern(tool: Tool, pattern: &str, message: impl Into<String>) -> Self {
        Self {
            tool,
            failure: ToolFailure::InvalidPattern {
                pattern: pattern.to_string(),
                message: message.into(),
            },
        }
    }

    pub(super) fn invalid_patch(source: impl Into<String>) -> Self {
        Self {
            tool: Tool::Patch,
            failure: ToolFailure::InvalidPatch {
                source: source.into(),
            },
        }
    }

    /// A failure reading the file a patch applies to.
    ///
    /// A sandbox failure keeps its structure so it reaches `map_contract`'s
    /// redaction and retry classification; only a file-level failure is
    /// rendered here.
    pub(super) fn patch_read(path: &str, error: ToolError) -> Self {
        Self {
            tool: Tool::Patch,
            failure: match error.failure {
                ToolFailure::Sandbox(error) => ToolFailure::Sandbox(error),
                failure => ToolFailure::PatchRead {
                    path: path.to_string(),
                    source: format!("{failure:?}"),
                },
            },
        }
    }

    /// A failure writing the file a patch applies to.
    pub(super) fn patch_write(path: &str, error: ToolError) -> Self {
        Self {
            tool: Tool::Patch,
            failure: match error.failure {
                ToolFailure::Sandbox(error) => ToolFailure::Sandbox(error),
                failure => ToolFailure::PatchWrite {
                    path: path.to_string(),
                    source: format!("{failure:?}"),
                },
            },
        }
    }

    pub(super) fn patch_apply(path: &str, source: impl Into<String>) -> Self {
        Self {
            tool: Tool::Patch,
            failure: ToolFailure::PatchApply {
                path: path.to_string(),
                source: source.into(),
            },
        }
    }

    pub(super) fn into_mcp(self) -> McpError {
        match self.failure {
            ToolFailure::Sandbox(error) => map_contract(error),
            ToolFailure::NotFound { path } => {
                let noun = if self.tool == Tool::Read {
                    "file not found"
                } else {
                    "path not found"
                };
                McpError::invalid_params(format!("{noun}: {path}"), None)
            }
            ToolFailure::PermissionDenied { path } => {
                McpError::invalid_params(format!("permission denied: {path}"), None)
            }
            ToolFailure::Failed { path, message } => {
                let prefix = match self.tool {
                    Tool::Ls => "failed to list",
                    Tool::Read => "failed to read",
                    Tool::Write => "failed to write",
                    Tool::Glob => "glob failed for",
                    Tool::Grep => "grep failed for",
                    Tool::Patch | Tool::Bash => "failed",
                };
                McpError::internal_error(format!("{prefix} {path}: {message}"), None)
            }
            ToolFailure::InvalidPattern { pattern, message } => {
                let kind = if self.tool == Tool::Glob {
                    "glob"
                } else {
                    "grep"
                };
                McpError::invalid_params(
                    format!("invalid {kind} pattern '{pattern}': {message}"),
                    None,
                )
            }
            ToolFailure::InvalidPatch { source } => {
                McpError::invalid_params(format!("invalid patch: {source}"), None)
            }
            ToolFailure::PatchRead { path, source } => McpError::internal_error(
                format!("failed to read file {path} for patching: {source}"),
                None,
            ),
            ToolFailure::PatchWrite { path, source } => McpError::internal_error(
                format!("failed to write patched file {path}: {source}"),
                None,
            ),
            ToolFailure::PatchApply { path, source } => {
                McpError::internal_error(format!("failed to apply patch to {path}: {source}"), None)
            }
        }
    }
}
