//! The result shape every mutating tool returns, with host-side detail
//! removed before it crosses to a client.

use rmcp::ErrorData as McpError;
use rmcp::model::{CallToolResult, ContentBlock};

use crate::orchestrator::Sandboxes;
use crate::orchestrator::outcome::{Recovery, SourceStatus, WorkspaceBlock};
use crate::sandbox::contract::{Execution, SandboxRecord};

/// What `write` and `patch` report once their edit has landed.
#[derive(Debug, serde::Serialize)]
pub(super) struct MutationResult {
    /// Why the snapshot that records the edit could not be written. Absent
    /// when the snapshot succeeded; the edit itself landed either way.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) snapshot_error: Option<String>,
}

pub(super) const RECORDING_ERROR_SUMMARY: &str =
    "the snapshot could not be recorded; see the Litterbox daemon log for details";

pub(super) fn sanitise_recording_error(_: String) -> String {
    RECORDING_ERROR_SUMMARY.to_string()
}

pub(super) fn sanitise_recovery(mut recovery: Recovery) -> Recovery {
    if recovery.fallback.is_some() {
        recovery.fallback = Some(
            "the sandbox branch was unavailable; used the shared branch; see the Litterbox daemon log for recovery details"
                .to_string(),
        );
    }
    recovery
}

pub(super) fn sanitise_block(mut block: WorkspaceBlock) -> WorkspaceBlock {
    if block.next.is_some() {
        block.next = Some(
            "repair or restore the sandbox; see the Litterbox daemon log for host recovery details"
                .to_string(),
        );
    }
    block
}

pub(super) fn sanitise_status(mut status: SourceStatus) -> SourceStatus {
    if status.next.is_some() {
        status.next = Some(
            "repair or restore the sandbox; see the Litterbox daemon log for host recovery details"
                .to_string(),
        );
    }
    status
}

pub(super) fn mutation_result(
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
pub(super) fn command_payload(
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
pub(super) async fn enrich_created(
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

pub(super) fn success_with_recovery(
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

pub(super) fn append_block(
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
