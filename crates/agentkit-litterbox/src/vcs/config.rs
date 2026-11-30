//! Shared locked replacement for backend configuration overlays.

use std::path::Path;

/// Whether a caller can skip replacement when the desired bytes already exist.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplacePolicy {
    Always,
    IfChanged,
}

/// The result of a locked configuration replacement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConfigWrite {
    Written,
    Unchanged,
}

struct Lock(std::fs::File);

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Write, validate, rename, and install one overlay under an interprocess lock.
pub(crate) fn replace_locked<E: From<std::io::Error>>(
    lock_path: &Path,
    destination: &Path,
    contents: &str,
    policy: ReplacePolicy,
    validate: impl FnOnce(&Path) -> Result<(), E>,
    install: impl FnOnce(&Path) -> Result<(), E>,
) -> Result<ConfigWrite, E> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)?;
    file.lock()?;
    let _lock = Lock(file);

    if policy == ReplacePolicy::IfChanged
        && std::fs::read(destination).is_ok_and(|current| current == contents.as_bytes())
    {
        return Ok(ConfigWrite::Unchanged);
    }
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = destination
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".to_string());
    let temporary = destination.with_file_name(format!("{name}.tmp"));
    std::fs::write(&temporary, contents)?;
    if let Err(error) = validate(&temporary) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    std::fs::rename(&temporary, destination)?;
    install(destination)?;
    Ok(ConfigWrite::Written)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tempfile::TempDir;

    use super::{ConfigWrite, ReplacePolicy, replace_locked};

    #[test]
    fn replacement_removes_a_rejected_candidate() {
        let dir = TempDir::new().expect("tempdir");
        let destination = dir.path().join("config.toml");
        let temporary = dir.path().join("config.toml.tmp");
        let error = replace_locked::<std::io::Error>(
            &dir.path().join("config.lock"),
            &destination,
            "invalid",
            ReplacePolicy::Always,
            |_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid",
                ))
            },
            |_| Ok(()),
        )
        .expect_err("validation failure");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(!temporary.exists());
        assert!(!destination.exists());
    }

    #[test]
    fn replacement_serialises_validation_and_rechecks_under_the_lock() {
        let dir = TempDir::new().expect("tempdir");
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let validations = Arc::new(AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let active = Arc::clone(&active);
                let maximum = Arc::clone(&maximum);
                let validations = Arc::clone(&validations);
                let lock = dir.path().join("config.lock");
                let destination = dir.path().join("config.toml");
                scope.spawn(move || {
                    replace_locked::<std::io::Error>(
                        &lock,
                        &destination,
                        "[ui]\ncolor = \"never\"\n",
                        ReplacePolicy::IfChanged,
                        |_| {
                            let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                            maximum.fetch_max(current, Ordering::SeqCst);
                            validations.fetch_add(1, Ordering::SeqCst);
                            std::thread::yield_now();
                            active.fetch_sub(1, Ordering::SeqCst);
                            Ok(())
                        },
                        |_| Ok(()),
                    )
                    .expect("replace");
                });
            }
        });
        assert_eq!(maximum.load(Ordering::SeqCst), 1);
        assert_eq!(validations.load(Ordering::SeqCst), 1);
        assert_eq!(
            replace_locked::<std::io::Error>(
                &dir.path().join("config.lock"),
                &dir.path().join("config.toml"),
                "[ui]\ncolor = \"never\"\n",
                ReplacePolicy::IfChanged,
                |_| panic!("unchanged configuration is not validated"),
                |_| Ok(()),
            )
            .expect("unchanged"),
            ConfigWrite::Unchanged
        );
    }
}
