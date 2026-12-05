use futures_util::StreamExt;
use std::collections::BTreeSet;

use crate::metadata_store::{self, LoadedSandbox};
use crate::orchestrator::outcome::InspectionReport;
use crate::orchestrator::report::source_state;
use crate::sandbox::contract::{Error, SandboxStatus};

use super::{Listing, Sandboxes};

impl Sandboxes {
    /// Every sandbox in this project, records first.
    pub fn list(&self) -> Result<Listing, Error> {
        let mut listing = Listing::default();
        let mut seen = BTreeSet::new();

        for entry in metadata_store::entries_in(&self.records_dir) {
            match entry.loaded {
                Ok(LoadedSandbox::Current(stored)) => {
                    if stored.vcs() == self.tool() {
                        seen.insert(entry.name.clone());
                    }
                    listing.sources.insert(
                        stored.sandbox.name.clone(),
                        source_state(&stored, None).as_str().to_string(),
                    );
                    listing.sandboxes.push(stored.sandbox);
                }
                Ok(LoadedSandbox::Corrupt { path, reason }) => {
                    seen.insert(entry.name.clone());
                    listing
                        .corrupt
                        .push(format!("{}: {reason} ({})", entry.name, path.display()));
                }
                Err(error) => {
                    seen.insert(entry.name.clone());
                    listing.corrupt.push(format!("{}: {error}", entry.name));
                }
            }
        }

        match self.vcs.sandboxes() {
            Ok(branches) => {
                for branch in branches {
                    if !seen.contains(&branch) {
                        listing.orphans.push(branch);
                    }
                }
            }
            Err(error) => listing.branch_error = Some(error.to_string()),
        }

        listing
            .sandboxes
            .sort_by(|left, right| left.name.cmp(&right.name));
        listing.corrupt.sort();
        listing.orphans.sort();
        Ok(listing)
    }

    /// The status of a sandbox, for surfaces that only need that.
    pub async fn status(&self, name: &str) -> Result<SandboxStatus, Error> {
        Ok(self.inspect(name).await?.status)
    }

    /// Inspect every sandbox in this project, constructing the backend once.
    pub async fn inspect_all(&self) -> Result<Vec<(String, InspectionReport)>, Error> {
        self.inspect_listing(self.list()?).await
    }

    /// Inspect an enumeration the caller already made.
    pub async fn inspect_listing(
        &self,
        listing: Listing,
    ) -> Result<Vec<(String, InspectionReport)>, Error> {
        let selected = match self.selected_for_operation("list").await {
            Ok(selected) => selected,
            Err(error) => {
                // The backend cannot be asked, but the records can still be
                // reported: every sandbox is unknown for the same reason.
                let backend = self
                    .fixed
                    .as_ref()
                    .map(|selected| selected.name().to_string())
                    .or_else(|| self.config.backend.clone())
                    .unwrap_or_else(|| "selected backend".to_string());
                let reason = error.to_string();
                return Ok(listing
                    .sandboxes
                    .into_iter()
                    .map(|record| {
                        (
                            record.name.clone(),
                            InspectionReport::Status {
                                name: record.name,
                                backend: backend.clone(),
                                status: SandboxStatus::Unknown,
                                reason: reason.clone(),
                            },
                        )
                    })
                    .collect());
            }
        };
        let inspections = futures_util::stream::iter(listing.sandboxes.into_iter().map(|record| {
            let selected = &selected;
            async move {
                if let Err(error) = self.ensure_owned(&record, selected.name(), "list") {
                    return (
                        record.name.clone(),
                        InspectionReport::Status {
                            name: record.name,
                            backend: selected.name().to_string(),
                            status: SandboxStatus::Error {
                                reason: error.to_string(),
                            },
                            reason: error.to_string(),
                        },
                    );
                }
                match selected.core().inspect(&record).await {
                    Ok(inspection) => (record.name, InspectionReport::Inspected(inspection)),
                    Err(error) => (
                        record.name.clone(),
                        InspectionReport::Status {
                            name: record.name,
                            backend: selected.name().to_string(),
                            status: SandboxStatus::Error {
                                reason: error.to_string(),
                            },
                            reason: error.to_string(),
                        },
                    ),
                }
            }
        }))
        .buffered(8)
        .collect::<Vec<_>>()
        .await;

        Ok(inspections)
    }
}
