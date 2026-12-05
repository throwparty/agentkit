use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::config::Config;
use crate::domain::SandboxError;
use crate::metadata_store;
use crate::orchestrator::lock;
pub use crate::orchestrator::record::{
    RecordedSource, recorded_tool, recorded_tool_in, resolve_project_slug,
};
pub use crate::orchestrator::report::Report;
use crate::sandbox::contract::{Error, SandboxRecord, WorkspaceBinding};
use crate::sandbox::selected::Selected;
use crate::vcs::Vcs;

mod create;
mod delete;
mod error;
mod history;
mod lifecycle;
mod list;
mod preflight;
mod refs;
mod repair;
mod resolve;
mod sandbox_io;
mod select;
mod stage;
mod tool;
mod transfer;

pub use preflight::{
    HostReport, HostRequirement, PlannedStep, Preflight, preflight, preflight_host,
};
pub use sandbox_io::SandboxIo;

/// How long host preparation may take before its commands are killed and
/// reaped. Preparation runs before a backend's create budget starts, so it
/// carries its own.
const HOST_PREPARE_BUDGET: Duration = Duration::from_secs(30 * 60);

/// Sandboxes in one project, coordinated across SCM, a backend and the store.
pub struct Sandboxes {
    config: Config,
    pub(super) vcs: Arc<dyn Vcs>,
    source: RecordedSource,
    binding: Option<WorkspaceBinding>,
    pub(super) project_slug: String,
    records_dir: std::path::PathBuf,
    lock_policy: lock::Policy,
    lock_observer: Option<lock::Observer>,
    fixed: Option<Selected>,
    /// Where materialised workspaces are staged, when a test overrides it.
    pub(super) staging_root: Option<PathBuf>,
}

/// What a project's sandboxes currently look like.
#[derive(Clone, Debug, Default)]
pub struct Listing {
    /// Records written by this version.
    pub sandboxes: Vec<SandboxRecord>,
    /// The source state of each current record, from the stored merge and
    /// resolution: `clean`, `diverged` or `resolving`.
    pub sources: BTreeMap<String, String>,
    /// Records that cannot be read, with the reason.
    pub corrupt: Vec<String>,
    /// Branches with no record: compute the orchestrator cannot address.
    pub orphans: Vec<String>,
    /// Why branches could not be enumerated, when they could not.
    pub branch_error: Option<String>,
}

/// Whether an operation may proceed while the sandbox is paused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PausedPolicy {
    /// The operation joins or otherwise runs work; refuse it.
    Refuse,
    /// The operation does not join; proceed.
    Allow,
}

impl Sandboxes {
    /// Build an orchestrator over an explicit backend.
    pub fn with_vcs(
        config: Config,
        vcs: Arc<dyn Vcs>,
        source: RecordedSource,
        binding: Option<WorkspaceBinding>,
    ) -> Result<Self, SandboxError> {
        let project_slug = resolve_project_slug(&config)?;
        let records_dir = metadata_store::directory(&project_slug);

        if let RecordedSource::Unsupported { tool } = &source {
            return Err(SandboxError::Config(format!(
                "the VCS tool '{tool}' has no backend; only `git` and `jj` are implemented"
            )));
        }
        Ok(Self {
            config,
            vcs,
            source,
            binding,
            project_slug,
            records_dir,
            lock_policy: lock::Policy::default(),
            lock_observer: None,
            fixed: None,
            staging_root: None,
        })
    }

    /// The workspace binding this machine configured, if any.
    ///
    /// `None` means no section chose one, and `create` refuses rather than
    /// defaulting.
    pub fn binding(&self) -> Option<WorkspaceBinding> {
        self.binding
    }

    /// The VCS tool this orchestrator was built for.
    pub fn tool(&self) -> &str {
        self.source.tool()
    }

    /// The complete source this orchestrator serves.
    pub fn source(&self) -> &RecordedSource {
        &self.source
    }

    /// Whether newly persisted Git branches live in the project's bare clone.
    fn remote(&self) -> bool {
        match &self.source {
            RecordedSource::Git { mode } => *mode == crate::domain::ScmMode::Remote,
            RecordedSource::Jj => false,
            RecordedSource::Unsupported { .. } => false,
        }
    }

    /// The project these sandboxes belong to.
    pub fn project_slug(&self) -> &str {
        &self.project_slug
    }

    /// The directory this project's records live in.
    pub fn records_dir(&self) -> &Path {
        &self.records_dir
    }

    async fn acquire_lock(
        &self,
        name: &str,
        operation: &'static str,
    ) -> Result<lock::Guard, Error> {
        let name = self.valid_name(name)?;
        lock::acquire_with_policy_for(
            &self.records_dir,
            &name,
            operation,
            self.lock_policy,
            self.lock_observer.clone(),
        )
        .await
    }

    /// The binding this create will use.
    ///
    /// A missing key is a configuration error rather than a default, and a
    /// combination the VCS cannot honour is refused before anything is made.
    fn configured_binding(&self) -> Result<WorkspaceBinding, Error> {
        let Some(binding) = self.binding else {
            return Err(Error::Misconfigured {
                message: format!(
                    "no workspace binding is configured; set `binding = 'copied'` or \
                     `binding = 'bound'` under [vcs.{}] in \
                     .agentkit/litterbox/config.local.toml",
                    self.tool()
                ),
            });
        };

        if !self.vcs.capabilities().bindings.honours(binding) {
            return Err(Error::Misconfigured {
                message: format!(
                    "the configured workspace binding '{}' is not one this VCS can honour; \
                     set `binding = 'copied'` under [vcs.{}] in \
                     .agentkit/litterbox/config.local.toml, or select a VCS that binds",
                    binding.as_str(),
                    self.tool()
                ),
            });
        }

        Ok(binding)
    }
}

#[cfg(test)]
mod support;

#[cfg(test)]
#[cfg(test)]
mod seam_tests;
