//! Mapping a contract failure onto the MCP wire error.
//!
//! rmcp has three codes where the contract distinguishes seven failures, so the
//! finer class and the provisioning fields travel in the data payload.

use rmcp::ErrorData as McpError;

use crate::config::ConfigError;
use crate::sandbox::contract::Error;
use crate::sandbox::mapping::SurfaceClass;

/// Map a configuration-loading failure, keeping a provisioning issue structured.
pub(super) fn map_config(error: ConfigError) -> McpError {
    match error {
        ConfigError::Provisioning(issue) => {
            let mut data = serde_json::json!({
                "class": "misconfigured",
                "reason": issue.reason,
                "remedy": issue.remedy,
            });
            if let Some(backend) = issue.backend {
                data["backend"] = serde_json::Value::String(backend);
            }
            if let Some(step) = issue.step {
                data["step"] = serde_json::Value::String(step);
            }
            McpError::internal_error(
                format!(
                    "Provisioning configuration: {}",
                    data["reason"].as_str().unwrap_or("")
                ),
                Some(data),
            )
        }
        other => {
            tracing::debug!(error = %other, "MCP configuration load failed");
            let message = "the configuration could not be loaded; see the Litterbox daemon log";
            let data = serde_json::json!({
                "class": "misconfigured",
                "reason": message,
            });
            McpError::internal_error(message, Some(data))
        }
    }
}

fn public_message(error: &Error) -> String {
    const DETAILS: &str = "see the Litterbox daemon log for details";
    match error {
        Error::NotFound { .. } | Error::Conflict { .. } | Error::Paused { .. } => error.to_string(),
        Error::WorkspaceConflict { name, .. } => {
            format!("sandbox '{name}' already has a workspace; {DETAILS}")
        }
        Error::Locked { name, waited, .. } => {
            format!("sandbox '{name}' lock timed out after {waited:?}; retry the operation")
        }
        Error::Unsupported {
            backend, operation, ..
        } => format!("{backend} does not support {operation}; {DETAILS}"),
        Error::Denied { operation, .. } => format!("{operation} denied; {DETAILS}"),
        Error::Unavailable { backend, .. } => {
            format!("{backend} is not available here; {DETAILS}")
        }
        Error::Misconfigured { .. } => format!("the sandbox configuration is invalid; {DETAILS}"),
        Error::Failed { .. } => format!("the sandbox operation failed; {DETAILS}"),
        Error::Provisioning { .. } => format!("sandbox provisioning failed; {DETAILS}"),
    }
}

pub(super) fn map_contract(error: Error) -> McpError {
    let mut data = serde_json::json!({ "class": error.class().as_str() });
    if error.is_retryable() {
        data["retryable"] = serde_json::Value::Bool(true);
    }
    if let Error::WorkspaceConflict { name, .. } = &error {
        data["sandbox"] = serde_json::Value::String(name.clone());
    }
    if let Error::Locked { name, waited, .. } = &error {
        data["sandbox"] = serde_json::Value::String(name.clone());
        data["waited_ms"] = serde_json::Value::from(waited.as_millis() as u64);
        data["remedy"] = serde_json::Value::String("retry the operation".to_string());
    }
    if let Error::Paused { name } = &error {
        data["reason"] = serde_json::Value::String(format!("sandbox '{name}' is paused"));
        data["remedy"] = serde_json::Value::String(format!("run `litterbox resume {name}` first"));
    }
    if let Some(failure) = error.provisioning_failure() {
        if let Some(backend) = &failure.backend {
            data["backend"] = serde_json::Value::String(backend.clone());
        }
        if let Some(step) = &failure.step {
            data["step"] = serde_json::Value::String(step.clone());
        }
        if let Some(kind) = &failure.kind {
            data["kind"] = serde_json::Value::String(kind.clone());
        }
        data["reason"] = serde_json::Value::String(failure.reason.clone());
        if !failure.remedy.is_empty() {
            data["remedy"] = serde_json::Value::String(failure.remedy.clone());
        }
        if let Some(exit_code) = failure.exit_code {
            data["exit_code"] = serde_json::Value::from(exit_code);
        }
        if let Some(output) = &failure.output {
            // Step output is project-controlled. Escape it and mark it so an
            // agent does not treat it as orchestrator-authored text.
            let escaped: String = output.chars().flat_map(char::escape_default).collect();
            data["output"] = serde_json::Value::String(escaped);
            data["output_untrusted"] = serde_json::Value::Bool(true);
        }
    }
    tracing::debug!(%error, "MCP contract operation failed");
    let message = public_message(&error);
    match error.surface_class() {
        SurfaceClass::InvalidParams => McpError::invalid_params(message, Some(data)),
        SurfaceClass::InvalidRequest => McpError::invalid_request(message, Some(data)),
        SurfaceClass::Internal => McpError::internal_error(message, Some(data)),
    }
}

#[cfg(test)]
mod tests {
    use super::{map_config, map_contract};
    use crate::config::{ConfigError, ProvisioningIssue};
    use crate::sandbox::contract::Error;

    #[test]
    fn a_lock_timeout_maps_to_a_retryable_conflict_with_wait_context() {
        let error = map_contract(Error::Locked {
            name: "demo".to_string(),
            path: std::path::PathBuf::from("/records/.locks/demo.lock"),
            waited: std::time::Duration::from_millis(1250),
        });
        assert_eq!(error.code, rmcp::model::ErrorCode(-32602));
        let data = error.data.expect("lock error data");
        assert_eq!(data["class"], "conflict");
        assert_eq!(data["retryable"], true);
        assert_eq!(data["sandbox"], "demo");
        assert!(data.get("lock_path").is_none());
        assert!(!error.message.contains("/records"));
        assert_eq!(data["waited_ms"], 1250);
        assert_eq!(data["remedy"], "retry the operation");
    }

    #[test]
    fn a_config_load_provisioning_issue_keeps_its_fields() {
        let error = map_config(ConfigError::Provisioning(ProvisioningIssue {
            backend: Some("docker".to_string()),
            step: Some("fetch".to_string()),
            reason: "the step is not defined".to_string(),
            remedy: "define it".to_string(),
        }));
        let data = error.data.as_ref().expect("data");
        assert_eq!(data["class"], "misconfigured");
        assert_eq!(data["backend"], "docker");
        assert_eq!(data["step"], "fetch");
        assert_eq!(data["reason"], "the step is not defined");
        assert_eq!(data["remedy"], "define it");
    }
}
