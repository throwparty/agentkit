use crate::orchestrator::outcome::Performed;
use crate::orchestrator::reconcile::Reconciler;
use crate::orchestrator::resolve::refuse_while_publishing;
use crate::orchestrator::source::Action;
use crate::sandbox::contract::{Error, Execution, Inspection};

use super::{PausedPolicy, Sandboxes};

impl Sandboxes {
    /// Run a command in a sandbox.
    pub async fn exec(
        &self,
        name: &str,
        command: &[String],
    ) -> Result<Performed<Execution>, Error> {
        let name = self.valid_name(name)?;
        let _lock = self.acquire_lock(&name, "exec").await?;
        refuse_while_publishing(self.stored(&name)?.resolution.as_ref(), "run a command")?;
        let recovery = self.ensure_live_locked(&name, PausedPolicy::Refuse).await?;
        let stored = self.stored(&name)?;
        let selected = self.select_for(&stored.sandbox, "run a command").await?;
        let reconciler = Reconciler::new(&self.vcs, &stored, &selected, &self.records_dir);
        let before = reconciler.before(Action::Tool).await?;

        let result = selected.core().exec(&stored.sandbox, command).await;
        match &result {
            Ok(execution) => {
                tracing::info!(sandbox = %name, exit_code = execution.exit_code, "command finished");
            }
            Err(error) => {
                tracing::error!(sandbox = %name, %error, "command failed");
            }
        }
        let value = result?;
        let dropped = before.dropped;
        match reconciler
            .after("litterbox: snapshot after a command")
            .await
        {
            Ok(mut reconciled) => {
                if reconciled.dropped.is_none() {
                    reconciled.dropped = dropped;
                }
                Ok(Performed::fresh(value)
                    .or_recovery(recovery)
                    .with_reconciliation(reconciled))
            }
            Err(error) => {
                // The command already ran. Failing here would discard its
                // output and invite the caller to run it a second time.
                tracing::warn!(
                    sandbox = %name,
                    %error,
                    "the command finished but its snapshot failed"
                );
                Ok(Performed::fresh(value)
                    .or_recovery(recovery)
                    .with_recording_error(error.to_string()))
            }
        }
    }

    /// Describe a sandbox.
    pub async fn inspect(&self, name: &str) -> Result<Inspection, Error> {
        let stored = self.stored(name)?;
        let selected = self
            .select_for(&stored.sandbox, "inspect the sandbox")
            .await?;
        selected.core().inspect(&stored.sandbox).await
    }

    /// The path the sandbox sees its workspace at.
    pub async fn workspace(&self, name: &str) -> Result<String, Error> {
        Ok(self.inspect(name).await?.workspace)
    }

    /// The program and leading arguments that evaluate a shell string in the
    /// sandbox.
    pub async fn shell(&self, name: &str) -> Result<Vec<String>, Error> {
        let stored = self.stored(name)?;
        let selected = self.select_for(&stored.sandbox, "run a command").await?;
        selected.core().shell(&stored.sandbox)
    }
}
