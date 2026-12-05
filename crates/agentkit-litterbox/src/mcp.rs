use glob::{MatchOptions, Pattern};
use rmcp::{
    ErrorData as McpError, ServerHandler, ServiceExt,
    handler::server::tool::ToolRouter,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
    transport::stdio,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

#[cfg(test)]
use glob::glob as glob_paths;
#[cfg(test)]
use std::fs;
#[cfg(test)]
use std::io;
#[cfg(test)]
use std::path::PathBuf;

mod docs;
mod error;

use crate::config_loader;
use crate::orchestrator::outcome::{Performed, Recovery, SourceStatus, WorkspaceBlock};
use crate::orchestrator::{RecordedSource, SandboxIo, Sandboxes};
use crate::sandbox::contract::{Error, Execution, Forward, SandboxRecord};

use docs::TOOL_DOCS;
use error::{map_config, map_contract};

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SandboxCreateArgs {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ReadArgs {
    pub sandbox: String,
    pub path: String,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
    /// Read one side of a conflicted path: base, ours or theirs.
    #[serde(default)]
    pub side: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct WriteArgs {
    pub sandbox: String,
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct PatchArgs {
    pub sandbox: String,
    pub path: String,
    pub diff: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct BashArgs {
    pub sandbox: String,
    pub command: String,
    pub workdir: Option<String>,
    pub timeout: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct LsArgs {
    pub sandbox: String,
    pub path: String,
    pub recursive: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct GlobArgs {
    pub sandbox: String,
    pub pattern: String,
    pub path: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct GrepArgs {
    pub sandbox: String,
    pub pattern: String,
    pub path: String,
    pub include: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SandboxReconcileArgs {
    /// Name of the sandbox to reconcile
    pub sandbox: String,
    /// What to do: begin, finish or abandon
    #[serde(default)]
    pub action: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SandboxStatusArgs {
    /// Name of the sandbox to report on
    pub sandbox: String,
}

type RecordLookup = dyn Fn(&crate::config::Config, &str) -> Result<Option<RecordedSource>, crate::domain::SandboxError>
    + Send
    + Sync;
type OpenRecorded = dyn Fn(crate::config::Config, RecordedSource) -> Result<Sandboxes, crate::domain::SandboxError>
    + Send
    + Sync;
type OpenSelected =
    dyn Fn(crate::config::Config) -> Result<Sandboxes, crate::domain::SandboxError> + Send + Sync;

pub struct SandboxServer {
    tool_router: ToolRouter<Self>,
    startup: std::sync::OnceLock<Startup>,
    projects: Mutex<HashMap<RecordedSource, Arc<Sandboxes>>>,
    opening: Mutex<()>,
    record_lookup: std::sync::Arc<RecordLookup>,
    open_recorded: std::sync::Arc<OpenRecorded>,
    open_selected: std::sync::Arc<OpenSelected>,
}

/// What the server reads once at startup.
struct Startup {
    config: crate::config::Config,
    project: std::sync::OnceLock<Arc<Sandboxes>>,
}

impl Default for SandboxServer {
    fn default() -> Self {
        Self::new()
    }
}

#[tool_router]
impl SandboxServer {
    pub fn new() -> Self {
        Self {
            tool_router: Self::tool_router(),
            startup: std::sync::OnceLock::new(),
            projects: Mutex::new(HashMap::new()),
            opening: Mutex::new(()),
            record_lookup: std::sync::Arc::new(crate::orchestrator::recorded_tool),
            open_recorded: std::sync::Arc::new(crate::compose::open_recorded),
            open_selected: std::sync::Arc::new(crate::compose::open),
        }
    }

    #[cfg(test)]
    fn with_record_hooks(
        mut self,
        record_lookup: std::sync::Arc<RecordLookup>,
        open_recorded: std::sync::Arc<OpenRecorded>,
    ) -> Self {
        self.record_lookup = record_lookup;
        self.open_recorded = open_recorded;
        self
    }

    #[cfg(test)]
    fn with_open_selected(mut self, open_selected: std::sync::Arc<OpenSelected>) -> Self {
        self.open_selected = open_selected;
        self
    }

    /// The configuration, read once for the life of the server.
    fn startup(&self) -> Result<&Startup, McpError> {
        let startup = if let Some(startup) = self.startup.get() {
            startup
        } else {
            let startup = build_startup()?;
            let _ = self.startup.set(startup);
            tracing::info!(
                "the MCP server reads project and local configuration and consent once at startup; \
                 restart it after changing either file"
            );
            self.startup.get().expect("just set")
        };
        Ok(startup)
    }

    fn projects(
        &self,
    ) -> Result<MutexGuard<'_, HashMap<RecordedSource, Arc<Sandboxes>>>, McpError> {
        self.projects
            .lock()
            .map_err(|_| McpError::internal_error("the MCP project cache lock is poisoned", None))
    }

    fn opening(&self) -> Result<MutexGuard<'_, ()>, McpError> {
        self.opening
            .lock()
            .map_err(|_| McpError::internal_error("the MCP project opener lock is poisoned", None))
    }

    fn selected_project(&self, startup: &Startup) -> Result<Arc<Sandboxes>, McpError> {
        if let Some(project) = startup.project.get() {
            let mut projects = self.projects()?;
            return Ok(projects
                .entry(project.source().clone())
                .or_insert_with(|| Arc::clone(project))
                .clone());
        }

        let _opening = self.opening()?;
        if let Some(project) = startup.project.get() {
            let mut projects = self.projects()?;
            return Ok(projects
                .entry(project.source().clone())
                .or_insert_with(|| Arc::clone(project))
                .clone());
        }
        let project = (self.open_selected)(startup.config.clone())
            .map(Arc::new)
            .map_err(|error| map_contract(error.into()))?;
        let source = project.source().clone();
        let project = self.projects()?.entry(source).or_insert(project).clone();
        let _ = startup.project.set(Arc::clone(&project));
        Ok(project)
    }

    /// The cached orchestrator for a named sandbox's complete recorded source.
    fn project_for(&self, sandbox: &str) -> Result<Arc<Sandboxes>, McpError> {
        let startup = self.startup()?;
        let Some(source) = (self.record_lookup)(&startup.config, sandbox)
            .map_err(|error| map_contract(error.into()))?
        else {
            return self.selected_project(startup);
        };
        let cached = { self.projects()?.get(&source).cloned() };
        if let Some(project) = cached {
            return Ok(project);
        }

        // Serialise composition without holding the cache lock, then recheck:
        // another caller may have populated this source while we waited.
        let _opening = self.opening()?;
        let cached = { self.projects()?.get(&source).cloned() };
        if let Some(project) = cached {
            return Ok(project);
        }
        let project = (self.open_recorded)(startup.config.clone(), source.clone())
            .map(Arc::new)
            .map_err(|error| map_contract(error.into()))?;
        let mut projects = self.projects()?;
        Ok(projects.entry(source).or_insert(project).clone())
    }

    #[tool(
        name = "sandbox-create",
        description = "Create a new sandbox based on the current repository HEAD"
    )]
    async fn sandbox_create(
        &self,
        Parameters(args): Parameters<SandboxCreateArgs>,
    ) -> Result<CallToolResult, McpError> {
        let project = self.project_for(&args.name)?;
        let performed = project.create(&args.name).await.map_err(map_contract)?;
        let block = performed.block();
        let (payload, block) = enrich_created(&project, performed.value, block).await;
        let content = ContentBlock::json(payload)
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;
        success_with_recovery(content, performed.recovery, block)
    }

    #[tool(
        name = "sandbox-ports",
        description = "Get forwarded ports for a sandbox"
    )]
    async fn sandbox_ports(
        &self,
        Parameters(args): Parameters<SandboxPortsArgs>,
    ) -> Result<CallToolResult, McpError> {
        let project = self.project_for(&args.sandbox)?;
        let forwarded_ports = project
            .forwards(&args.sandbox)
            .await
            .map_err(map_contract)?;
        let response = SandboxPortsResponse {
            name: args.sandbox.clone(),
            forwarded_ports,
        };
        let content = ContentBlock::json(response)
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;
        let status = project
            .source_status(&args.sandbox)
            .await
            .map_err(map_contract)?;
        success_with_recovery(content, None, Some(WorkspaceBlock::from_status(status)))
    }

    #[tool(
        name = "sandbox-status",
        description = "Report a sandbox's source state and the conflicts it carries"
    )]
    async fn sandbox_status(
        &self,
        Parameters(args): Parameters<SandboxStatusArgs>,
    ) -> Result<CallToolResult, McpError> {
        let project = self.project_for(&args.sandbox)?;
        let status = project
            .source_status(&args.sandbox)
            .await
            .map_err(map_contract)?;
        let block = WorkspaceBlock::from_status(status.clone());
        let content = ContentBlock::json(sanitise_status(status))
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;
        success_with_recovery(content, None, Some(block))
    }

    #[tool(
        name = "sandbox-reconcile",
        description = "Begin, finish or abandon a conflict resolution in the sandbox"
    )]
    async fn sandbox_reconcile(
        &self,
        Parameters(args): Parameters<SandboxReconcileArgs>,
    ) -> Result<CallToolResult, McpError> {
        let project = self.project_for(&args.sandbox)?;
        let action = args.action.clone().unwrap_or_else(|| "begin".to_string());
        let performed = match action.as_str() {
            "begin" => project.begin_resolution(&args.sandbox).await,
            "finish" => project.finish_resolution(&args.sandbox).await,
            "abandon" => project.abandon_resolution(&args.sandbox).await,
            other => {
                return Err(McpError::invalid_params(
                    format!("unknown action '{other}'; use begin, finish or abandon"),
                    None,
                ));
            }
        }
        .map_err(map_contract)?;
        let mut block = performed.block();
        if block.is_none() {
            block = project
                .source_status(&args.sandbox)
                .await
                .ok()
                .map(WorkspaceBlock::from_status);
        }
        let resolved = performed.value;
        let response = serde_json::json!({
            "sandbox": args.sandbox,
            "action": action,
            "state": if resolved.conflicts.is_empty() { "clean" } else { "conflicted" },
            "synced": resolved.synced.as_str(),
            "conflicts": resolved.conflicts.iter().map(|conflict| serde_json::json!({
                "path": conflict.path,
                "hunks": conflict.hunks,
                "sides": conflict.sides,
                "base": conflict.base,
            })).collect::<Vec<_>>(),
            "dropped_from_ours": resolved.dropped_from_ours,
            "dropped_from_theirs": resolved.dropped_from_theirs,
        });
        let content = ContentBlock::json(response)
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;
        success_with_recovery(content, performed.recovery, block)
    }

    #[tool(
        name = "read",
        description = "Read a file from the sandbox, or one side of a conflicted path"
    )]
    async fn read(
        &self,
        Parameters(args): Parameters<ReadArgs>,
    ) -> Result<CallToolResult, McpError> {
        let project = self.project_for(&args.sandbox)?;
        if let Some(side) = &args.side {
            let content = project
                .read_side(&args.sandbox, &args.path, side)
                .await
                .map_err(map_contract)?;
            let slice = slice_content(&content, args.offset, args.limit);
            let status = project
                .source_status(&args.sandbox)
                .await
                .map_err(map_contract)?;
            return success_with_recovery(
                ContentBlock::text(slice),
                None,
                Some(WorkspaceBlock::from_status(status)),
            );
        }
        let performed = read_in_sandbox(
            &*project,
            &args.sandbox,
            &args.path,
            args.offset,
            args.limit,
        )
        .await
        .map_err(ToolError::into_mcp)?;
        let block = performed.block();
        success_with_recovery(
            ContentBlock::text(performed.value),
            performed.recovery,
            block,
        )
    }

    #[tool(name = "write", description = "Write a file into the sandbox")]
    async fn write(
        &self,
        Parameters(args): Parameters<WriteArgs>,
    ) -> Result<CallToolResult, McpError> {
        let project = self.project_for(&args.sandbox)?;
        let performed = write_in_sandbox(&*project, &args.sandbox, &args.path, &args.content)
            .await
            .map_err(ToolError::into_mcp)?;
        let snapshot_error = performed.recording_error().map(str::to_string);
        let block = performed.block();
        mutation_result(snapshot_error, performed.recovery, block)
    }

    #[tool(
        name = "patch",
        description = "Apply a unified diff inside the sandbox"
    )]
    async fn patch(
        &self,
        Parameters(args): Parameters<PatchArgs>,
    ) -> Result<CallToolResult, McpError> {
        let project = self.project_for(&args.sandbox)?;
        let performed = patch_in_sandbox(&*project, &args.sandbox, &args.path, &args.diff)
            .await
            .map_err(ToolError::into_mcp)?;
        let snapshot_error = performed.recording_error().map(str::to_string);
        let block = performed.block();
        mutation_result(snapshot_error, performed.recovery, block)
    }

    #[tool(
        name = "bash",
        description = "Execute a shell command inside the sandbox"
    )]
    async fn bash(
        &self,
        Parameters(args): Parameters<BashArgs>,
    ) -> Result<CallToolResult, McpError> {
        let project = self.project_for(&args.sandbox)?;
        let performed = bash_in_sandbox(
            &*project,
            &args.sandbox,
            &args.command,
            args.workdir.as_deref(),
            args.timeout,
        )
        .await
        .map_err(ToolError::into_mcp)?;
        let block = performed.block();
        let recording_error = performed.recording_error().map(str::to_string);
        let recovery = performed.recovery;
        let result = performed.value;
        let payload = command_payload(&result, recording_error)?;
        let content = ContentBlock::json(&payload)
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;
        success_with_recovery(content, recovery, block)
    }

    #[tool(name = "ls", description = "List directory entries")]
    async fn ls(&self, Parameters(args): Parameters<LsArgs>) -> Result<CallToolResult, McpError> {
        let recursive = args.recursive.unwrap_or(false);
        let project = self.project_for(&args.sandbox)?;
        let performed = ls_in_sandbox(&*project, &args.sandbox, &args.path, recursive)
            .await
            .map_err(ToolError::into_mcp)?;
        let block = performed.block();
        let content = ContentBlock::json(performed.value)
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;
        success_with_recovery(content, performed.recovery, block)
    }

    #[tool(name = "glob", description = "Find files matching a glob pattern")]
    async fn glob(
        &self,
        Parameters(args): Parameters<GlobArgs>,
    ) -> Result<CallToolResult, McpError> {
        let project = self.project_for(&args.sandbox)?;
        let performed = glob_in_sandbox(
            &*project,
            &args.sandbox,
            &args.pattern,
            args.path.as_deref(),
        )
        .await
        .map_err(ToolError::into_mcp)?;
        let block = performed.block();
        let content = ContentBlock::json(performed.value)
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;
        success_with_recovery(content, performed.recovery, block)
    }

    #[tool(name = "grep", description = "Search file contents for a pattern")]
    async fn grep(
        &self,
        Parameters(args): Parameters<GrepArgs>,
    ) -> Result<CallToolResult, McpError> {
        let project = self.project_for(&args.sandbox)?;
        let performed = grep_in_sandbox(
            &*project,
            &args.sandbox,
            &args.pattern,
            &args.path,
            args.include.as_deref(),
        )
        .await
        .map_err(ToolError::into_mcp)?;
        let block = performed.block();
        let content = ContentBlock::json(performed.value)
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;
        success_with_recovery(content, performed.recovery, block)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for SandboxServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions("Litterbox sandbox management")
    }
}

pub fn generate_mcp_docs() -> String {
    let mut output = String::from("# 🤖 MCP tools\n\n");

    let mut tools = TOOL_DOCS.to_vec();
    tools.sort_by(|a, b| a.name.cmp(b.name));

    for tool in tools {
        output.push_str(&format!("## `{}`\n\n", tool.name));
        output.push_str(tool.description);
        output.push_str("\n\n");

        if tool.params.is_empty() {
            output.push_str("Parameters: none\n\n");
            continue;
        }

        output.push_str("Parameters:\n\n");
        for param in tool.params {
            let requirement = if param.required {
                "required"
            } else {
                "optional"
            };
            output.push_str(&format!(
                "- `{}` ({}, {}) {}\n",
                param.name, param.type_name, requirement, param.description
            ));
        }
        output.push('\n');
    }

    output.push_str(&crate::docgen::mcp_section());
    output
}

pub async fn run_stdio(backend: Option<String>) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(backend) = backend {
        let _ = BACKEND_OVERRIDE.set(backend);
    }
    let service = SandboxServer::new().serve(stdio()).await.inspect_err(|e| {
        eprintln!("Error starting MCP server: {e}");
    })?;
    service.waiting().await?;
    Ok(())
}

fn build_startup() -> Result<Startup, McpError> {
    let mut config = config_loader::load_final().map_err(map_config)?;
    if let Some(backend) = backend_override() {
        config.backend = Some(backend);
    }
    for notice in &config.notices {
        tracing::warn!("configuration: {notice}");
    }
    Ok(Startup {
        config,
        project: std::sync::OnceLock::new(),
    })
}

/// The per-invocation backend selection, set once when the server starts.
static BACKEND_OVERRIDE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn backend_override() -> Option<String> {
    BACKEND_OVERRIDE.get().cloned()
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SandboxPortsArgs {
    pub sandbox: String,
}

#[derive(Debug, Serialize)]
struct SandboxPortsResponse {
    pub name: String,
    pub forwarded_ports: Vec<Forward>,
}

/// The tool that produced a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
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
enum ToolFailure {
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
struct ToolError {
    tool: Tool,
    failure: ToolFailure,
}

impl ToolError {
    fn sandbox(tool: Tool, error: Error) -> Self {
        Self {
            tool,
            failure: ToolFailure::Sandbox(error),
        }
    }

    fn classify(tool: Tool, path: &str, result: &Execution) -> Self {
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

    fn invalid_pattern(tool: Tool, pattern: &str, message: impl Into<String>) -> Self {
        Self {
            tool,
            failure: ToolFailure::InvalidPattern {
                pattern: pattern.to_string(),
                message: message.into(),
            },
        }
    }

    fn invalid_patch(source: impl Into<String>) -> Self {
        Self {
            tool: Tool::Patch,
            failure: ToolFailure::InvalidPatch {
                source: source.into(),
            },
        }
    }

    fn patch_read(path: &str, source: impl std::fmt::Debug) -> Self {
        Self {
            tool: Tool::Patch,
            failure: ToolFailure::PatchRead {
                path: path.to_string(),
                source: format!("{source:?}"),
            },
        }
    }

    fn patch_write(path: &str, source: impl std::fmt::Debug) -> Self {
        Self {
            tool: Tool::Patch,
            failure: ToolFailure::PatchWrite {
                path: path.to_string(),
                source: format!("{source:?}"),
            },
        }
    }

    fn patch_apply(path: &str, source: impl Into<String>) -> Self {
        Self {
            tool: Tool::Patch,
            failure: ToolFailure::PatchApply {
                path: path.to_string(),
                source: source.into(),
            },
        }
    }

    fn into_mcp(self) -> McpError {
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

#[allow(clippy::result_large_err)]
async fn ls_in_sandbox<P: SandboxIo + ?Sized>(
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

fn parse_ls_output(output: &str, base: &str, recursive: bool) -> Vec<String> {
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

/// What `write` and `patch` report once their edit has landed.
#[derive(Debug, serde::Serialize)]
struct MutationResult {
    /// Why the snapshot that records the edit could not be written. Absent
    /// when the snapshot succeeded; the edit itself landed either way.
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot_error: Option<String>,
}

const RECORDING_ERROR_SUMMARY: &str =
    "the snapshot could not be recorded; see the Litterbox daemon log for details";

fn sanitise_recording_error(_: String) -> String {
    RECORDING_ERROR_SUMMARY.to_string()
}

fn sanitise_recovery(mut recovery: Recovery) -> Recovery {
    if recovery.fallback.is_some() {
        recovery.fallback = Some(
            "the sandbox branch was unavailable; used the shared branch; see the Litterbox daemon log for recovery details"
                .to_string(),
        );
    }
    recovery
}

fn sanitise_block(mut block: WorkspaceBlock) -> WorkspaceBlock {
    if block.next.is_some() {
        block.next = Some(
            "repair or restore the sandbox; see the Litterbox daemon log for host recovery details"
                .to_string(),
        );
    }
    block
}

fn sanitise_status(mut status: SourceStatus) -> SourceStatus {
    if status.next.is_some() {
        status.next = Some(
            "repair or restore the sandbox; see the Litterbox daemon log for host recovery details"
                .to_string(),
        );
    }
    status
}

fn mutation_result(
    snapshot_error: Option<String>,
    recovery: Option<Recovery>,
    block: Option<WorkspaceBlock>,
) -> Result<CallToolResult, McpError> {
    let snapshot_error = snapshot_error.map(sanitise_recording_error);
    let content = ContentBlock::json(&MutationResult { snapshot_error })
        .map_err(|error| McpError::internal_error(error.to_string(), None))?;
    let mut blocks = vec![content];
    if let Some(recovery) = recovery.map(sanitise_recovery) {
        blocks.push(
            ContentBlock::json(recovery)
                .map_err(|error| McpError::internal_error(error.to_string(), None))?,
        );
    }
    append_block(&mut blocks, block)?;
    Ok(CallToolResult::success(blocks))
}

/// The command's output, plus the separate reason its snapshot could not be
/// written. The command did run either way.
fn command_payload(
    result: &Execution,
    recording_error: Option<String>,
) -> Result<serde_json::Value, McpError> {
    let mut payload = serde_json::to_value(result)
        .map_err(|error| McpError::internal_error(error.to_string(), None))?;
    if let Some(error) = recording_error {
        payload["recording_error"] = serde_json::Value::String(sanitise_recording_error(error));
    }
    Ok(payload)
}

/// Enrich a durable create without turning a later status or inspection
/// failure into a tool error. Detailed failures stay in the daemon log.
async fn enrich_created(
    project: &Sandboxes,
    record: SandboxRecord,
    mut block: Option<WorkspaceBlock>,
) -> (serde_json::Value, Option<WorkspaceBlock>) {
    let mut warnings = Vec::new();
    if block.is_none() {
        match project.source_status(&record.name).await {
            Ok(status) => block = Some(WorkspaceBlock::from_status(status)),
            Err(error) => {
                tracing::warn!(sandbox = %record.name, %error, "post-create source status failed");
                warnings.push("source-status");
            }
        }
    }

    let name = record.name.clone();
    let mut payload = match project.inspect(&record.name).await {
        Ok(inspection) => match serde_json::to_value(inspection) {
            Ok(payload) => payload,
            Err(error) => {
                tracing::warn!(sandbox = %record.name, %error, "post-create inspection serialisation failed");
                warnings.push("inspection-serialisation");
                serde_json::json!({ "name": name })
            }
        },
        Err(error) => {
            tracing::warn!(sandbox = %record.name, %error, "post-create inspection failed");
            warnings.push("inspect");
            serde_json::json!({ "name": name })
        }
    };
    if !warnings.is_empty() {
        payload["enrichment_warnings"] = serde_json::json!(warnings);
    }
    (payload, block)
}

fn success_with_recovery(
    content: ContentBlock,
    recovery: Option<Recovery>,
    block: Option<WorkspaceBlock>,
) -> Result<CallToolResult, McpError> {
    let mut blocks = vec![content];
    if let Some(recovery) = recovery.map(sanitise_recovery) {
        blocks.push(
            ContentBlock::json(recovery)
                .map_err(|error| McpError::internal_error(error.to_string(), None))?,
        );
    }
    append_block(&mut blocks, block)?;
    Ok(CallToolResult::success(blocks))
}

fn append_block(
    blocks: &mut Vec<ContentBlock>,
    block: Option<WorkspaceBlock>,
) -> Result<(), McpError> {
    if let Some(block) = block {
        blocks.push(
            ContentBlock::json(sanitise_block(block))
                .map_err(|error| McpError::internal_error(error.to_string(), None))?,
        );
    }
    Ok(())
}

#[allow(clippy::result_large_err)]
async fn read_in_sandbox<P: SandboxIo + ?Sized>(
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
async fn write_in_sandbox<P: SandboxIo + ?Sized>(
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
async fn patch_in_sandbox<P: SandboxIo + ?Sized>(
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
async fn bash_in_sandbox<P: SandboxIo + ?Sized>(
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
fn build_bash_script(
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
fn shell_word(value: &str) -> String {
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

async fn exec_in_sandbox<P: SandboxIo + ?Sized>(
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
async fn script_argv<P: SandboxIo + ?Sized>(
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

fn resolve_sandbox_path(workspace: &str, path: &str) -> String {
    if path.starts_with('/') {
        path.to_string()
    } else {
        format!("{workspace}/{path}")
    }
}

fn shell_escape(value: &str) -> String {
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

#[cfg(test)]
fn read_file_content(
    path: &Path,
    offset: Option<usize>,
    limit: Option<usize>,
) -> io::Result<String> {
    let content = fs::read_to_string(path)?;
    Ok(slice_content(&content, offset, limit))
}

#[cfg(test)]
fn list_dir_entries(path: &Path, recursive: bool) -> io::Result<Vec<String>> {
    let mut entries = Vec::new();
    if recursive {
        visit_dir(path, path, &mut entries)?;
    } else {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            entries.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    entries.sort();
    Ok(entries)
}

#[cfg(test)]
fn glob_entries(pattern: &str, base: &Path) -> io::Result<Vec<String>> {
    let absolute_pattern = build_glob_pattern(pattern, base);
    let mut entries = Vec::new();
    let walker = glob_paths(&absolute_pattern)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;

    for entry in walker {
        let path = entry.map_err(io::Error::other)?;
        let display = if let Ok(relative) = path.strip_prefix(base) {
            relative.to_string_lossy().into_owned()
        } else {
            path.to_string_lossy().into_owned()
        };
        entries.push(display);
    }

    entries.sort();
    Ok(entries)
}

#[cfg(test)]
fn build_glob_pattern(pattern: &str, base: &Path) -> String {
    let candidate = Path::new(pattern);
    if candidate.is_absolute() {
        pattern.to_string()
    } else {
        base.join(candidate).to_string_lossy().into_owned()
    }
}

#[cfg(test)]
fn visit_dir(base: &Path, current: &Path, entries: &mut Vec<String>) -> io::Result<()> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let relative = path.strip_prefix(base).unwrap_or(&path);
        entries.push(relative.to_string_lossy().into_owned());
        if entry.file_type()?.is_dir() {
            visit_dir(base, &path, entries)?;
        }
    }
    Ok(())
}

fn slice_content(content: &str, offset: Option<usize>, limit: Option<usize>) -> String {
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
async fn glob_in_sandbox<P: SandboxIo + ?Sized>(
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

fn parse_find_output(output: &str) -> Vec<String> {
    output
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.is_empty())
        .map(|line| line.to_string())
        .collect()
}

fn strip_base_prefix(path: &str, base: &str) -> String {
    if let Some(stripped) = path.strip_prefix(base) {
        stripped.strip_prefix('/').unwrap_or(stripped).to_string()
    } else {
        path.to_string()
    }
}

#[allow(clippy::result_large_err)]
async fn grep_in_sandbox<P: SandboxIo + ?Sized>(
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

fn build_grep_command(pattern: &str, path: &str, include: Option<&str>) -> String {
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
fn classify_grep_failure(path: &str, pattern: &str, result: &Execution) -> ToolError {
    let stderr = result.stderr.trim();
    let stdout = result.stdout.trim();
    let message = if !stderr.is_empty() { stderr } else { stdout };
    if message.contains("Unmatched") || message.contains("Invalid") {
        ToolError::invalid_pattern(Tool::Grep, pattern, message.to_string())
    } else {
        ToolError::classify(Tool::Grep, path, result)
    }
}

fn parse_grep_output(output: &str) -> Vec<String> {
    output
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.is_empty())
        .map(|line| line.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, ProjectConfig};
    use crate::domain::ScmMode;
    use crate::orchestrator::Performed;
    use crate::sandbox::selected::Selected;
    use crate::testing::{TestBackend, TestVcs};
    use futures_util::future::BoxFuture;
    use std::collections::HashMap;
    use std::fs;
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tempfile::NamedTempFile;
    use tempfile::TempDir;

    #[test]
    fn the_error_data_carries_the_class_the_code_cannot() {
        let not_found = map_contract(Error::NotFound {
            name: "demo".to_string(),
        });
        let conflict = map_contract(Error::Conflict {
            name: "demo".to_string(),
        });
        assert_eq!(not_found.code, conflict.code, "rmcp collapses both");
        assert_eq!(not_found.data.as_ref().unwrap()["class"], "not-found");
        assert_eq!(conflict.data.as_ref().unwrap()["class"], "conflict");

        let workspace = map_contract(Error::WorkspaceConflict {
            name: "demo".to_string(),
            path: PathBuf::from("/state/jj/project/reconcile/demo"),
        });
        assert_eq!(workspace.code, conflict.code);
        let data = workspace.data.expect("workspace error data");
        assert_eq!(data["class"], "conflict");
        assert_eq!(data["sandbox"], "demo");
        assert!(data.get("path").is_none());
        assert!(!workspace.message.contains("/state/jj"));

        let unsupported = map_contract(Error::Unsupported {
            operation: "pause".to_string(),
            backend: "docker".to_string(),
            primitive: "a sandbox-level state".to_string(),
            reason: "it has none".to_string(),
            remedy: "stop the container".to_string(),
        });
        let denied = map_contract(Error::Denied {
            operation: "read".to_string(),
            reason: "outside the workspace".to_string(),
        });
        assert_eq!(unsupported.code, denied.code, "rmcp collapses both");
        assert_eq!(unsupported.data.as_ref().unwrap()["class"], "unsupported");
        assert_eq!(denied.data.as_ref().unwrap()["class"], "denied");
    }

    fn provisioning_error(
        class: crate::sandbox::contract::ProvisioningClass,
        backend: Option<String>,
        remedy: &str,
        exit_code: Option<i32>,
        output: Option<&str>,
    ) -> Error {
        Error::Provisioning {
            failure: Box::new(crate::sandbox::contract::ProvisioningFailure {
                class,
                backend,
                step: Some("fetch".to_string()),
                kind: Some("command".to_string()),
                reason: "it cannot".to_string(),
                remedy: remedy.to_string(),
                exit_code,
                output: output.map(str::to_string),
            }),
        }
    }

    #[test]
    fn a_provisioning_failure_carries_the_step_and_kind() {
        let unsupported = map_contract(provisioning_error(
            crate::sandbox::contract::ProvisioningClass::Unsupported,
            Some("docker".to_string()),
            "choose another backend",
            None,
            None,
        ));
        let data = unsupported.data.as_ref().expect("data");
        assert_eq!(data["class"], "unsupported");
        assert_eq!(data["step"], "fetch");
        assert_eq!(data["kind"], "command");
        assert_eq!(data["backend"], "docker");
        assert_eq!(data["reason"], "it cannot");
        assert_eq!(data["remedy"], "choose another backend");
    }

    #[test]
    fn a_misconfigured_failure_is_an_internal_error_with_no_backend() {
        let error = map_contract(provisioning_error(
            crate::sandbox::contract::ProvisioningClass::Misconfigured,
            None,
            "fix the sequence",
            None,
            None,
        ));
        let data = error.data.as_ref().expect("data");
        assert_eq!(data["class"], "misconfigured");
        assert!(data.get("backend").is_none(), "{data}");
        assert_eq!(data["remedy"], "fix the sequence");
        assert_eq!(error.code, McpError::internal_error("x", None).code);
    }

    #[test]
    fn a_denied_failure_is_an_invalid_request_with_consent_fields() {
        let error = map_contract(provisioning_error(
            crate::sandbox::contract::ProvisioningClass::Denied,
            Some("docker".to_string()),
            "add the project to allowed-projects",
            None,
            None,
        ));
        let data = error.data.as_ref().expect("data");
        assert_eq!(data["class"], "denied");
        assert_eq!(data["backend"], "docker");
        assert_eq!(data["remedy"], "add the project to allowed-projects");
        assert_eq!(error.code, McpError::invalid_request("x", None).code);
    }

    #[test]
    fn a_failed_command_carries_its_exit_code_and_output() {
        let error = map_contract(provisioning_error(
            crate::sandbox::contract::ProvisioningClass::Failed,
            Some("docker".to_string()),
            "inspect the output and fix the step",
            Some(7),
            Some("boom\n\u{1b}]0;pwned"),
        ));
        let data = error.data.as_ref().expect("data");
        assert_eq!(data["class"], "failed");
        assert_eq!(data["exit_code"], 7);
        assert_eq!(data["remedy"], "inspect the output and fix the step");
        assert_eq!(data["output_untrusted"], true);
        let output = data["output"].as_str().expect("output");
        assert!(output.contains("boom"), "{output}");
        assert!(
            !output.contains('\u{1b}'),
            "control characters are escaped: {output}"
        );
        assert_eq!(error.code, McpError::internal_error("x", None).code);
    }

    fn create_test_config(tool: &str) -> Config {
        Config {
            vcs_tool: Some(tool.to_string()),
            project: ProjectConfig {
                slug: Some("project".to_string()),
                backends: Some(vec!["test".to_string()]),
            },
            ..Config::default()
        }
    }

    fn test_project(config: Config, source: RecordedSource) -> Sandboxes {
        test_project_at(
            config,
            source,
            PathBuf::from("unused-records"),
            Arc::new(TestBackend::new()),
        )
    }

    fn test_project_at(
        config: Config,
        source: RecordedSource,
        records: PathBuf,
        backend: Arc<TestBackend>,
    ) -> Sandboxes {
        let remote = !matches!(
            &source,
            RecordedSource::Git {
                mode: ScmMode::Direct
            }
        );
        let selected = Selected::new("test", backend.clone()).with_lifecycle(backend);
        Sandboxes::for_test(
            config,
            Arc::new(TestVcs::new()),
            remote,
            "project".to_string(),
            records,
            selected,
        )
        .with_source(source)
    }

    fn record_test_server(
        startup_source: RecordedSource,
        records: Vec<(&str, RecordedSource)>,
    ) -> (SandboxServer, Arc<Mutex<Vec<RecordedSource>>>) {
        let records = Arc::new(
            records
                .into_iter()
                .map(|(name, source)| (name.to_string(), source))
                .collect::<HashMap<_, _>>(),
        );
        let lookup_records = Arc::clone(&records);
        let record_lookup: Arc<RecordLookup> =
            Arc::new(move |_config, name| Ok(lookup_records.get(name).cloned()));
        let opened = Arc::new(Mutex::new(Vec::new()));
        let opened_by_opener = Arc::clone(&opened);
        let open_recorded: Arc<OpenRecorded> = Arc::new(move |config, source| {
            opened_by_opener
                .lock()
                .expect("opened sources")
                .push(source.clone());
            Ok(test_project(config, source))
        });
        let config = Config {
            vcs_tool: Some(startup_source.tool().to_string()),
            ..Config::default()
        };
        let project = test_project(config.clone(), startup_source);
        (
            server_with_startup(config, project, record_lookup, open_recorded),
            opened,
        )
    }

    fn server_with_startup(
        config: Config,
        project: Sandboxes,
        record_lookup: Arc<RecordLookup>,
        open_recorded: Arc<OpenRecorded>,
    ) -> SandboxServer {
        let mut server = SandboxServer::new().with_record_hooks(record_lookup, open_recorded);
        let project = Arc::new(project);
        let source = project.source().clone();
        let startup_project = std::sync::OnceLock::new();
        assert!(
            startup_project.set(Arc::clone(&project)).is_ok(),
            "test startup project is installed once"
        );
        assert!(
            server
                .startup
                .set(Startup {
                    config,
                    project: startup_project,
                })
                .is_ok(),
            "test startup is installed once"
        );
        server
            .projects
            .get_mut()
            .expect("test project cache")
            .insert(source, project);
        server
    }

    #[test]
    fn project_for_reads_a_record_without_opening_the_selected_backend() {
        for selected in [None, Some("unsupported")] {
            let record_lookup: Arc<RecordLookup> =
                Arc::new(|_config, _name| Ok(Some(RecordedSource::Jj)));
            let open_recorded: Arc<OpenRecorded> =
                Arc::new(|config, source| Ok(test_project(config, source)));
            let attempts = Arc::new(Mutex::new(0));
            let attempts_by_opener = Arc::clone(&attempts);
            let open_selected: Arc<OpenSelected> = Arc::new(move |_config| {
                *attempts_by_opener.lock().expect("selected attempts") += 1;
                Err(crate::domain::SandboxError::Config(
                    "the selected backend must not open for a recorded sandbox".to_string(),
                ))
            });
            let server = SandboxServer::new()
                .with_record_hooks(record_lookup, open_recorded)
                .with_open_selected(open_selected);
            assert!(
                server
                    .startup
                    .set(Startup {
                        config: Config {
                            vcs_tool: selected.map(str::to_string),
                            ..Config::default()
                        },
                        project: std::sync::OnceLock::new(),
                    })
                    .is_ok(),
                "config-only startup"
            );

            let project = server.project_for("demo").expect("recorded project");
            assert_eq!(project.source(), &RecordedSource::Jj);
            assert_eq!(*attempts.lock().expect("selected attempts"), 0);
            assert!(
                server
                    .startup
                    .get()
                    .expect("startup")
                    .project
                    .get()
                    .is_none(),
                "the selected project stays unbuilt"
            );
        }
    }

    #[test]
    fn project_for_builds_the_selected_backend_lazily_for_a_new_name() {
        let source = RecordedSource::Git {
            mode: ScmMode::Direct,
        };
        let record_lookup: Arc<RecordLookup> = Arc::new(|_config, _name| Ok(None));
        let open_recorded: Arc<OpenRecorded> =
            Arc::new(|_config, _source| panic!("a new name has no recorded backend to open"));
        let attempts = Arc::new(Mutex::new(0));
        let attempts_by_opener = Arc::clone(&attempts);
        let open_selected: Arc<OpenSelected> = Arc::new(move |config| {
            *attempts_by_opener.lock().expect("selected attempts") += 1;
            Ok(test_project(config, source.clone()))
        });
        let server = SandboxServer::new()
            .with_record_hooks(record_lookup, open_recorded)
            .with_open_selected(open_selected);
        assert!(
            server
                .startup
                .set(Startup {
                    config: create_test_config("git"),
                    project: std::sync::OnceLock::new(),
                })
                .is_ok(),
            "config-only startup"
        );

        let first = server.project_for("fresh").expect("selected project");
        let second = server
            .project_for("another")
            .expect("cached selected project");
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(*attempts.lock().expect("selected attempts"), 1);
    }

    #[test]
    fn project_for_selects_records_through_the_real_server() {
        struct Case {
            description: &'static str,
            startup: RecordedSource,
            records: Vec<(&'static str, RecordedSource)>,
            query: &'static str,
            opened: Option<RecordedSource>,
        }

        let direct = || RecordedSource::Git {
            mode: ScmMode::Direct,
        };
        let remote = || RecordedSource::Git {
            mode: ScmMode::Remote,
        };
        let cases = vec![
            Case {
                description: "a missing record uses startup",
                startup: direct(),
                records: vec![],
                query: "missing",
                opened: None,
            },
            Case {
                description: "a record matching startup does not recompose",
                startup: direct(),
                records: vec![("demo", direct())],
                query: "demo",
                opened: None,
            },
            Case {
                description: "a remote record recomposes away from direct startup",
                startup: direct(),
                records: vec![("demo", remote())],
                query: "demo",
                opened: Some(remote()),
            },
            Case {
                description: "a direct record recomposes away from remote startup",
                startup: remote(),
                records: vec![("demo", direct())],
                query: "demo",
                opened: Some(direct()),
            },
            Case {
                description: "a cross-tool record recomposes",
                startup: direct(),
                records: vec![("demo", RecordedSource::Jj)],
                query: "demo",
                opened: Some(RecordedSource::Jj),
            },
            Case {
                description: "multiple records can select the startup entry",
                startup: direct(),
                records: vec![("git", direct()), ("jj", RecordedSource::Jj)],
                query: "git",
                opened: None,
            },
            Case {
                description: "multiple records can select the other entry",
                startup: direct(),
                records: vec![("git", direct()), ("jj", RecordedSource::Jj)],
                query: "jj",
                opened: Some(RecordedSource::Jj),
            },
            Case {
                description: "a new name uses the complete startup source",
                startup: remote(),
                records: vec![("existing", RecordedSource::Jj)],
                query: "new-name",
                opened: None,
            },
        ];

        for case in cases {
            let (server, opened) = record_test_server(case.startup.clone(), case.records);
            let project = server
                .project_for(case.query)
                .unwrap_or_else(|error| panic!("{}: {error}", case.description));
            let expected_source = case.opened.as_ref().unwrap_or(&case.startup);
            assert_eq!(project.source(), expected_source, "{}", case.description);
            let startup_project = server
                .startup
                .get()
                .expect("startup")
                .project
                .get()
                .expect("startup project");
            assert_eq!(
                Arc::ptr_eq(&project, startup_project),
                case.opened.is_none(),
                "{}",
                case.description
            );
            assert_eq!(
                opened.lock().expect("opened sources").as_slice(),
                case.opened.as_slice(),
                "{}",
                case.description
            );
        }
    }

    #[test]
    fn project_for_constructs_once_and_distinguishes_complete_sources() {
        let direct = || RecordedSource::Git {
            mode: ScmMode::Direct,
        };
        let remote = || RecordedSource::Git {
            mode: ScmMode::Remote,
        };
        let (server, opened) = record_test_server(
            direct(),
            vec![
                ("direct", direct()),
                ("remote", remote()),
                ("jj", RecordedSource::Jj),
            ],
        );
        let startup = Arc::clone(
            server
                .startup
                .get()
                .expect("startup")
                .project
                .get()
                .expect("startup project"),
        );

        let direct_first = server.project_for("direct").expect("direct project");
        let remote_first = server.project_for("remote").expect("remote project");
        let jj_first = server.project_for("jj").expect("jj project");
        let remote_second = server.project_for("remote").expect("cached remote");
        let jj_second = server.project_for("jj").expect("cached jj");
        let direct_second = server.project_for("direct").expect("cached direct");

        assert!(Arc::ptr_eq(&direct_first, &startup));
        assert!(Arc::ptr_eq(&direct_first, &direct_second));
        assert!(Arc::ptr_eq(&remote_first, &remote_second));
        assert!(Arc::ptr_eq(&jj_first, &jj_second));
        assert!(!Arc::ptr_eq(&remote_first, &jj_first));
        assert_eq!(
            opened.lock().expect("opened sources").as_slice(),
            &[remote(), RecordedSource::Jj]
        );
        assert_eq!(server.projects().expect("cache").len(), 3);
    }

    #[test]
    fn project_for_does_not_cache_a_missing_name_record() {
        let source = RecordedSource::Git {
            mode: ScmMode::Direct,
        };
        let records = Arc::new(Mutex::new(HashMap::new()));
        let lookups = Arc::new(Mutex::new(Vec::new()));
        let records_for_lookup = Arc::clone(&records);
        let lookups_for_lookup = Arc::clone(&lookups);
        let record_lookup: Arc<RecordLookup> = Arc::new(move |_config, name| {
            lookups_for_lookup
                .lock()
                .expect("lookups")
                .push(name.to_string());
            Ok(records_for_lookup
                .lock()
                .expect("records")
                .get(name)
                .cloned())
        });
        let opened = Arc::new(Mutex::new(Vec::new()));
        let opened_by_opener = Arc::clone(&opened);
        let open_recorded: Arc<OpenRecorded> = Arc::new(move |config, source| {
            opened_by_opener
                .lock()
                .expect("opened sources")
                .push(source.clone());
            Ok(test_project(config, source))
        });
        let config = create_test_config("git");
        let project = test_project(config.clone(), source);
        let server = server_with_startup(config, project, record_lookup, open_recorded);
        let startup = Arc::clone(
            server
                .startup
                .get()
                .expect("startup")
                .project
                .get()
                .expect("startup project"),
        );

        let missing = server.project_for("demo").expect("startup for missing");
        assert!(Arc::ptr_eq(&missing, &startup));
        assert!(opened.lock().expect("opened sources").is_empty());

        records
            .lock()
            .expect("records")
            .insert("demo".to_string(), RecordedSource::Jj);
        let recorded = server.project_for("demo").expect("newly recorded source");
        let cached = server.project_for("demo").expect("cached recorded source");
        assert!(Arc::ptr_eq(&recorded, &cached));
        assert_eq!(recorded.source(), &RecordedSource::Jj);
        assert_eq!(
            opened.lock().expect("opened sources").as_slice(),
            &[RecordedSource::Jj]
        );
        assert_eq!(
            lookups.lock().expect("lookups").as_slice(),
            &["demo", "demo", "demo"]
        );
    }

    #[test]
    fn project_for_retries_a_failed_open_without_caching_it() {
        let source = RecordedSource::Git {
            mode: ScmMode::Direct,
        };
        let record_lookup: Arc<RecordLookup> =
            Arc::new(|_config, _name| Ok(Some(RecordedSource::Jj)));
        let attempts = Arc::new(Mutex::new(0));
        let attempts_by_opener = Arc::clone(&attempts);
        let open_recorded: Arc<OpenRecorded> = Arc::new(move |config, source| {
            let mut attempts = attempts_by_opener.lock().expect("open attempts");
            *attempts += 1;
            if *attempts == 1 {
                return Err(crate::domain::SandboxError::Config(
                    "the first open fails".to_string(),
                ));
            }
            Ok(test_project(config, source))
        });
        let config = create_test_config("git");
        let project = test_project(config.clone(), source);
        let server = server_with_startup(config, project, record_lookup, open_recorded);

        let error = match server.project_for("demo") {
            Ok(_) => panic!("the first open must fail"),
            Err(error) => error,
        };
        assert!(error.message.contains("sandbox configuration is invalid"));
        assert!(!error.message.contains("the first open fails"));
        assert_eq!(server.projects().expect("cache").len(), 1);

        let retried = server.project_for("demo").expect("the retry succeeds");
        let cached = server.project_for("demo").expect("the retry is cached");
        assert!(Arc::ptr_eq(&retried, &cached));
        assert_eq!(*attempts.lock().expect("open attempts"), 2);
        assert_eq!(server.projects().expect("cache").len(), 2);
    }

    #[test]
    fn concurrent_project_lookups_share_one_constructed_source() {
        let startup = RecordedSource::Git {
            mode: ScmMode::Direct,
        };
        let (server, opened) = record_test_server(startup, vec![("demo", RecordedSource::Jj)]);
        const THREADS: usize = 8;
        let barrier = Arc::new(std::sync::Barrier::new(THREADS));

        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..THREADS {
                let barrier = Arc::clone(&barrier);
                let server = &server;
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    server.project_for("demo").expect("concurrent lookup")
                }));
            }
            let projects: Vec<_> = handles
                .into_iter()
                .map(|handle| handle.join().expect("lookup thread"))
                .collect();
            for project in &projects[1..] {
                assert!(Arc::ptr_eq(&projects[0], project));
            }
        });

        assert_eq!(
            opened.lock().expect("opened sources").as_slice(),
            &[RecordedSource::Jj]
        );
        assert_eq!(server.projects().expect("cache").len(), 2);
    }

    #[test]
    fn a_poisoned_project_cache_is_an_mcp_error() {
        let startup = RecordedSource::Git {
            mode: ScmMode::Direct,
        };
        let (server, _opened) = record_test_server(startup, vec![]);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = server.projects.lock().expect("cache before poisoning");
            panic!("poison the project cache");
        }));

        let error = match server.project_for("demo") {
            Ok(_) => panic!("a poisoned cache must not be used"),
            Err(error) => error,
        };
        assert!(error.message.contains("project cache lock is poisoned"));
    }

    #[tokio::test]
    async fn sandbox_create_repairs_a_cross_tool_record_with_its_own_project() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let recorded_config = create_test_config("jj");
        let recorded_project = test_project_at(
            recorded_config,
            RecordedSource::Jj,
            records.path().to_path_buf(),
            backend.clone(),
        );
        recorded_project.create("demo").await.expect("seed record");
        backend.mark_missing("demo");

        let startup_config = create_test_config("git");
        let startup_project = test_project_at(
            startup_config.clone(),
            RecordedSource::Git {
                mode: ScmMode::Direct,
            },
            records.path().to_path_buf(),
            backend,
        );
        let record_lookup: Arc<RecordLookup> =
            Arc::new(|_config, name| Ok((name == "demo").then_some(RecordedSource::Jj)));
        let pending_project = Arc::new(Mutex::new(Some(recorded_project)));
        let opened = Arc::new(Mutex::new(Vec::new()));
        let opened_by_opener = Arc::clone(&opened);
        let pending_by_opener = Arc::clone(&pending_project);
        let open_recorded: Arc<OpenRecorded> = Arc::new(move |_config, source| {
            opened_by_opener
                .lock()
                .expect("opened sources")
                .push(source);
            Ok(pending_by_opener
                .lock()
                .expect("pending project")
                .take()
                .expect("the recorded project opens once"))
        });
        let server = server_with_startup(
            startup_config,
            startup_project,
            record_lookup,
            open_recorded,
        );

        server
            .sandbox_create(Parameters(SandboxCreateArgs {
                name: "demo".to_string(),
            }))
            .await
            .expect("the cross-tool record repairs");
        assert_eq!(
            opened.lock().expect("opened sources").as_slice(),
            &[RecordedSource::Jj]
        );
    }

    #[tokio::test]
    async fn sandbox_create_uses_startup_for_a_genuinely_new_name() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let startup_config = create_test_config("git");
        let startup_project = test_project_at(
            startup_config.clone(),
            RecordedSource::Git {
                mode: ScmMode::Direct,
            },
            records.path().to_path_buf(),
            backend,
        );
        let record_lookup: Arc<RecordLookup> = Arc::new(|_config, _name| Ok(None));
        let opened = Arc::new(Mutex::new(Vec::new()));
        let opened_by_opener = Arc::clone(&opened);
        let open_recorded: Arc<OpenRecorded> = Arc::new(move |config, source| {
            opened_by_opener
                .lock()
                .expect("opened sources")
                .push(source.clone());
            Ok(test_project(config, source))
        });
        let server = server_with_startup(
            startup_config,
            startup_project,
            record_lookup,
            open_recorded,
        );

        server
            .sandbox_create(Parameters(SandboxCreateArgs {
                name: "fresh".to_string(),
            }))
            .await
            .expect("a fresh sandbox is created");
        assert!(opened.lock().expect("opened sources").is_empty());
        let loaded = crate::metadata_store::load_sandbox_at(records.path(), "fresh")
            .expect("record loads")
            .expect("fresh record exists");
        let crate::metadata_store::LoadedSandbox::Current(stored) = loaded else {
            panic!("the fresh record is current");
        };
        assert_eq!(stored.vcs(), "git");
        assert!(!stored.remote);
    }

    struct TestProvider {
        shell_result: Mutex<Option<Result<Execution, Error>>>,
        last_command: Arc<Mutex<Option<Vec<String>>>>,
    }

    impl TestProvider {
        fn new(
            result: Result<Execution, Error>,
            last_command: Arc<Mutex<Option<Vec<String>>>>,
        ) -> Self {
            Self {
                shell_result: Mutex::new(Some(result)),
                last_command,
            }
        }
    }

    struct MultiResultProvider {
        results: Arc<Mutex<Vec<Result<Execution, Error>>>>,
        commands: Arc<Mutex<Vec<Vec<String>>>>,
        shell: Vec<String>,
    }

    impl MultiResultProvider {
        fn new(results: Arc<Mutex<Vec<Result<Execution, Error>>>>) -> Self {
            Self {
                results,
                commands: Arc::new(Mutex::new(Vec::new())),
                shell: vec!["sh".to_string(), "-c".to_string()],
            }
        }

        /// A provider whose sandbox runs scripts through a mounted shell.
        fn with_shell(mut self, shell: Vec<String>) -> Self {
            self.shell = shell;
            self
        }

        fn commands(&self) -> Vec<Vec<String>> {
            self.commands.lock().expect("commands lock").clone()
        }
    }

    impl SandboxIo for MultiResultProvider {
        fn shell<'a>(&'a self, _name: &'a str) -> BoxFuture<'a, Result<Vec<String>, Error>> {
            let shell = self.shell.clone();
            Box::pin(async move { Ok(shell) })
        }

        fn workspace<'a>(&'a self, _name: &'a str) -> BoxFuture<'a, Result<String, Error>> {
            Box::pin(async { Ok("/src".to_string()) })
        }

        fn exec<'a>(
            &'a self,
            _name: &'a str,
            command: &'a [String],
        ) -> BoxFuture<'a, Result<Performed<Execution>, Error>> {
            self.commands
                .lock()
                .expect("commands lock")
                .push(command.to_vec());
            let results = Arc::clone(&self.results);
            Box::pin(async move {
                let mut results_lock = results.lock().expect("results lock");
                if results_lock.is_empty() {
                    return Err(Error::NotFound {
                        name: "no more results".to_string(),
                    });
                }
                results_lock.remove(0).map(Performed::fresh)
            })
        }

        fn upload<'a>(
            &'a self,
            _name: &'a str,
            _source: &'a Path,
            _destination: &'a str,
        ) -> BoxFuture<'a, Result<Performed<()>, Error>> {
            Box::pin(async { Ok(Performed::fresh(())) })
        }

        fn download<'a>(
            &'a self,
            _name: &'a str,
            _source: &'a str,
            _destination: &'a Path,
        ) -> BoxFuture<'a, Result<Performed<()>, Error>> {
            Box::pin(async { Ok(Performed::fresh(())) })
        }
    }

    impl SandboxIo for TestProvider {
        fn workspace<'a>(&'a self, _name: &'a str) -> BoxFuture<'a, Result<String, Error>> {
            Box::pin(async { Ok("/src".to_string()) })
        }

        fn exec<'a>(
            &'a self,
            _name: &'a str,
            command: &'a [String],
        ) -> BoxFuture<'a, Result<Performed<Execution>, Error>> {
            let result = self
                .shell_result
                .lock()
                .expect("shell result lock")
                .take()
                .unwrap_or_else(|| {
                    Err(Error::NotFound {
                        name: "unused".to_string(),
                    })
                });
            let last_command = Arc::clone(&self.last_command);
            let command = command.to_vec();
            Box::pin(async move {
                *last_command.lock().expect("command lock") = Some(command);
                result.map(Performed::fresh)
            })
        }

        fn upload<'a>(
            &'a self,
            _name: &'a str,
            _source: &'a Path,
            _destination: &'a str,
        ) -> BoxFuture<'a, Result<Performed<()>, Error>> {
            Box::pin(async { Ok(Performed::fresh(())) })
        }

        fn download<'a>(
            &'a self,
            _name: &'a str,
            _source: &'a str,
            _destination: &'a Path,
        ) -> BoxFuture<'a, Result<Performed<()>, Error>> {
            Box::pin(async { Ok(Performed::fresh(())) })
        }
    }

    #[test]
    fn workspace_blocks_map_every_source_state() {
        fn status(
            state: &str,
            reason: Option<&str>,
            next: Option<&str>,
            resolution: bool,
            sandbox: Option<&str>,
        ) -> crate::orchestrator::outcome::SourceStatus {
            crate::orchestrator::outcome::SourceStatus {
                synced: "synced".to_string(),
                branch: "branch".to_string(),
                sandbox: sandbox.map(str::to_string),
                ours: resolution.then(|| "ours".to_string()),
                state: crate::orchestrator::outcome::SourceStatusKind::from_facts(
                    state == "resolving",
                    state == "diverged",
                ),
                reason: reason.map(str::to_string),
                next: next.map(str::to_string),
                resolution,
                conflicts: vec![crate::orchestrator::outcome::ConflictView {
                    path: "file.txt".to_string(),
                    hunks: 3,
                    sides: 2,
                    base: false,
                }],
            }
        }

        let clean = WorkspaceBlock::from_status(status("clean", None, None, false, Some("tip")));
        assert_eq!(clean.state, "clean");
        assert!(clean.reason.is_none());
        assert!(clean.next.is_none());
        assert!(clean.resolution.is_none());

        let diverged = WorkspaceBlock::from_status(status(
            "diverged",
            Some("shared branch moved"),
            Some("run reconcile"),
            false,
            Some("tip"),
        ));
        assert_eq!(diverged.state, "diverged");
        assert_eq!(diverged.reason.as_deref(), Some("shared branch moved"));
        assert_eq!(diverged.next.as_deref(), Some("run reconcile"));
        assert_eq!(diverged.conflicts[0].hunks, 3);
        assert!(!diverged.conflicts[0].base);

        let resolving = WorkspaceBlock::from_status(status(
            "resolving",
            Some("open resolution"),
            Some("finish or abandon"),
            true,
            None,
        ));
        assert_eq!(resolving.state, "resolving");
        assert!(resolving.sandbox.is_none());
        let resolution = resolving.resolution.as_ref().expect("resolution view");
        assert_eq!(resolution.synced, "synced");
        assert_eq!(resolution.conflicts[0].sides, 2);
        assert!(resolution.next.contains("finish or abandon"));
        let json = serde_json::to_value(&resolving).expect("serialise");
        assert!(json.get("sandbox").is_none(), "{json}");
    }

    #[test]
    fn a_command_payload_keeps_the_output_when_recording_fails() {
        let result = Execution {
            exit_code: 3,
            stdout: "out\n".to_string(),
            stderr: "err\n".to_string(),
        };

        let failed =
            super::command_payload(&result, Some("disk full".to_string())).expect("payload");
        assert_eq!(failed["exit_code"], 3);
        assert_eq!(failed["stdout"], "out\n");
        assert_eq!(failed["stderr"], "err\n");
        assert_eq!(failed["recording_error"], RECORDING_ERROR_SUMMARY);

        let clean = super::command_payload(&result, None).expect("payload");
        assert!(clean.get("recording_error").is_none(), "{clean}");
    }

    #[test]
    fn a_mutation_reports_the_snapshot_failure_only_when_it_happens() {
        let recorded = serde_json::to_value(MutationResult {
            snapshot_error: None,
        })
        .expect("serialises");
        assert_eq!(recorded, serde_json::json!({}));

        let failed = serde_json::to_value(MutationResult {
            snapshot_error: Some("disk full".to_string()),
        })
        .expect("serialises");
        assert_eq!(failed["snapshot_error"], "disk full");
    }

    #[tokio::test]
    async fn create_enrichment_failures_preserve_success() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let project = Sandboxes::for_test(
            create_test_config("jj"),
            Arc::new(TestVcs::new()),
            false,
            "project".to_string(),
            records.path().to_path_buf(),
            Selected::new("test", backend.clone()).with_lifecycle(backend.clone()),
        )
        .with_source(RecordedSource::Jj);
        let performed = project.create("demo").await.expect("create");
        let record = performed.value;
        backend.fail_next_inspect("injected enrichment failure");

        let (payload, _block) = super::enrich_created(&project, record, None).await;

        assert_eq!(payload["name"], "demo");
        let warnings = payload["enrichment_warnings"].as_array().expect("warnings");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0], "inspect");
        assert!(!payload.to_string().contains("injected enrichment failure"));
    }

    #[tokio::test]
    async fn create_preserves_success_when_status_and_inspection_enrichment_fail() {
        for inspect_failure in [false, true] {
            let records = TempDir::new().expect("records");
            let backend = Arc::new(TestBackend::new());
            let vcs = Arc::new(TestVcs::new());
            vcs.fail_once(
                crate::testing::vcs::Operation::Synced,
                crate::testing::FaultPoint::Before,
            );
            let project = Sandboxes::for_test(
                Config::default(),
                vcs,
                false,
                "project".to_string(),
                records.path().to_path_buf(),
                Selected::new("test", backend.clone()).with_lifecycle(backend.clone()),
            )
            .with_source(RecordedSource::Jj);
            let server = server_with_startup(
                Config::default(),
                project,
                Arc::new(|_, _| Ok(None)),
                Arc::new(|_, _| unreachable!()),
            );
            if inspect_failure {
                backend.fail_next_inspect("injected enrichment failure");
            }

            let result = server
                .sandbox_create(Parameters(SandboxCreateArgs {
                    name: "demo".to_string(),
                }))
                .await
                .expect("durable create succeeds");
            assert_eq!(result.content.len(), 1, "no workspace block is fabricated");
            let block = serde_json::to_value(&result.content[0]).expect("create content");
            let payload: serde_json::Value =
                serde_json::from_str(block["text"].as_str().expect("JSON text content"))
                    .expect("create payload");
            let warnings = payload["enrichment_warnings"]
                .as_array()
                .expect("enrichment warnings");
            assert_eq!(warnings[0], "source-status");
            assert_eq!(warnings.len(), if inspect_failure { 2 } else { 1 });
            if inspect_failure {
                assert_eq!(warnings[1], "inspect");
            }
            assert!(!payload.to_string().contains("injected enrichment failure"));
            assert!(
                crate::metadata_store::load_sandbox_at(records.path(), "demo")
                    .expect("load")
                    .is_some(),
                "the created record remains durable"
            );
        }
    }

    #[test]
    fn recording_errors_redact_host_paths_and_backend_stderr() {
        let raw = "/home/luke/.local/state/agentkit/vcs/jj/project: fatal: git update-ref failed";
        let result = Execution {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        };

        let payload = super::command_payload(&result, Some(raw.to_string())).expect("payload");
        assert_eq!(payload["recording_error"], RECORDING_ERROR_SUMMARY);
        let result = super::mutation_result(Some(raw.to_string()), None, None).expect("mutation");
        let encoded = serde_json::to_string(&result).expect("serialise");
        assert!(encoded.contains(RECORDING_ERROR_SUMMARY), "{encoded}");
        assert!(!encoded.contains("/home/luke"), "{encoded}");
        assert!(!encoded.contains("fatal"), "{encoded}");
        assert!(!encoded.contains("update-ref"), "{encoded}");
    }

    #[test]
    fn recovery_and_workspace_guidance_redact_host_paths() {
        let status = SourceStatus {
            synced: "synced".to_string(),
            branch: "branch".to_string(),
            sandbox: None,
            ours: None,
            state: crate::orchestrator::outcome::SourceStatusKind::Diverged,
            reason: None,
            next: Some("restore refs/litterbox/workspaces/demo in /state/jj".to_string()),
            resolution: false,
            conflicts: Vec::new(),
        };
        let direct = super::sanitise_status(status.clone());
        assert!(!direct.next.expect("next").contains("/state"));
        let recovery = Recovery {
            sandbox: "demo".to_string(),
            from: crate::sandbox::contract::SandboxStatus::Missing,
            action: "created".to_string(),
            branch: "litterbox/demo".to_string(),
            source: "shared".to_string(),
            fallback: Some("recover in /home/luke/.local/state".to_string()),
        };
        let content = ContentBlock::json(serde_json::json!({ "ok": true })).expect("content");
        let result = super::success_with_recovery(
            content,
            Some(recovery),
            Some(WorkspaceBlock::from_status(status)),
        )
        .expect("result");
        let encoded = serde_json::to_string(&result).expect("serialise");
        assert!(!encoded.contains("/home/luke"), "{encoded}");
        assert!(!encoded.contains("/state/jj"), "{encoded}");
        assert!(encoded.contains("daemon log"), "{encoded}");
    }

    #[test]
    fn the_agent_facing_tool_names_are_unchanged() {
        let server = SandboxServer::new();
        let mut names: Vec<String> = server
            .tool_router
            .list_all()
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        names.sort();

        assert_eq!(
            names,
            vec![
                "bash".to_string(),
                "glob".to_string(),
                "grep".to_string(),
                "ls".to_string(),
                "patch".to_string(),
                "read".to_string(),
                "sandbox-create".to_string(),
                "sandbox-ports".to_string(),
                "sandbox-reconcile".to_string(),
                "sandbox-status".to_string(),
                "write".to_string(),
            ]
        );
    }

    #[test]
    fn the_sandbox_ports_response_carries_the_neutral_forward_shape() {
        let response = SandboxPortsResponse {
            name: "demo".to_string(),
            forwarded_ports: vec![Forward {
                name: "web".to_string(),
                target: 8080,
                host_port: 49152,
                bind: "127.0.0.1".to_string(),
                env_var: "LITTERBOX_FWD_PORT_WEB".to_string(),
            }],
        };
        let json = serde_json::to_value(&response).expect("serialises");
        assert_eq!(json["name"], "demo");
        assert_eq!(json["forwarded_ports"][0]["target"], 8080);
        assert_eq!(json["forwarded_ports"][0]["bind"], "127.0.0.1");
        assert!(
            json["forwarded_ports"][0].get("container").is_none(),
            "no mechanism vocabulary leaks: {json}"
        );
    }

    #[tokio::test]
    async fn ports_and_status_append_workspace_blocks() {
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let selected = Selected::new("test", backend.clone())
            .with_lifecycle(backend.clone())
            .with_forwarding(backend);
        let config = Config::default();
        let project = Sandboxes::for_test(
            config.clone(),
            Arc::new(TestVcs::new()),
            false,
            "project".to_string(),
            records.path().to_path_buf(),
            selected,
        )
        .with_source(RecordedSource::Jj);
        let record_lookup: Arc<RecordLookup> = Arc::new(|_, _| Ok(None));
        let open_recorded: Arc<OpenRecorded> = Arc::new(|_, _| unreachable!());
        let server = server_with_startup(config, project, record_lookup, open_recorded);
        let project = server.project_for("demo").expect("project");
        project.create("demo").await.expect("create");

        let ports = server
            .sandbox_ports(Parameters(SandboxPortsArgs {
                sandbox: "demo".to_string(),
            }))
            .await
            .expect("ports");
        let status = server
            .sandbox_status(Parameters(SandboxStatusArgs {
                sandbox: "demo".to_string(),
            }))
            .await
            .expect("status");

        assert_eq!(ports.content.len(), 2, "{ports:?}");
        assert_eq!(status.content.len(), 2, "{status:?}");
        let ports_block = serde_json::to_value(&ports.content[1]).expect("ports workspace block");
        assert!(ports_block.to_string().contains("clean"), "{ports_block}");
        let block = serde_json::to_value(&status.content[1]).expect("workspace block");
        assert!(block.to_string().contains("clean"), "{block}");
    }

    #[tokio::test]
    async fn reconcile_and_side_read_append_workspace_blocks() {
        async fn server(
            records: &Path,
            vcs: Arc<TestVcs>,
            backend: Arc<TestBackend>,
        ) -> SandboxServer {
            let project = Sandboxes::for_test(
                Config::default(),
                vcs,
                false,
                "project".to_string(),
                records.to_path_buf(),
                Selected::new("test", backend.clone()).with_lifecycle(backend),
            )
            .with_source(RecordedSource::Jj);
            project.create("demo").await.expect("create");
            let record_lookup: Arc<RecordLookup> = Arc::new(|_, _| Ok(None));
            let open_recorded: Arc<OpenRecorded> = Arc::new(|_, _| unreachable!());
            server_with_startup(Config::default(), project, record_lookup, open_recorded)
        }

        for action in ["begin", "finish", "abandon"] {
            let records = TempDir::new().expect("records");
            let vcs = if action == "begin" {
                Arc::new(TestVcs::new().with_conflicts_for("resolution-revision", &["file.txt"]))
            } else {
                Arc::new(TestVcs::new())
            };
            let server = server(records.path(), vcs, Arc::new(TestBackend::new())).await;
            if action != "begin" {
                let loaded = crate::metadata_store::load_sandbox_at(records.path(), "demo")
                    .expect("load")
                    .expect("record");
                let crate::metadata_store::LoadedSandbox::Current(mut stored) = loaded else {
                    panic!("current record");
                };
                stored.resolution = Some(crate::metadata_store::StoredResolution {
                    phase: crate::metadata_store::ResolutionPhase::Resolving,
                    resolved: None,
                    synced: "synced".to_string(),
                    ours: "ours".to_string(),
                    conflict: "conflict".to_string(),
                    theirs: "theirs".to_string(),
                });
                crate::metadata_store::store_sandbox_at(records.path(), "demo", &stored)
                    .expect("resolution");
            }

            let result = server
                .sandbox_reconcile(Parameters(SandboxReconcileArgs {
                    sandbox: "demo".to_string(),
                    action: Some(action.to_string()),
                }))
                .await
                .expect("reconcile result");
            assert!(result.content.len() >= 2, "{action}: {result:?}");
            let block = serde_json::to_value(&result.content[1]).expect("workspace block");
            let expected = if action == "begin" {
                "resolving"
            } else {
                "clean"
            };
            assert!(block.to_string().contains(expected), "{action}: {block}");
        }

        let records = TempDir::new().expect("records");
        let server = server(
            records.path(),
            Arc::new(TestVcs::new()),
            Arc::new(TestBackend::new()),
        )
        .await;
        let loaded = crate::metadata_store::load_sandbox_at(records.path(), "demo")
            .expect("load")
            .expect("record");
        let crate::metadata_store::LoadedSandbox::Current(mut stored) = loaded else {
            panic!("current record");
        };
        stored.resolution = Some(crate::metadata_store::StoredResolution {
            phase: crate::metadata_store::ResolutionPhase::Resolving,
            resolved: None,
            synced: "synced".to_string(),
            ours: "ours".to_string(),
            conflict: "conflict".to_string(),
            theirs: "theirs".to_string(),
        });
        crate::metadata_store::store_sandbox_at(records.path(), "demo", &stored)
            .expect("resolution");
        let result = server
            .read(Parameters(ReadArgs {
                sandbox: "demo".to_string(),
                path: "file.txt".to_string(),
                offset: None,
                limit: None,
                side: Some("ours".to_string()),
            }))
            .await
            .expect("side read");
        assert_eq!(result.content.len(), 2, "{result:?}");
        let block = serde_json::to_value(&result.content[1]).expect("side-read block");
        assert!(block.to_string().contains("resolving"), "{block}");
    }

    #[test]
    fn every_tool_exposes_the_documented_arguments_and_no_backend_setting() {
        fn expected(tool: &str) -> Vec<&'static str> {
            match tool {
                "bash" => vec!["command", "sandbox", "timeout", "workdir"],
                "glob" => vec!["path", "pattern", "sandbox"],
                "grep" => vec!["include", "path", "pattern", "sandbox"],
                "ls" => vec!["path", "recursive", "sandbox"],
                "patch" => vec!["diff", "path", "sandbox"],
                "read" => vec!["limit", "offset", "path", "sandbox", "side"],
                "sandbox-create" => vec!["name"],
                "sandbox-ports" => vec!["sandbox"],
                "sandbox-reconcile" => vec!["action", "sandbox"],
                "sandbox-status" => vec!["sandbox"],
                "write" => vec!["content", "path", "sandbox"],
                other => panic!("unexpected tool {other}"),
            }
        }

        let server = SandboxServer::new();
        for tool in server.tool_router.list_all() {
            let mut arguments: Vec<String> = tool
                .input_schema
                .get("properties")
                .and_then(|properties| properties.as_object())
                .map(|properties| properties.keys().cloned().collect())
                .unwrap_or_default();
            arguments.sort();

            let expected: Vec<String> = expected(&tool.name)
                .into_iter()
                .map(str::to_string)
                .collect();
            assert_eq!(
                arguments, expected,
                "argument names for {} changed",
                tool.name
            );
            assert!(
                !arguments.iter().any(|argument| {
                    matches!(argument.as_str(), "backend" | "image" | "docker")
                }),
                "{} accepts a backend setting",
                tool.name
            );

            let doc = TOOL_DOCS
                .iter()
                .find(|doc| doc.name == tool.name)
                .unwrap_or_else(|| panic!("no documentation for {}", tool.name));
            let mut documented: Vec<String> = doc
                .params
                .iter()
                .map(|param| param.name.to_string())
                .collect();
            documented.sort();
            assert_eq!(
                documented, arguments,
                "the reference for {} drifted from its schema",
                tool.name
            );
        }
    }

    #[test]
    fn read_file_full_content() {
        let mut file = NamedTempFile::new().expect("temp file");
        write!(file, "one\ntwo\nthree\n").expect("write");
        let content = read_file_content(file.path(), None, None).expect("read");
        assert_eq!(content, "one\ntwo\nthree\n");
    }

    #[test]
    fn read_file_slice_content() {
        let mut file = NamedTempFile::new().expect("temp file");
        write!(file, "one\ntwo\nthree\n").expect("write");
        let content = read_file_content(file.path(), Some(1), Some(1)).expect("read");
        assert_eq!(content, "two\n");
    }

    #[test]
    fn read_file_slice_out_of_range() {
        let mut file = NamedTempFile::new().expect("temp file");
        write!(file, "one\ntwo\n").expect("write");
        let content = read_file_content(file.path(), Some(5), Some(2)).expect("read");
        assert!(content.is_empty());
    }

    #[tokio::test]
    async fn read_in_sandbox_full_content() {
        let result = Execution {
            exit_code: 0,
            stdout: "one\ntwo\n".to_string(),
            stderr: String::new(),
        };
        let last_command = Arc::new(Mutex::new(None));
        let provider = TestProvider::new(Ok(result), Arc::clone(&last_command));
        let content = read_in_sandbox(&provider, "sandbox", "README.md", None, None)
            .await
            .expect("read")
            .value;

        assert_eq!(content, "one\ntwo\n");
        let command = last_command.lock().expect("command lock");
        let command = command.as_ref().expect("command captured");
        assert_eq!(command[0], "sh");
        assert_eq!(command[1], "-c");
        assert!(command[2].contains("cat --"));
        assert!(command[2].contains("/src/README.md"));
    }

    #[tokio::test]
    async fn read_in_sandbox_slice_content() {
        let result = Execution {
            exit_code: 0,
            stdout: "one\ntwo\nthree\n".to_string(),
            stderr: String::new(),
        };
        let last_command = Arc::new(Mutex::new(None));
        let provider = TestProvider::new(Ok(result), Arc::clone(&last_command));
        let content = read_in_sandbox(&provider, "sandbox", "README.md", Some(1), Some(1))
            .await
            .expect("read")
            .value;

        assert_eq!(content, "two\n");
    }

    #[tokio::test]
    async fn read_in_sandbox_missing_file_returns_not_found() {
        let result = Execution {
            exit_code: 1,
            stdout: String::new(),
            stderr: "cat: /src/missing: No such file or directory".to_string(),
        };
        let provider = TestProvider::new(Ok(result), Arc::new(Mutex::new(None)));
        let error = read_in_sandbox(&provider, "sandbox", "missing", None, None)
            .await
            .expect_err("missing file");
        match error.failure {
            ToolFailure::NotFound { path } => assert_eq!(path, "/src/missing"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn write_in_sandbox_success() {
        let result = Execution {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        };
        let last_command = Arc::new(Mutex::new(None));
        let provider = TestProvider::new(Ok(result), Arc::clone(&last_command));
        write_in_sandbox(&provider, "sandbox", "file.txt", "hello")
            .await
            .expect("write");

        let command = last_command.lock().expect("command lock");
        let command = command.as_ref().expect("command captured");
        assert!(command[2].contains("printf %s"));
        assert!(command[2].contains("'hello'"));
        assert!(command[2].contains("/src/file.txt"));
    }

    #[tokio::test]
    async fn write_in_sandbox_permission_denied() {
        let result = Execution {
            exit_code: 1,
            stdout: String::new(),
            stderr: "/src/file.txt: Permission denied".to_string(),
        };
        let provider = TestProvider::new(Ok(result), Arc::new(Mutex::new(None)));
        let error = write_in_sandbox(&provider, "sandbox", "file.txt", "hello")
            .await
            .expect_err("permission denied");
        match error.failure {
            ToolFailure::PermissionDenied { path } => assert_eq!(path, "/src/file.txt"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn write_in_sandbox_missing_path() {
        let result = Execution {
            exit_code: 1,
            stdout: String::new(),
            stderr: "sh: /src/missing/file.txt: No such file or directory".to_string(),
        };
        let provider = TestProvider::new(Ok(result), Arc::new(Mutex::new(None)));
        let error = write_in_sandbox(&provider, "sandbox", "missing/file.txt", "hello")
            .await
            .expect_err("missing path");
        match error.failure {
            ToolFailure::NotFound { path } => assert_eq!(path, "/src/missing/file.txt"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn patch_in_sandbox_success() {
        // Mock read returning original content
        let read_result = Execution {
            exit_code: 0,
            stdout: "original\n".to_string(),
            stderr: String::new(),
        };
        // Mock write succeeding
        let write_result = Execution {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        };

        let results = Arc::new(Mutex::new(vec![Ok(read_result), Ok(write_result)]));
        let provider = MultiResultProvider::new(results);
        let diff = "--- a/file.txt\n+++ b/file.txt\n@@ -1 +1 @@\n-original\n+patched\n";
        patch_in_sandbox(&provider, "sandbox", "file.txt", diff)
            .await
            .expect("patch");

        let commands = provider.commands();
        assert!(
            commands
                .last()
                .map(|command| command.join(" ").contains("patched"))
                .unwrap_or(false),
            "the write carried the patched text: {commands:?}"
        );
    }

    #[tokio::test]
    async fn patch_in_sandbox_invalid_diff() {
        // Mock read returning content
        let read_result = Execution {
            exit_code: 0,
            stdout: "line1\nline2\n".to_string(),
            stderr: String::new(),
        };

        // The patch will fail to apply because it tries to replace text that doesn't exist
        // This will trigger the ApplyFailed error, not InvalidPatch
        let results = Arc::new(Mutex::new(vec![Ok(read_result)]));
        let provider = MultiResultProvider::new(results);

        // A diff that will parse but fail to apply
        let bad_diff =
            "--- a/file.txt\n+++ b/file.txt\n@@ -1 +1 @@\n-nonexistent line\n+replacement\n";
        let error = patch_in_sandbox(&provider, "sandbox", "file.txt", bad_diff)
            .await
            .expect_err("invalid diff");
        match error.failure {
            ToolFailure::PatchApply { .. } => {}
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn patch_in_sandbox_missing_path() {
        // Mock read failing with not found
        let read_result = Execution {
            exit_code: 1,
            stdout: String::new(),
            stderr: "cat: /src/missing.txt: No such file or directory".to_string(),
        };

        let results = Arc::new(Mutex::new(vec![Ok(read_result)]));
        let provider = MultiResultProvider::new(results);
        let error = patch_in_sandbox(&provider, "sandbox", "missing.txt", "diff")
            .await
            .expect_err("missing path");
        match error.failure {
            ToolFailure::PatchRead { path, source } => {
                assert_eq!(path, "missing.txt");
                assert!(source.contains("NotFound"), "{source}");
                assert!(source.contains("/src/missing.txt"), "{source}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn every_script_tool_runs_the_sandbox_shell() {
        // A backend that mounts its own shell has no `sh` on PATH; a tool that
        // writes `sh -c` itself would fail inside such a sandbox.
        let shell = vec!["/nix/store/recorded/bash".to_string(), "-lc".to_string()];
        let ok = || Execution {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        };
        let results = Arc::new(Mutex::new(vec![
            Ok(ok()),
            Ok(ok()),
            Ok(ok()),
            Ok(ok()),
            Ok(ok()),
        ]));
        let provider = MultiResultProvider::new(results).with_shell(shell.clone());

        ls_in_sandbox(&provider, "sandbox", "dir", false)
            .await
            .expect("ls");
        read_in_sandbox(&provider, "sandbox", "file.txt", None, None)
            .await
            .expect("read");
        write_in_sandbox(&provider, "sandbox", "file.txt", "text")
            .await
            .expect("write");
        glob_in_sandbox(&provider, "sandbox", "*.txt", None)
            .await
            .expect("glob");
        grep_in_sandbox(&provider, "sandbox", "text", ".", None)
            .await
            .expect("grep");

        let commands = provider.commands();
        assert_eq!(
            commands.len(),
            5,
            "every tool ran one command: {commands:?}"
        );
        for command in &commands {
            assert_eq!(
                command.get(..shell.len()).map(<[String]>::to_vec),
                Some(shell.clone()),
                "the tool ran the sandbox's shell: {command:?}"
            );
        }
    }

    #[tokio::test]
    async fn ls_in_sandbox_non_recursive() {
        let result = Execution {
            exit_code: 0,
            stdout: "file.txt\nsubdir\n".to_string(),
            stderr: String::new(),
        };
        let last_command = Arc::new(Mutex::new(None));
        let provider = TestProvider::new(Ok(result), Arc::clone(&last_command));
        let entries = ls_in_sandbox(&provider, "sandbox", "dir", false)
            .await
            .expect("list")
            .value;

        assert_eq!(entries, vec!["file.txt", "subdir"]);
        let command = last_command.lock().expect("command lock");
        let command = command.as_ref().expect("command captured");
        assert!(command[2].contains("ls -1A"));
        assert!(command[2].contains("/src/dir"));
    }

    #[tokio::test]
    async fn ls_in_sandbox_recursive() {
        let result = Execution {
            exit_code: 0,
            stdout: "/src/dir/subdir\n/src/dir/subdir/child.txt\n/src/dir/file.txt\n".to_string(),
            stderr: String::new(),
        };
        let last_command = Arc::new(Mutex::new(None));
        let provider = TestProvider::new(Ok(result), Arc::clone(&last_command));
        let entries = ls_in_sandbox(&provider, "sandbox", "dir", true)
            .await
            .expect("list")
            .value;

        assert_eq!(entries, vec!["file.txt", "subdir", "subdir/child.txt"]);
        let command = last_command.lock().expect("command lock");
        let command = command.as_ref().expect("command captured");
        assert!(command[2].contains("find"));
        assert!(command[2].contains("-mindepth 1"));
        assert!(command[2].contains("/src/dir"));
    }

    #[tokio::test]
    async fn ls_in_sandbox_empty_directory() {
        let result = Execution {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        };
        let provider = TestProvider::new(Ok(result), Arc::new(Mutex::new(None)));
        let entries = ls_in_sandbox(&provider, "sandbox", "empty", false)
            .await
            .expect("list")
            .value;

        assert!(entries.is_empty());
    }

    #[test]
    fn classify_ls_failure_permission_denied() {
        let result = Execution {
            exit_code: 1,
            stdout: String::new(),
            stderr: "ls: /src/secret: Permission denied".to_string(),
        };
        let error = ToolError::classify(Tool::Ls, "/src/secret", &result);
        match error.failure {
            ToolFailure::PermissionDenied { path } => assert_eq!(path, "/src/secret"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn classify_ls_failure_not_found() {
        let result = Execution {
            exit_code: 1,
            stdout: String::new(),
            stderr: "ls: /src/missing: No such file or directory".to_string(),
        };
        let error = ToolError::classify(Tool::Ls, "/src/missing", &result);
        match error.failure {
            ToolFailure::NotFound { path } => assert_eq!(path, "/src/missing"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn map_ls_error_missing_sandbox() {
        let error = ToolError::sandbox(
            Tool::Ls,
            Error::NotFound {
                name: "missing".to_string(),
            },
        )
        .into_mcp();
        assert!(error.to_string().contains("not found"));
    }

    #[tokio::test]
    async fn glob_in_sandbox_matches_with_base() {
        let result = Execution {
            exit_code: 0,
            stdout: "/src/dir/subdir\n/src/dir/subdir/child.txt\n/src/dir/root.txt\n".to_string(),
            stderr: String::new(),
        };
        let last_command = Arc::new(Mutex::new(None));
        let provider = TestProvider::new(Ok(result), Arc::clone(&last_command));
        let entries = glob_in_sandbox(&provider, "sandbox", "**/*.txt", Some("dir"))
            .await
            .expect("glob")
            .value;

        assert_eq!(entries, vec!["root.txt", "subdir/child.txt"]);
        let command = last_command.lock().expect("command lock");
        let command = command.as_ref().expect("command captured");
        assert!(command[2].contains("find"));
        assert!(command[2].contains("/src/dir"));
    }

    #[tokio::test]
    async fn glob_in_sandbox_no_matches() {
        let result = Execution {
            exit_code: 0,
            stdout: "/src/root.txt\n".to_string(),
            stderr: String::new(),
        };
        let provider = TestProvider::new(Ok(result), Arc::new(Mutex::new(None)));
        let entries = glob_in_sandbox(&provider, "sandbox", "*.md", None)
            .await
            .expect("glob")
            .value;

        assert!(entries.is_empty());
    }

    #[tokio::test]
    async fn glob_in_sandbox_invalid_pattern() {
        let result = Execution {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        };
        let provider = TestProvider::new(Ok(result), Arc::new(Mutex::new(None)));
        let error = glob_in_sandbox(&provider, "sandbox", "[[", None)
            .await
            .expect_err("invalid pattern");
        match error.failure {
            ToolFailure::InvalidPattern { .. } => {}
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn grep_in_sandbox_matches() {
        let result = Execution {
            exit_code: 0,
            stdout: "/src/dir/file.txt:1:hello\n/src/dir/sub/file.rs:2:hello\n".to_string(),
            stderr: String::new(),
        };
        let last_command = Arc::new(Mutex::new(None));
        let provider = TestProvider::new(Ok(result), Arc::clone(&last_command));
        let entries = grep_in_sandbox(&provider, "sandbox", "hello", "dir", None)
            .await
            .expect("grep")
            .value;

        assert_eq!(
            entries,
            vec!["/src/dir/file.txt:1:hello", "/src/dir/sub/file.rs:2:hello"]
        );
        let command = last_command.lock().expect("command lock");
        let command = command.as_ref().expect("command captured");
        assert!(command[2].contains("grep -R -n"));
        assert!(command[2].contains("--"));
        assert!(command[2].contains("'hello'"));
        assert!(command[2].contains("/src/dir"));
    }

    #[tokio::test]
    async fn grep_in_sandbox_include_filter() {
        let result = Execution {
            exit_code: 0,
            stdout: "/src/dir/main.rs:1:hello\n".to_string(),
            stderr: String::new(),
        };
        let last_command = Arc::new(Mutex::new(None));
        let provider = TestProvider::new(Ok(result), Arc::clone(&last_command));
        let entries = grep_in_sandbox(&provider, "sandbox", "hello", "dir", Some("*.rs"))
            .await
            .expect("grep")
            .value;

        assert_eq!(entries, vec!["/src/dir/main.rs:1:hello"]);
        let command = last_command.lock().expect("command lock");
        let command = command.as_ref().expect("command captured");
        assert!(command[2].contains("--include="));
        assert!(command[2].contains("*.rs"));
    }

    #[tokio::test]
    async fn grep_in_sandbox_no_matches() {
        let result = Execution {
            exit_code: 1,
            stdout: String::new(),
            stderr: String::new(),
        };
        let provider = TestProvider::new(Ok(result), Arc::new(Mutex::new(None)));
        let entries = grep_in_sandbox(&provider, "sandbox", "hello", "dir", None)
            .await
            .expect("grep")
            .value;

        assert!(entries.is_empty());
    }

    #[tokio::test]
    async fn grep_in_sandbox_invalid_pattern() {
        let result = Execution {
            exit_code: 2,
            stdout: String::new(),
            stderr: "grep: Unmatched [".to_string(),
        };
        let provider = TestProvider::new(Ok(result), Arc::new(Mutex::new(None)));
        let error = grep_in_sandbox(&provider, "sandbox", "[", "dir", None)
            .await
            .expect_err("invalid pattern");
        match error.failure {
            ToolFailure::InvalidPattern { .. } => {}
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn grep_in_sandbox_missing_path() {
        let result = Execution {
            exit_code: 2,
            stdout: String::new(),
            stderr: "grep: /src/dir: No such file or directory".to_string(),
        };
        let provider = TestProvider::new(Ok(result), Arc::new(Mutex::new(None)));
        let error = grep_in_sandbox(&provider, "sandbox", "hello", "dir", None)
            .await
            .expect_err("missing path");
        match error.failure {
            ToolFailure::NotFound { path } => assert_eq!(path, "/src/dir"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn map_grep_error_missing_sandbox() {
        let error = ToolError::sandbox(
            Tool::Grep,
            Error::NotFound {
                name: "missing".to_string(),
            },
        )
        .into_mcp();
        assert!(error.to_string().contains("not found"));
    }

    #[test]
    fn map_glob_error_missing_sandbox() {
        let error = ToolError::sandbox(
            Tool::Glob,
            Error::NotFound {
                name: "missing".to_string(),
            },
        )
        .into_mcp();
        assert!(error.to_string().contains("not found"));
    }

    #[test]
    fn classify_read_failure_permission_denied() {
        let result = Execution {
            exit_code: 1,
            stdout: String::new(),
            stderr: "cat: /src/secret: Permission denied".to_string(),
        };
        let error = ToolError::classify(Tool::Read, "/src/secret", &result);
        match error.failure {
            ToolFailure::PermissionDenied { path } => assert_eq!(path, "/src/secret"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn classify_read_failure_invalid_path() {
        let result = Execution {
            exit_code: 1,
            stdout: String::new(),
            stderr: "cat: /src/dir: Is a directory".to_string(),
        };
        let error = ToolError::classify(Tool::Read, "/src/dir", &result);
        match error.failure {
            ToolFailure::Failed { path, message } => {
                assert_eq!(path, "/src/dir");
                assert!(message.contains("Is a directory"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn map_read_error_missing_sandbox() {
        let error = ToolError::sandbox(
            Tool::Read,
            Error::NotFound {
                name: "missing".to_string(),
            },
        )
        .into_mcp();
        assert!(error.to_string().contains("not found"));
    }

    #[test]
    fn map_write_error_missing_sandbox() {
        let error = ToolError::sandbox(
            Tool::Write,
            Error::NotFound {
                name: "missing".to_string(),
            },
        )
        .into_mcp();
        assert!(error.to_string().contains("not found"));
    }

    #[test]
    fn map_grep_error_invalid_pattern_message() {
        let error = ToolError::invalid_pattern(Tool::Grep, "[", "Unmatched [").into_mcp();
        assert!(error.to_string().contains("invalid grep pattern"));
    }

    #[tokio::test]
    async fn bash_in_sandbox_success() {
        let result = Execution {
            exit_code: 0,
            stdout: "ok".to_string(),
            stderr: String::new(),
        };
        let last_command = Arc::new(Mutex::new(None));
        let provider = TestProvider::new(Ok(result), Arc::clone(&last_command));
        let output = bash_in_sandbox(&provider, "sandbox", "echo ok", None, None)
            .await
            .expect("bash")
            .value;

        assert_eq!(output.stdout, "ok");
        let command = last_command.lock().expect("command lock");
        let command = command.as_ref().expect("command captured");
        assert_eq!(command[0], "sh");
        assert_eq!(command[1], "-c");
        assert!(command[2].contains("echo ok"));
    }

    #[tokio::test]
    async fn bash_in_sandbox_non_zero_exit() {
        let result = Execution {
            exit_code: 2,
            stdout: String::new(),
            stderr: "fail".to_string(),
        };
        let provider = TestProvider::new(Ok(result), Arc::new(Mutex::new(None)));
        let output = bash_in_sandbox(&provider, "sandbox", "false", None, None)
            .await
            .expect("bash")
            .value;

        assert_eq!(output.exit_code, 2);
        assert_eq!(output.stderr, "fail");
    }

    fn shell() -> Vec<String> {
        vec!["sh".to_string(), "-c".to_string()]
    }

    #[test]
    fn build_bash_command_with_workdir() {
        let command = build_bash_script("ls", Some("dir"), None, "/src", &shell());
        assert!(command.contains("cd '/src/dir'"));
        assert!(command.contains("&& ls"));
    }

    #[test]
    fn build_bash_command_with_timeout() {
        let command = build_bash_script("sleep 5", None, Some(3), "/src", &shell());
        assert!(command.starts_with("timeout 3s sh -c"));
        assert!(command.contains("sleep 5"));
    }

    #[test]
    fn build_bash_command_with_workdir_and_timeout() {
        let command = build_bash_script("ls -la", Some("dir"), Some(5), "/src", &shell());
        assert!(command.starts_with("timeout 5s sh -c"));
        assert!(command.contains("/src/dir"));
        assert!(command.contains("ls -la"));
    }

    #[test]
    fn resolve_sandbox_path_relative() {
        assert_eq!(resolve_sandbox_path("/src", "README.md"), "/src/README.md");
        assert_eq!(resolve_sandbox_path("/src", "/etc/hosts"), "/etc/hosts");
    }

    #[test]
    fn shell_escape_handles_quotes() {
        assert_eq!(shell_escape("a'b"), "'a'\"'\"'b'");
    }

    #[test]
    fn map_bash_error_missing_sandbox() {
        let error = ToolError::sandbox(
            Tool::Bash,
            Error::NotFound {
                name: "missing".to_string(),
            },
        )
        .into_mcp();
        assert!(error.to_string().contains("not found"));
    }

    #[test]
    fn read_file_missing_returns_error() {
        let path = PathBuf::from("/tmp/this-file-should-not-exist-12345");
        let error = read_file_content(&path, None, None).expect_err("missing file");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn list_dir_non_recursive() {
        let dir = TempDir::new().expect("temp dir");
        let file_path = dir.path().join("file.txt");
        let subdir_path = dir.path().join("subdir");
        fs::create_dir(&subdir_path).expect("create dir");
        fs::write(&file_path, "data").expect("write");

        let entries = list_dir_entries(dir.path(), false).expect("list");
        assert_eq!(entries, vec!["file.txt", "subdir"]);
    }

    #[test]
    fn list_dir_recursive() {
        let dir = TempDir::new().expect("temp dir");
        fs::write(dir.path().join("root.txt"), "data").expect("write");
        let nested = dir.path().join("nested");
        fs::create_dir(&nested).expect("create nested");
        fs::write(nested.join("child.txt"), "data").expect("write");

        let entries = list_dir_entries(dir.path(), true).expect("list");
        assert_eq!(entries, vec!["nested", "nested/child.txt", "root.txt"]);
    }

    #[test]
    fn glob_entries_with_base() {
        let dir = TempDir::new().expect("temp dir");
        fs::write(dir.path().join("root.txt"), "data").expect("write");
        let nested = dir.path().join("nested");
        fs::create_dir(&nested).expect("create nested");
        fs::write(nested.join("child.txt"), "data").expect("write");

        let entries = glob_entries("**/*.txt", dir.path()).expect("glob");
        assert_eq!(entries, vec!["nested/child.txt", "root.txt"]);
    }

    #[test]
    fn glob_entries_invalid_pattern() {
        let dir = TempDir::new().expect("temp dir");
        let error = glob_entries("[[", dir.path()).expect_err("invalid pattern");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
