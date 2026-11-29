use std::path::Path;

use crate::config::Config;
use crate::domain::SandboxError;
use crate::metadata_store;

/// The project slug from configuration, or the directory name.
///
/// A configured slug becomes a path component, so it is validated rather than
/// trusted: a value the slug rules would change is refused, naming the setting.
pub fn resolve_project_slug(config: &Config) -> Result<String, SandboxError> {
    Ok(format!("{}-{}", base_slug(config)?, namespace_suffix()))
}

/// The backend a record names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedSource {
    /// The VCS tool that owns the sandbox's source.
    pub tool: String,
    /// Whether the Git branch lives in a bare clone rather than the host
    /// repository.
    pub remote: bool,
}

/// The backend a named sandbox records, when the record can be read.
///
/// A missing or unreadable record is not an error here: the orchestrator
/// reports it with its own remedy once it is built.
pub fn recorded_tool(config: &Config, name: &str) -> Option<RecordedSource> {
    let project_slug = resolve_project_slug(config).ok()?;
    let dir = metadata_store::directory(&project_slug);
    recorded_tool_in(&dir, name)
}

/// The backend a record names, read from an explicit directory.
pub fn recorded_tool_in(dir: &Path, name: &str) -> Option<RecordedSource> {
    match metadata_store::load_sandbox_at(dir, name) {
        Ok(Some(metadata_store::LoadedSandbox::Current(stored))) => Some(RecordedSource {
            tool: stored.vcs().to_string(),
            remote: stored.remote,
        }),
        _ => None,
    }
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
    use super::{namespace_suffix, resolve_project_slug};
    use crate::config::{Config, ProjectConfig};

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
}
