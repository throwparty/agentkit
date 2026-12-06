//! The MCP server: startup, project resolution and the request handlers.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use rmcp::handler::server::tool::ToolRouter;
use rmcp::model::{ServerCapabilities, ServerConfig};
use rmcp::{ErrorData as McpError, ServerHandler, ServiceExt, tool_handler, transport::stdio};

use crate::config_loader;
use crate::orchestrator::{RecordedSource, Sandboxes};

use super::docs::TOOL_DOCS;
use super::error::{map_config, map_contract};

pub(super) type RecordLookup = dyn Fn(&crate::config::Config, &str) -> Result<Option<RecordedSource>, crate::domain::SandboxError>
    + Send
    + Sync;
pub(super) type OpenRecorded = dyn Fn(crate::config::Config, RecordedSource) -> Result<Sandboxes, crate::domain::SandboxError>
    + Send
    + Sync;
pub(super) type OpenSelected =
    dyn Fn(crate::config::Config) -> Result<Sandboxes, crate::domain::SandboxError> + Send + Sync;

pub struct SandboxServer {
    pub(super) tool_router: ToolRouter<Self>,
    pub(super) startup: std::sync::OnceLock<Startup>,
    pub(super) projects: Mutex<HashMap<RecordedSource, Arc<Sandboxes>>>,
    pub(super) opening: Mutex<()>,
    pub(super) record_lookup: std::sync::Arc<RecordLookup>,
    pub(super) open_recorded: std::sync::Arc<OpenRecorded>,
    pub(super) open_selected: std::sync::Arc<OpenSelected>,
}

/// What the server reads once at startup.
pub(super) struct Startup {
    pub(super) config: crate::config::Config,
    pub(super) project: std::sync::OnceLock<Arc<Sandboxes>>,
}

impl Default for SandboxServer {
    fn default() -> Self {
        Self::new()
    }
}

impl SandboxServer {
    pub fn new() -> Self {
        Self {
            tool_router: super::tools::build_router(),
            startup: std::sync::OnceLock::new(),
            projects: Mutex::new(HashMap::new()),
            opening: Mutex::new(()),
            record_lookup: std::sync::Arc::new(crate::orchestrator::recorded_tool),
            open_recorded: std::sync::Arc::new(crate::compose::open_recorded),
            open_selected: std::sync::Arc::new(crate::compose::open),
        }
    }

    #[cfg(test)]
    pub(super) fn with_record_hooks(
        mut self,
        record_lookup: std::sync::Arc<RecordLookup>,
        open_recorded: std::sync::Arc<OpenRecorded>,
    ) -> Self {
        self.record_lookup = record_lookup;
        self.open_recorded = open_recorded;
        self
    }

    #[cfg(test)]
    pub(super) fn with_open_selected(
        mut self,
        open_selected: std::sync::Arc<OpenSelected>,
    ) -> Self {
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

    pub(super) fn projects(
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
    pub(super) fn project_for(&self, sandbox: &str) -> Result<Arc<Sandboxes>, McpError> {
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
