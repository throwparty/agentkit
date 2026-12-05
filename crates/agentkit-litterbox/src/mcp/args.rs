//! The arguments every MCP tool accepts.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::sandbox::contract::Forward;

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

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct SandboxPortsArgs {
    pub sandbox: String,
}

#[derive(Debug, Serialize)]
pub(super) struct SandboxPortsResponse {
    pub name: String,
    pub forwarded_ports: Vec<Forward>,
}
