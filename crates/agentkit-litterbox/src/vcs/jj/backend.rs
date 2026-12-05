//! The backend value and the clone lock.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::domain::SandboxError;
use crate::process::{CommandRunner, SystemRunner};
use crate::vcs::Error;

use super::clone;
use super::ops;

/// Held while a jj mutation runs: the in-process mutex plus the cross-process
/// clone lock.
pub(super) struct Guard<'a> {
    _local: std::sync::MutexGuard<'a, ()>,
    _file: clone::Lock,
}

/// A jj-backed VCS.
pub struct JjVcs {
    pub(super) root: PathBuf,
    pub(super) host: PathBuf,
    pub(super) lock: Mutex<()>,
    pub(super) config: Option<String>,
    pub(super) runner: Arc<dyn CommandRunner>,
}

pub(super) fn system_runner() -> SystemRunner {
    SystemRunner::with_budgets(Duration::from_secs(30), Duration::from_secs(5 * 60))
}

/// The clone path for one project.
pub(crate) fn store_path(project_slug: &str) -> PathBuf {
    clone::root(project_slug)
}

impl JjVcs {
    /// Build the backend for one project.
    pub fn open(project_slug: &str, config: Option<String>) -> Result<Self, SandboxError> {
        let host = std::env::current_dir().map_err(SandboxError::Io)?;
        Self::open_at_root(clone::root(project_slug), host, config)
    }

    /// Build a backend over explicit storage and host paths.
    pub(crate) fn open_at_root(
        root: PathBuf,
        host: PathBuf,
        config: Option<String>,
    ) -> Result<Self, SandboxError> {
        let runner: Arc<dyn CommandRunner> = Arc::new(system_runner());
        ops::probe(runner.as_ref(), &host)
            .map_err(|error| SandboxError::Config(error.to_string()))?;
        let vcs = Self {
            root,
            host,
            lock: Mutex::new(()),
            config,
            runner,
        };
        vcs.apply_config()
            .map_err(|error| SandboxError::Config(error.to_string()))?;
        let guard = vcs
            .lock()
            .map_err(|error| SandboxError::Config(error.to_string()))?;
        vcs.sync_bookmarks()
            .map_err(|error| SandboxError::Config(error.to_string()))?;
        drop(guard);
        Ok(vcs)
    }

    pub(super) fn runner(&self) -> &dyn CommandRunner {
        self.runner.as_ref()
    }

    pub(super) fn lock(&self) -> Result<Guard<'_>, Error> {
        self.lock_with_budget(Duration::from_secs(30))
    }

    pub(super) fn lock_with_budget(&self, timeout: Duration) -> Result<Guard<'_>, Error> {
        let deadline = Instant::now() + timeout;
        let local = loop {
            match self.lock.try_lock() {
                Ok(local) => break local,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(Error::Backend {
                            operation: "lock the jj clone".to_string(),
                            message: format!(
                                "timed out waiting for the local clone lock at {}",
                                self.root.display()
                            ),
                        });
                    }
                    std::thread::sleep(std::cmp::min(Duration::from_millis(10), deadline - now));
                }
            }
        };
        let file = clone::lock_with_timeout(
            &self.root,
            deadline.saturating_duration_since(Instant::now()),
        )?;
        Ok(Guard {
            _local: local,
            _file: file,
        })
    }
}

#[cfg(test)]
impl JjVcs {
    /// Build a backend over an explicit clone, for tests without the data dir.
    pub(crate) fn open_at(root: PathBuf, host: PathBuf) -> Result<Self, SandboxError> {
        Self::open_at_root(root, host, None)
    }

    /// Attach a runner for deterministic fault injection.
    pub(crate) fn with_runner(mut self, runner: Arc<dyn CommandRunner>) -> Self {
        self.runner = runner;
        self
    }

    /// Attach a config string for tests that do not go through `open`.
    pub(crate) fn with_config(mut self, config: Option<String>) -> Self {
        self.config = config;
        self
    }
}
