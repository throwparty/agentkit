use crate::orchestrator::outcome::Performed;
use crate::orchestrator::reconcile::Reconciler;
use crate::orchestrator::resolve::refuse_while_publishing;
use crate::orchestrator::source::Action;
use crate::sandbox::contract::{Error, Forward};

use super::{PausedPolicy, Sandboxes};

impl Sandboxes {
    pub async fn forwards(&self, name: &str) -> Result<Vec<Forward>, Error> {
        let stored = self.stored(name)?;
        let selected = self.select_for(&stored.sandbox, "forward a port").await?;
        let forwarding = selected.forwarding_or_unsupported("forward a port")?;
        forwarding.forwards(&stored.sandbox).await
    }

    /// Copy a host path into a sandbox.
    pub async fn upload(
        &self,
        name: &str,
        source: &std::path::Path,
        destination: &str,
    ) -> Result<Performed<()>, Error> {
        let _lock = self.acquire_lock(name, "upload").await?;
        let recovery = self.ensure_live_locked(name, PausedPolicy::Allow).await?;
        let stored = self.stored(name)?;
        let selected = self
            .select_for(&stored.sandbox, "upload into the sandbox")
            .await?;
        let reconciler = Reconciler::new(&self.vcs, &stored, &selected, &self.records_dir);
        let before = reconciler.before(Action::Tool).await?;
        selected
            .core()
            .upload(&stored.sandbox, source, destination)
            .await?;
        let dropped = before.dropped;
        match reconciler
            .after("litterbox: snapshot after an upload")
            .await
        {
            Ok(mut reconciled) => {
                if reconciled.dropped.is_none() {
                    reconciled.dropped = dropped;
                }
                Ok(Performed::fresh(())
                    .or_recovery(recovery)
                    .with_reconciliation(reconciled))
            }
            Err(error) => {
                // The upload landed. Report the recording failure separately
                // rather than asking the caller to repeat the upload.
                tracing::warn!(
                    sandbox = %name,
                    %error,
                    "the upload finished but its snapshot failed"
                );
                Ok(Performed::fresh(())
                    .or_recovery(recovery)
                    .with_recording_error(error.to_string()))
            }
        }
    }

    /// Copy a sandbox path out to the host.
    pub async fn download(
        &self,
        name: &str,
        source: &str,
        destination: &std::path::Path,
    ) -> Result<Performed<()>, Error> {
        let _lock = self.acquire_lock(name, "download").await?;
        let recovery = self.ensure_live_locked(name, PausedPolicy::Allow).await?;
        let stored = self.stored(name)?;
        let selected = self
            .select_for(&stored.sandbox, "download from the sandbox")
            .await?;
        let reconciler = Reconciler::new(&self.vcs, &stored, &selected, &self.records_dir);
        let reconciliation = reconciler.before(Action::Tool).await?;
        selected
            .core()
            .download(&stored.sandbox, source, destination, None)
            .await?;
        Ok(Performed::fresh(())
            .or_recovery(recovery)
            .with_reconciliation(reconciliation))
    }

    /// Download the workspace and commit it to the sandbox's snapshot branch.
    pub async fn snapshot(&self, name: &str, message: &str) -> Result<Performed<()>, Error> {
        let _lock = self.acquire_lock(name, "snapshot").await?;
        refuse_while_publishing(
            self.stored(name)?.resolution.as_ref(),
            "snapshot the workspace",
        )?;
        let recovery = self.ensure_live_locked(name, PausedPolicy::Allow).await?;
        let stored = self.stored(name)?;
        let selected = self
            .select_for(&stored.sandbox, "snapshot the workspace")
            .await?;
        let reconciler = Reconciler::new(&self.vcs, &stored, &selected, &self.records_dir);
        let reconciled = reconciler.snapshot(message).await?;
        Ok(Performed::fresh(())
            .or_recovery(recovery)
            .with_reconciliation(reconciled))
    }

}
