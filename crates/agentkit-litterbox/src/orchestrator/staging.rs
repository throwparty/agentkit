use tempfile::TempDir;

use crate::domain::SandboxError;
use crate::orchestrator::service::Sandboxes;
use crate::vcs::Prepared;

impl Sandboxes {
    /// A directory for a workspace being materialised.
    ///
    /// It lives under Litterbox's data directory, never the system temporary
    /// directory: a cleaner that expunges temporary files must not be able to
    /// take a create or repair out from under a running backend.
    pub(super) fn staging_dir(&self, prefix: &str) -> Result<TempDir, SandboxError> {
        let root = self.staging_root.clone().unwrap_or_else(|| {
            agentkit_common::data_dir("litterbox")
                .join("staging")
                .join(&self.project_slug)
        });
        std::fs::create_dir_all(&root).map_err(SandboxError::Io)?;
        tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(&root)
            .map_err(SandboxError::Io)
    }

    pub(super) fn materialise(&self, prepared: &Prepared) -> Result<TempDir, SandboxError> {
        let staged = self.staging_dir("create-")?;
        self.vcs
            .materialise(&prepared.workspace, &prepared.base, staged.path())?;
        Ok(staged)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tempfile::TempDir;

    use crate::config::Config;
    use crate::orchestrator::service::Sandboxes;
    use crate::sandbox::selected::Selected;
    use crate::testing::{TestBackend, TestVcs};
    use crate::vcs::{Prepared, Revision};

    #[test]
    fn materialised_workspaces_are_staged_under_the_data_directory() {
        let parent = TempDir::new().expect("tempdir");
        let root = parent.path().join("staging");
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(TestVcs::new());
        let sandboxes = Sandboxes::for_test(
            Config::default(),
            vcs,
            false,
            "project".to_string(),
            records.path().to_path_buf(),
            Selected::new("test", backend.clone()).with_lifecycle(backend),
        )
        .with_staging_root(root.clone());

        let prepared = Prepared {
            workspace: crate::vcs::Workspace::from_branch("litterbox/demo"),
            base: Revision::new("base"),
        };
        let staged = sandboxes.materialise(&prepared).expect("materialise");

        assert!(
            staged.path().starts_with(&root),
            "staged at {} instead of {}",
            staged.path().display(),
            root.display()
        );
    }
}
