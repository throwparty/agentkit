use crate::backends;
use crate::metadata_store::StoredSandbox;
use crate::sandbox::contract::Error;

use super::Sandboxes;

impl Sandboxes {
    /// Pause a sandbox, when its mechanism can.
    pub async fn pause(&self, name: &str) -> Result<(), Error> {
        let name = self.valid_name(name)?;
        let _lock = self.acquire_lock(&name, "pause").await?;
        let stored = self.stored(&name)?;
        self.pause_stored(&stored).await
    }

    /// Resume a paused sandbox, when its mechanism can.
    pub async fn resume(&self, name: &str) -> Result<(), Error> {
        let name = self.valid_name(name)?;
        let _lock = self.acquire_lock(&name, "resume").await?;
        let stored = self.stored(&name)?;
        let selected = self.select_for(&stored.sandbox, "resume").await?;
        let lifecycle = selected.lifecycle_or_unsupported("resume")?;
        lifecycle.resume(&stored.sandbox).await
    }

    async fn pause_stored(&self, stored: &StoredSandbox) -> Result<(), Error> {
        let selected = self.select_for(&stored.sandbox, "pause").await?;
        let lifecycle = selected.lifecycle_or_unsupported("pause")?;
        lifecycle.pause(&stored.sandbox).await
    }

    /// Pause every sandbox in this project, skipping any that have gone.
    pub async fn pause_listed(&self) -> Result<crate::orchestrator::PauseSummary, Error> {
        let mut names: Vec<String> = self
            .list()?
            .sandboxes
            .into_iter()
            .map(|record| record.name)
            .collect();
        names.sort();

        let mut summary = crate::orchestrator::PauseSummary::default();
        for name in names {
            let guard = match self.acquire_lock(&name, "bulk-pause").await {
                Ok(guard) => guard,
                Err(error @ Error::Locked { .. }) => {
                    tracing::warn!(sandbox = %name, %error, "the sandbox could not be paused");
                    summary.failures.push(format!("{name}: {error}"));
                    continue;
                }
                Err(error) => return Err(error),
            };

            // The enumeration is only a list of names. Reload the record and
            // revalidate ownership while holding this name's guard.
            let stored = match self.stored(&name) {
                Ok(stored) => stored,
                Err(error) => {
                    drop(guard);
                    if error.is_not_found() {
                        summary.skipped += 1;
                    } else {
                        tracing::warn!(sandbox = %name, %error, "the sandbox could not be paused");
                        summary.failures.push(format!("{name}: {error}"));
                    }
                    continue;
                }
            };
            let selected_name = self
                .fixed
                .as_ref()
                .map(|selected| selected.name().to_string())
                .unwrap_or_else(|| backends::selected_name(&self.config).to_string());
            if let Err(error) = self.ensure_owned(&stored.sandbox, &selected_name, "pause") {
                summary.skipped += 1;
                tracing::warn!(
                    sandbox = %name,
                    %error,
                    "the sandbox belongs elsewhere and was skipped"
                );
                drop(guard);
                continue;
            }

            let result = self.pause_stored(&stored).await;
            drop(guard);
            match result {
                Ok(()) => summary.paused += 1,
                Err(error) if error.is_not_found() => summary.skipped += 1,
                Err(error) => {
                    tracing::warn!(sandbox = %name, %error, "the sandbox could not be paused");
                    summary.failures.push(format!("{name}: {error}"));
                }
            }
        }
        Ok(summary)
    }

}
