use crate::orchestrator::error::contract_error;

use crate::backends;
use crate::metadata_store::{self, LoadedSandbox, StoredSandbox};

use crate::sandbox::contract::{Error, SandboxRecord};
use crate::sandbox::selected::Selected;

use super::{Sandboxes, refs::unsupported};

impl Sandboxes {
    pub(super) fn stored(&self, name: &str) -> Result<StoredSandbox, Error> {
        let name = self.valid_name(name)?;
        match metadata_store::load_sandbox_at(&self.records_dir, &name)? {
            Some(LoadedSandbox::Current(stored)) => {
                self.ensure_tool(&stored)?;
                Ok(*stored)
            }
            Some(LoadedSandbox::Corrupt { path, reason }) => Err(Error::failed(format!(
                "sandbox '{name}' has an unreadable record at {}: {reason}",
                path.display()
            ))),
            None => Err(Error::NotFound {
                name: name.to_string(),
            }),
        }
    }

    /// Refuse a record whose source belongs to another tool.
    ///
    /// The orchestrator holds one backend, so a record it cannot serve is an
    /// error rather than something to reinterpret with the wrong backend.
    pub(super) fn ensure_tool(&self, stored: &StoredSandbox) -> Result<(), Error> {
        let tool = stored.vcs();
        if tool == self.tool() {
            return Ok(());
        }
        Err(Error::failed(format!(
            "sandbox '{}' uses the {tool} VCS but this orchestrator serves {}; the backend is \
             selected from the record at composition, so this is a bug in the caller",
            stored.sandbox.name,
            self.tool()
        )))
    }

    /// Whether this project and the selected backend own the record.
    pub(super) fn ensure_owned(
        &self,
        record: &SandboxRecord,
        backend: &str,
        operation: &str,
    ) -> Result<(), Error> {
        if record.project_slug != self.project_slug {
            return Err(Error::failed(format!(
                "sandbox '{}' belongs to project '{}', not '{}'",
                record.name, record.project_slug, self.project_slug
            )));
        }
        if record.backend != backend {
            return Err(unsupported(
                operation,
                record,
                "the backend that created the sandbox",
                &format!(
                    "it was created by the {} backend, not {backend}",
                    record.backend
                ),
                &format!("select the {} backend to operate on it", record.backend),
            ));
        }
        Ok(())
    }

    pub(super) async fn select_for(
        &self,
        record: &SandboxRecord,
        operation: &str,
    ) -> Result<Selected, Error> {
        if let Some(fixed) = &self.fixed {
            self.ensure_owned(record, fixed.name(), operation)?;
            return Ok(fixed.clone());
        }
        let selected = backends::selected_name(&self.config);
        self.ensure_owned(record, selected, operation)?;
        self.selected_for_operation(operation).await
    }

    /// The selected backend, revalidated for every operation.
    pub(super) async fn selected_for_operation(&self, operation: &str) -> Result<Selected, Error> {
        if let Some(fixed) = &self.fixed {
            return Ok(fixed.clone());
        }
        // Readiness is checked before every operation so a backend that
        // disappeared since the last call is not reused from the cache.
        backends::select_as(&self.config, operation).await
    }

    /// Attach the project's store to the checkout as a remote.
    ///
    /// Returns the store path and whether the remote was added; false means the
    /// name already points at the store.
    pub fn expose_remote(&self, name: &str) -> Result<(std::path::PathBuf, bool), Error> {
        let Some(store) = self.vcs.state_path() else {
            return Err(Error::failed("this VCS has no sandbox store"));
        };
        if !store.is_dir() {
            return Err(Error::failed(format!(
                "this project has no sandbox store at '{}' yet; create a sandbox first",
                store.display()
            )));
        }
        let added = self.vcs.expose(name).map_err(contract_error)?;
        Ok((store, added))
    }
    pub(super) fn valid_name(&self, name: &str) -> Result<String, Error> {
        crate::domain::slugify_name(name).map_err(|error| Error::failed(error.to_string()))
    }
}
