//! The tools the MCP server exposes, and nothing else.

use rmcp::ErrorData as McpError;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::{tool, tool_router};

use crate::orchestrator::outcome::WorkspaceBlock;

use super::args::{
    BashArgs, GlobArgs, GrepArgs, LsArgs, PatchArgs, ReadArgs, SandboxCreateArgs, SandboxPortsArgs,
    SandboxPortsResponse, SandboxReconcileArgs, SandboxStatusArgs, WriteArgs,
};
use super::error::map_contract;
use super::payload::{
    command_payload, enrich_created, mutation_result, sanitise_status, success_with_recovery,
};
use super::sandbox_tools::{
    bash_in_sandbox, glob_in_sandbox, grep_in_sandbox, ls_in_sandbox, patch_in_sandbox,
    read_in_sandbox, slice_content, write_in_sandbox,
};
use super::server::SandboxServer;
use super::tool_error::ToolError;
use rmcp::handler::server::tool::ToolRouter;

#[tool_router]
impl SandboxServer {
    #[tool(
        name = "sandbox-create",
        description = "Create a new sandbox based on the current repository HEAD"
    )]
    pub(super) async fn sandbox_create(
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
    pub(super) async fn sandbox_ports(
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
    pub(super) async fn sandbox_status(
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
    pub(super) async fn sandbox_reconcile(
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
    pub(super) async fn read(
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
    pub(super) async fn write(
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
    pub(super) async fn patch(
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
    pub(super) async fn bash(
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
    pub(super) async fn ls(
        &self,
        Parameters(args): Parameters<LsArgs>,
    ) -> Result<CallToolResult, McpError> {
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
    pub(super) async fn glob(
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
    pub(super) async fn grep(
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

pub(super) fn build_router() -> ToolRouter<SandboxServer> {
    SandboxServer::tool_router()
}
