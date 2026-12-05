//! Assembly of a `Sandboxes` for tests.

use std::path::PathBuf;
use std::sync::Arc;

use crate::config::Config;
use crate::orchestrator::lock;
use crate::orchestrator::record::RecordedSource;
use crate::sandbox::contract::WorkspaceBinding;
use crate::sandbox::selected::Selected;
use crate::vcs::Vcs;

use super::Sandboxes;

impl Sandboxes {
    /// Build an orchestrator over an explicit record directory and backend,
    /// so its rollback and refusal paths can be tested without a repository
    /// or a daemon.

    pub fn for_test(
        config: Config,
        vcs: Arc<dyn Vcs>,
        remote: bool,
        project_slug: String,
        records_dir: std::path::PathBuf,
        fixed: Selected,
    ) -> Self {
        Self {
            config,
            vcs,
            source: RecordedSource::Git {
                mode: if remote {
                    crate::domain::ScmMode::Remote
                } else {
                    crate::domain::ScmMode::Direct
                },
            },
            // Tests model a machine that configured its workspace; a test
            // about the missing key clears it with `with_binding`.
            binding: Some(WorkspaceBinding::Copied),
            project_slug,
            records_dir,
            lock_policy: lock::Policy::default(),
            lock_observer: None,
            fixed: Some(fixed),
            staging_root: None,
        }
    }

    /// Select the source a test orchestrator serves.

    pub fn with_source(mut self, source: RecordedSource) -> Self {
        self.source = source;
        self
    }

    /// Point a composed backend at isolated records and test compute.

    pub fn with_test_context(mut self, records_dir: PathBuf, fixed: Selected) -> Self {
        self.records_dir = records_dir;
        self.fixed = Some(fixed);
        self
    }

    /// Set or clear the configured binding, for tests about the refusal paths.

    pub fn with_binding(mut self, binding: Option<WorkspaceBinding>) -> Self {
        self.binding = binding;
        self
    }

    /// Inject lock timing for deterministic contention tests.

    pub(crate) fn with_lock_policy(mut self, policy: lock::Policy) -> Self {
        self.lock_policy = policy;
        self
    }

    /// Observe lock events without installing global tracing state.

    pub(crate) fn with_lock_observer(mut self, observer: lock::Observer) -> Self {
        self.lock_observer = Some(observer);
        self
    }

    /// Put staged workspaces under `root` instead of the data directory.
    pub fn with_staging_root(mut self, root: PathBuf) -> Self {
        self.staging_root = Some(root);
        self
    }
}
