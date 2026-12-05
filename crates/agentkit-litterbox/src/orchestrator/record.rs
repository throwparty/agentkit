use std::path::Path;

use crate::config::Config;
use crate::domain::{SandboxError, ScmMode};
use crate::metadata_store;

/// The project slug from configuration, or the directory name.
///
/// A configured slug becomes a path component, so it is validated rather than
/// trusted: a value the slug rules would change is refused, naming the setting.
pub fn resolve_project_slug(config: &Config) -> Result<String, SandboxError> {
    Ok(format!("{}-{}", base_slug(config)?, namespace_suffix()))
}

/// The backend and backend-specific storage a record names.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RecordedSource {
    /// A Git branch in the host repository or the project's bare clone.
    Git { mode: ScmMode },
    /// A jj branch in the project's clone.
    Jj,
    /// A tool this build cannot serve, retained so composition can name it.
    Unsupported { tool: String },
}

impl RecordedSource {
    /// The persisted VCS tool name.
    pub fn tool(&self) -> &str {
        match self {
            Self::Git { .. } => "git",
            Self::Jj => "jj",
            Self::Unsupported { tool } => tool,
        }
    }

    fn from_stored(stored: &metadata_store::StoredSandbox) -> Self {
        match stored.vcs() {
            "git" => Self::Git {
                mode: if stored.remote {
                    ScmMode::Remote
                } else {
                    ScmMode::Direct
                },
            },
            "jj" => Self::Jj,
            tool => Self::Unsupported {
                tool: tool.to_string(),
            },
        }
    }
}

/// The backend a named sandbox records, when the record can be read.
///
/// A missing or unreadable record is not an error here: the orchestrator
/// reports it with its own remedy once it is built.
pub fn recorded_tool(config: &Config, name: &str) -> Result<Option<RecordedSource>, SandboxError> {
    let name = crate::domain::slugify_name(name)?;
    let project_slug = resolve_project_slug(config)?;
    let dir = metadata_store::directory(&project_slug);
    recorded_tool_in(&dir, &name)
}

/// The backend a record names, read from an explicit directory.
pub fn recorded_tool_in(dir: &Path, name: &str) -> Result<Option<RecordedSource>, SandboxError> {
    let name = crate::domain::slugify_name(name)?;
    Ok(match metadata_store::load_sandbox_at(dir, &name) {
        Ok(Some(metadata_store::LoadedSandbox::Current(stored))) => {
            Some(RecordedSource::from_stored(&stored))
        }
        _ => None,
    })
}

/// The slug without the namespace suffix: what pre-change records are keyed on.
fn base_slug(config: &Config) -> Result<String, SandboxError> {
    let base = match &config.project.slug {
        Some(configured) => {
            let slug = crate::domain::slugify_name(configured)?;
            if &slug != configured {
                return Err(SandboxError::Config(format!(
                    "project.slug '{configured}' is not a valid slug; use '{slug}'"
                )));
            }
            slug
        }
        None => directory_slug(),
    };

    Ok(if base.is_empty() {
        "project".to_string()
    } else {
        base
    })
}

/// A stable, short suffix for the current repository.
fn namespace_suffix() -> String {
    let path = std::env::current_dir()
        .and_then(|dir| dir.canonicalize())
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "unknown".to_string());

    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in path.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    // The low 32 bits, as every existing namespace, metadata directory and
    // consent entry was built: `08x` is a minimum width, so the full hash
    // would rename existing projects.
    format!("{:08x}", hash as u32)
}

fn directory_slug() -> String {
    std::env::current_dir()
        .ok()
        .as_ref()
        .and_then(|dir| dir.file_name())
        .and_then(|name| name.to_str())
        .map(crate::domain::slugify)
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::{RecordedSource, namespace_suffix, recorded_tool_in, resolve_project_slug};
    use crate::config::{Config, ProjectConfig};
    use crate::domain::{SandboxError, ScmMode};
    use crate::metadata_store::{StoredSandbox, store_sandbox_at};
    use crate::sandbox::contract::SandboxRecord;
    use tempfile::TempDir;

    fn stored(name: &str) -> StoredSandbox {
        StoredSandbox {
            sandbox: SandboxRecord {
                name: name.to_string(),
                backend: "docker".to_string(),
                project_slug: "project".to_string(),
                data: toml::Value::Table(Default::default()),
            },
            branch_name: format!("litterbox/{name}"),
            remote: true,
            binding: None,
            vcs: Some("jj".to_string()),
            merge: None,
            resolution: None,
            restore: None,
        }
    }

    #[test]
    fn the_namespace_suffix_stays_eight_lowercase_hex_digits() {
        let suffix = namespace_suffix();
        assert_eq!(suffix.len(), 8, "{suffix}");
        assert!(
            suffix
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
            "{suffix}"
        );
    }

    #[test]
    fn a_configured_slug_wins_over_the_directory_name() {
        let config = Config {
            project: ProjectConfig {
                slug: Some("chosen".to_string()),
                backends: None,
            },
            ..Config::default()
        };
        let slug = resolve_project_slug(&config).expect("slug");
        assert!(slug.starts_with("chosen-"), "{slug}");
        assert!(slug.len() > "chosen-".len(), "{slug}");
    }

    #[test]
    fn an_absent_slug_falls_back_to_the_directory_name() {
        let slug = resolve_project_slug(&Config::default()).expect("slug");
        assert!(!slug.is_empty());
        assert!(!slug.contains('.'));
    }

    #[test]
    fn a_configured_slug_that_is_a_path_is_refused() {
        let config = Config {
            project: ProjectConfig {
                slug: Some("../../etc".to_string()),
                backends: None,
            },
            ..Config::default()
        };
        let error = resolve_project_slug(&config).expect_err("path slug refused");
        assert!(error.to_string().contains("project.slug"), "{error}");
    }

    #[test]
    fn a_canonical_name_loads_its_record() {
        let records = TempDir::new().expect("records");
        store_sandbox_at(records.path(), "demo", &stored("demo")).expect("store");

        assert_eq!(
            recorded_tool_in(records.path(), "demo").expect("lookup"),
            Some(RecordedSource::Jj)
        );
    }

    #[test]
    fn stored_git_modes_and_unsupported_tools_keep_their_own_vocabulary() {
        let mut record = stored("demo");
        record.vcs = Some("git".to_string());
        record.remote = false;
        assert_eq!(
            RecordedSource::from_stored(&record),
            RecordedSource::Git {
                mode: ScmMode::Direct,
            }
        );

        record.remote = true;
        assert_eq!(
            RecordedSource::from_stored(&record),
            RecordedSource::Git {
                mode: ScmMode::Remote,
            }
        );

        record.vcs = Some("jj".to_string());
        assert_eq!(RecordedSource::from_stored(&record), RecordedSource::Jj);

        record.vcs = Some("hg".to_string());
        assert_eq!(
            RecordedSource::from_stored(&record),
            RecordedSource::Unsupported {
                tool: "hg".to_string(),
            }
        );
    }

    #[test]
    fn a_name_is_canonicalised_before_the_record_lookup() {
        let records = TempDir::new().expect("records");
        store_sandbox_at(records.path(), "demo-sandbox", &stored("demo-sandbox")).expect("store");

        assert!(
            recorded_tool_in(records.path(), "Demo Sandbox")
                .expect("lookup")
                .is_some()
        );
    }

    #[test]
    fn traversal_cannot_select_a_matching_record_outside_the_directory() {
        let root = TempDir::new().expect("root");
        let records = root.path().join("records");
        store_sandbox_at(root.path(), "outside", &stored("outside")).expect("store outside");

        assert_eq!(
            recorded_tool_in(&records, "../outside").expect("safe lookup"),
            None,
            "the outside TOML must never be selected"
        );
    }

    #[test]
    fn an_absolute_path_cannot_select_a_matching_record_outside_the_directory() {
        let root = TempDir::new().expect("root");
        let records = root.path().join("records");
        store_sandbox_at(root.path(), "outside", &stored("outside")).expect("store outside");
        let absolute = root.path().join("outside");

        assert_eq!(
            recorded_tool_in(&records, absolute.to_str().expect("UTF-8 path"))
                .expect("safe lookup"),
            None,
            "the outside TOML must never be selected"
        );
    }

    #[test]
    fn separators_cannot_select_a_record_in_another_directory() {
        let root = TempDir::new().expect("root");
        let records = root.path().join("records");
        let nested = root.path().join("nested");
        store_sandbox_at(&nested, "outside", &stored("outside")).expect("store outside");

        for name in ["nested/outside", "nested\\outside"] {
            assert_eq!(
                recorded_tool_in(&records, name).expect("safe lookup"),
                None,
                "{name:?} must not escape the record directory"
            );
        }
    }

    #[test]
    fn an_empty_canonical_name_is_refused_before_the_record_lookup() {
        let records = TempDir::new().expect("records");

        for name in ["", "----", "..."] {
            assert!(matches!(
                recorded_tool_in(records.path(), name),
                Err(SandboxError::InvalidName { .. })
            ));
        }
    }

    #[test]
    fn missing_and_corrupt_records_still_select_no_source() {
        let records = TempDir::new().expect("records");
        assert_eq!(
            recorded_tool_in(records.path(), "missing").expect("missing lookup"),
            None
        );

        std::fs::write(records.path().join("corrupt.toml"), "not TOML").expect("corrupt record");
        assert_eq!(
            recorded_tool_in(records.path(), "corrupt").expect("corrupt lookup"),
            None
        );
    }
}
