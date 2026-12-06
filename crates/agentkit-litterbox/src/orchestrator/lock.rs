//! One mutation at a time, per project and sandbox name.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio::time::Instant;

use crate::sandbox::contract::Error;

/// The production bounds for acquiring one sandbox lock.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Policy {
    /// The total time shared by the in-process and file-lock waits.
    pub(crate) timeout: Duration,
    /// The delay between non-blocking acquisition attempts.
    pub(crate) retry_interval: Duration,
    /// How long contention may continue before a warning is logged.
    pub(crate) contention_warning: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            retry_interval: Duration::from_millis(25),
            contention_warning: Duration::from_secs(1),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    Waiting,
    Contended,
    Acquired,
    TimedOut,
    Released {
        /// How long the guard covered its operation.
        held: Duration,
    },
}

pub(crate) type Observer = Arc<dyn Fn(Event, &str, &str, &Path) + Send + Sync + 'static>;

/// A held per-sandbox lock.
pub struct Guard {
    _file: Option<std::fs::File>,
    _local: OwnedMutexGuard<()>,
    name: String,
    path: PathBuf,
    operation: &'static str,
    acquired_at: Instant,
    observer: Observer,
}

impl std::fmt::Debug for Guard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Guard")
            .field("name", &self.name)
            .field("path", &self.path)
            .field("operation", &self.operation)
            .finish_non_exhaustive()
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let held = self.acquired_at.elapsed();
        tracing::debug!(
            sandbox = %self.name,
            operation = self.operation,
            lock_path = %self.path.display(),
            hold_ms = held.as_millis(),
            "releasing sandbox lock"
        );
        (self.observer)(
            Event::Released { held },
            &self.name,
            self.operation,
            &self.path,
        );
    }
}

/// Acquire the lock for one sandbox with the production wait policy.
///
/// The in-process guard serialises threads in this process; the advisory file
/// lock serialises separate processes such as a CLI invocation and the MCP
/// server. The file lock is released when the descriptor closes, including on
/// process exit.
pub async fn acquire(records_dir: &Path, name: &str) -> Result<Guard, Error> {
    acquire_with_policy(records_dir, name, Policy::default()).await
}

/// Acquire the lock under one deadline shared by both locking mechanisms.
pub(crate) async fn acquire_with_policy(
    records_dir: &Path,
    name: &str,
    policy: Policy,
) -> Result<Guard, Error> {
    acquire_with_policy_for(records_dir, name, "mutation", policy, None).await
}

/// Acquire a labelled lock, optionally reporting events to a test observer.
pub(crate) async fn acquire_with_policy_for(
    records_dir: &Path,
    name: &str,
    operation: &'static str,
    policy: Policy,
    observer: Option<Observer>,
) -> Result<Guard, Error> {
    let deadline = Instant::now() + policy.timeout;
    acquire_with_deadline_observed(
        records_dir,
        name,
        operation,
        policy,
        deadline,
        observer.unwrap_or_else(|| Arc::new(|_, _, _, _| {})),
    )
    .await
}

#[cfg(test)]
async fn acquire_with_deadline(
    records_dir: &Path,
    name: &str,
    policy: Policy,
    deadline: Instant,
) -> Result<Guard, Error> {
    acquire_with_deadline_observed(
        records_dir,
        name,
        "test",
        policy,
        deadline,
        Arc::new(|_, _, _, _| {}),
    )
    .await
}

async fn acquire_with_deadline_observed(
    records_dir: &Path,
    name: &str,
    operation: &'static str,
    policy: Policy,
    deadline: Instant,
    on_event: Observer,
) -> Result<Guard, Error> {
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(std::path::Component::Normal(_)))
        || components.next().is_some()
    {
        return Err(Error::failed(
            "a sandbox lock name must be one normal path component",
        ));
    }
    let started = Instant::now();
    let key = records_dir.join(name);
    let local = local_lock(&key);
    let directory = records_dir.join(".locks");
    std::fs::create_dir_all(&directory).map_err(|error| {
        Error::failed(format!(
            "{} could not be created: {error}",
            directory.display()
        ))
    })?;
    let path = directory.join(format!("{name}.lock"));

    tracing::debug!(
        sandbox = name,
        operation,
        lock_path = %path.display(),
        timeout_ms = policy.timeout.as_millis(),
        "waiting for sandbox lock"
    );
    on_event(Event::Waiting, name, operation, &path);

    let mut attempts = 0_u64;
    let mut warned = false;
    loop {
        attempts += 1;
        if let Ok(local_guard) = local.clone().try_lock_owned() {
            let attempt_path = path.clone();
            let attempt = tokio::task::spawn_blocking(move || open_and_try_lock(&attempt_path))
                .await
                .map_err(|error| {
                    Error::failed(format!("the sandbox lock task failed: {error}"))
                })??;
            if let FileLock::Acquired(file) = attempt {
                tracing::debug!(
                    sandbox = name,
                    operation,
                    lock_path = %path.display(),
                    waited_ms = started.elapsed().as_millis(),
                    attempts,
                    "acquired sandbox lock"
                );
                on_event(Event::Acquired, name, operation, &path);
                return Ok(Guard {
                    _file: Some(file),
                    _local: local_guard,
                    name: name.to_string(),
                    path,
                    operation,
                    acquired_at: Instant::now(),
                    observer: on_event,
                });
            }
            // Do not hold the in-process lock while another process owns the
            // file lock. Every contender gets to retry under its own deadline.
            drop(local_guard);
        }

        on_event(Event::Contended, name, operation, &path);
        let waited = started.elapsed();
        if !warned && waited >= policy.contention_warning {
            tracing::warn!(
                sandbox = name,
                operation,
                lock_path = %path.display(),
                waited_ms = waited.as_millis(),
                "sandbox lock is contended"
            );
            warned = true;
        }

        let now = Instant::now();
        if now >= deadline {
            let waited = started.elapsed();
            tracing::warn!(
                sandbox = name,
                operation,
                lock_path = %path.display(),
                waited_ms = waited.as_millis(),
                attempts,
                "sandbox lock acquisition timed out"
            );
            on_event(Event::TimedOut, name, operation, &path);
            return Err(Error::Locked {
                name: name.to_string(),
                path,
                waited,
            });
        }
        tokio::time::sleep_until(std::cmp::min(now + policy.retry_interval, deadline)).await;
    }
}

fn local_lock(key: &Path) -> Arc<AsyncMutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<AsyncMutex<()>>>>> = OnceLock::new();
    let locks = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = locks.lock().unwrap_or_else(|poison| poison.into_inner());
    locks
        .entry(key.to_path_buf())
        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
        .clone()
}

enum FileLock {
    Acquired(std::fs::File),
    Contended,
}

/// Try to take the file lock without blocking.
///
/// The lock belongs to the open file description, so a process forked while the
/// descriptor was open shares it and keeps it alive until it execs. A guard that
/// has just been dropped therefore does not make the lock immediately free, and
/// callers have to retry rather than assume a single attempt can succeed.
fn open_and_try_lock(path: &Path) -> Result<FileLock, Error> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|error| {
            Error::failed(format!("{} could not be opened: {error}", path.display()))
        })?;

    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        // SAFETY: flock operates on an open descriptor and holds no memory
        // invariants. LOCK_NB makes each blocking-pool task finite; the async
        // caller owns retries, cancellation and the shared deadline.
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
                return Ok(FileLock::Contended);
            }
            return Err(Error::failed(format!(
                "{} could not be locked: {error}",
                path.display()
            )));
        }
    }

    #[cfg(not(unix))]
    let _ = path;

    Ok(FileLock::Acquired(file))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tempfile::TempDir;
    use tokio::sync::Notify;
    use tokio::time::Instant;

    use super::{
        Event, FileLock, Guard, acquire, acquire_with_deadline, acquire_with_deadline_observed,
        acquire_with_policy,
    };
    use crate::sandbox::contract::Error;

    fn immediate_policy() -> super::Policy {
        super::Policy {
            timeout: Duration::ZERO,
            retry_interval: Duration::ZERO,
            contention_warning: Duration::ZERO,
        }
    }

    fn recovery_policy() -> super::Policy {
        super::Policy {
            timeout: Duration::from_secs(1),
            retry_interval: Duration::from_millis(1),
            contention_warning: Duration::ZERO,
        }
    }

    fn lock_path(records: &Path, name: &str) -> PathBuf {
        records.join(".locks").join(format!("{name}.lock"))
    }

    fn assert_locked(error: Error, name: &str, path: &Path) -> Duration {
        match error {
            Error::Locked {
                name: actual_name,
                path: actual_path,
                waited,
            } => {
                assert_eq!(actual_name, name);
                assert_eq!(actual_path, path);
                waited
            }
            other => panic!("expected a lock conflict, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn path_aliases_are_refused_before_creating_lock_files() {
        let records = TempDir::new().expect("records");
        let outside = records.path().join("outside.lock");
        for name in [
            "../demo".to_string(),
            "nested/demo".to_string(),
            outside.display().to_string(),
        ] {
            acquire(records.path(), &name)
                .await
                .expect_err("a path alias is not a lock name");
            assert!(!records.path().join(".locks").exists());
            assert!(!outside.exists());
        }
    }

    #[tokio::test]
    async fn local_contention_times_out_and_recovers() {
        let records = TempDir::new().expect("records");
        let first = acquire(records.path(), "demo").await.expect("first lock");
        let error =
            acquire_with_deadline(records.path(), "demo", immediate_policy(), Instant::now())
                .await
                .expect_err("the in-process guard is held");
        assert_locked(error, "demo", &lock_path(records.path(), "demo"));

        drop(first);
        let reacquired: Guard = acquire_with_policy(records.path(), "demo", recovery_policy())
            .await
            .expect("dropping the first guard releases the local lock");
        drop(reacquired);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_contention_times_out_and_recovers() {
        let records = TempDir::new().expect("records");
        std::fs::create_dir_all(records.path().join(".locks")).expect("lock directory");
        let path = lock_path(records.path(), "demo");
        let FileLock::Acquired(file) = super::open_and_try_lock(&path).expect("external lock")
        else {
            panic!("the first file lock must succeed");
        };

        let error =
            acquire_with_deadline(records.path(), "demo", immediate_policy(), Instant::now())
                .await
                .expect_err("another descriptor holds the file lock");
        assert_locked(error, "demo", &path);

        drop(file);
        let reacquired = acquire_with_policy(records.path(), "demo", recovery_policy())
            .await
            .expect("closing the descriptor releases the file lock");
        drop(reacquired);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_a_file_wait_leaves_no_lock_or_blocking_wait_behind() {
        let records = TempDir::new().expect("records");
        std::fs::create_dir_all(records.path().join(".locks")).expect("lock directory");
        let path = lock_path(records.path(), "demo");
        let FileLock::Acquired(file) = super::open_and_try_lock(&path).expect("external lock")
        else {
            panic!("the first file lock must succeed");
        };
        let contended = Arc::new(Notify::new());
        let observed = contended.clone();
        let records_path = records.path().to_path_buf();
        let waiter = tokio::spawn(async move {
            acquire_with_deadline_observed(
                &records_path,
                "demo",
                "test",
                super::Policy {
                    timeout: Duration::from_secs(120),
                    retry_interval: Duration::from_secs(60),
                    contention_warning: Duration::ZERO,
                },
                Instant::now() + Duration::from_secs(120),
                Arc::new(move |event, _, _, _| {
                    if event == Event::Contended {
                        observed.notify_one();
                    }
                }),
            )
            .await
        });

        // The test hook runs only after the non-blocking flock attempt has
        // returned. No elapsed-time sleep is needed to reach this point.
        contended.notified().await;
        waiter.abort();
        assert!(waiter.await.expect_err("cancelled").is_cancelled());
        drop(file);

        let reacquired = acquire_with_policy(records.path(), "demo", recovery_policy())
            .await
            .expect("a cancelled waiter cannot retain either lock");
        drop(reacquired);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wait_contention_and_acquisition_logs_carry_the_lock_context() {
        let records = TempDir::new().expect("records");
        std::fs::create_dir_all(records.path().join(".locks")).expect("lock directory");
        let path = lock_path(records.path(), "demo");
        let FileLock::Acquired(file) = super::open_and_try_lock(&path).expect("external lock")
        else {
            panic!("the first file lock must succeed");
        };
        let events = Arc::new(Mutex::new(Vec::new()));

        let captured = events.clone();
        let error = acquire_with_deadline_observed(
            records.path(),
            "demo",
            "test",
            immediate_policy(),
            Instant::now(),
            Arc::new(move |event, name, operation, path| {
                captured.lock().expect("events").push((
                    event,
                    name.to_string(),
                    operation.to_string(),
                    path.to_path_buf(),
                ));
            }),
        )
        .await
        .expect_err("contended");
        assert_locked(error, "demo", &path);
        drop(file);

        let captured = events.clone();
        let acquired = acquire_with_deadline_observed(
            records.path(),
            "demo",
            "test",
            recovery_policy(),
            Instant::now() + Duration::from_secs(1),
            Arc::new(move |event, name, operation, path| {
                captured.lock().expect("events").push((
                    event,
                    name.to_string(),
                    operation.to_string(),
                    path.to_path_buf(),
                ));
            }),
        )
        .await
        .expect("acquired after release");
        drop(acquired);

        let events = events.lock().expect("events");
        let phases: Vec<Event> = events.iter().map(|(event, _, _, _)| *event).collect();
        assert_eq!(
            &phases[..4],
            &[
                Event::Waiting,
                Event::Contended,
                Event::TimedOut,
                Event::Waiting,
            ]
        );
        // A child forked while another thread held the lock's descriptor keeps
        // the flock alive until it execs, so the second wait can contend before
        // it acquires.
        let retries = phases[4..]
            .iter()
            .take_while(|phase| **phase == Event::Contended)
            .count();
        assert_eq!(phases[4 + retries], Event::Acquired);
        assert_eq!(phases.len(), 4 + retries + 2);
        assert!(matches!(phases.last(), Some(Event::Released { .. })));
        for (_, name, operation, event_path) in events.iter() {
            assert_eq!(name, "demo");
            assert_eq!(operation, "test");
            assert_eq!(event_path, &path);
        }
    }
}
