//! Git's configuration section, typed here and nowhere else.
//!
//! The core configuration holds this section as an untyped value; only this
//! module knows which keys Git accepts, and a key it does not accept is an
//! error rather than something silently ignored.

use serde::Deserialize;
use std::path::Path;

use crate::domain::{SandboxError, ScmMode};
use crate::sandbox::contract::WorkspaceBinding;

/// Git's keys.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GitVcsConfig {
    /// Whether snapshots go to a branch or a bare clone.
    #[serde(rename = "snapshot-mode", default)]
    pub snapshot_mode: Option<ScmMode>,
    /// How a sandbox receives its workspace.
    #[serde(default)]
    pub binding: Option<WorkspaceBinding>,
    /// Configuration applied to Litterbox's clone. Git config syntax.
    #[serde(default)]
    pub config: Option<String>,
}

impl GitVcsConfig {
    /// Parse the section from the core's untyped map.
    pub fn from_section(section: &toml::Value) -> Result<Self, String> {
        if !section.is_table() {
            return Err("vcs.git must be a table".to_string());
        }
        section
            .clone()
            .try_into()
            .map_err(|error: toml::de::Error| format!("vcs.git is not valid: {error}"))
    }
}

/// Apply a Git config string to Litterbox's clone.
///
/// The string is written to an overlay file the clone includes. The overlay is
/// replaced on every call, so an empty or absent string clears the previous
/// settings. Git validates the string before it is installed.
pub fn apply_config(store: &Path, config: Option<&str>) -> Result<(), SandboxError> {
    let lock_path = store.with_extension("litterbox.config.lock");
    let overlay = store.join("litterbox.config");
    crate::vcs::config::replace_locked::<SandboxError>(
        &lock_path,
        &overlay,
        config.unwrap_or(""),
        crate::vcs::config::ReplacePolicy::Always,
        |temporary| {
            let args = vec![
                "config".to_string(),
                "--file".to_string(),
                temporary.display().to_string(),
                "--list".to_string(),
            ];
            let checked =
                crate::vcs::git_common::command::run(None, &args).map_err(SandboxError::Config)?;
            if !checked.success() {
                return Err(SandboxError::Config(format!(
                    "vcs.git config is not valid: {}",
                    String::from_utf8_lossy(&checked.stderr).trim()
                )));
            }
            Ok(())
        },
        |overlay| {
            let overlay = overlay.canonicalize().map_err(SandboxError::Io)?;
            let args = vec![
                "--git-dir".to_string(),
                store.display().to_string(),
                "config".to_string(),
                "--replace-all".to_string(),
                "include.path".to_string(),
                overlay.display().to_string(),
            ];
            let installed =
                crate::vcs::git_common::command::run(None, &args).map_err(SandboxError::Config)?;
            if !installed.success() {
                return Err(SandboxError::Config(format!(
                    "vcs.git config could not be installed: {}",
                    String::from_utf8_lossy(&installed.stderr).trim()
                )));
            }
            Ok(())
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use tempfile::TempDir;

    use super::GitVcsConfig;
    use crate::domain::ScmMode;
    use crate::sandbox::contract::WorkspaceBinding;

    fn section(text: &str) -> toml::Value {
        toml::from_str(text).expect("section")
    }

    fn bare() -> TempDir {
        let dir = TempDir::new().expect("tempdir");
        git2::Repository::init_bare(dir.path()).expect("bare");
        dir
    }

    fn read(dir: &Path, key: &str) -> Option<String> {
        let output = Command::new("git")
            .arg("--git-dir")
            .arg(dir)
            .args(["config", "--get", key])
            .output()
            .expect("git runs");
        if output.status.success() {
            Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
        } else {
            None
        }
    }

    #[test]
    fn the_config_string_parses() {
        let config = GitVcsConfig::from_section(&section("config = 'x'")).expect("config");
        assert_eq!(config.config.as_deref(), Some("x"));
    }

    #[test]
    fn a_config_string_is_applied_and_replaced() {
        let dir = bare();
        super::apply_config(dir.path(), Some("[gc]\n\treflogExpire = 30.days\n")).expect("apply");
        assert_eq!(
            read(dir.path(), "gc.reflogExpire").as_deref(),
            Some("30.days")
        );

        super::apply_config(
            dir.path(),
            Some("[gc]\n\treflogExpireUnreachable = 7.days\n"),
        )
        .expect("replace");
        assert_eq!(read(dir.path(), "gc.reflogExpire"), None);
        assert_eq!(
            read(dir.path(), "gc.reflogExpireUnreachable").as_deref(),
            Some("7.days")
        );

        super::apply_config(dir.path(), None).expect("clear");
        assert_eq!(read(dir.path(), "gc.reflogExpireUnreachable"), None);
    }

    #[test]
    fn an_invalid_config_is_refused() {
        let dir = bare();
        let error = super::apply_config(dir.path(), Some("not a config")).expect_err("invalid");
        assert!(error.to_string().contains("vcs.git config"), "{error}");
    }

    #[test]
    fn the_snapshot_mode_parses() {
        let config =
            GitVcsConfig::from_section(&section("snapshot-mode = 'direct'")).expect("config");
        assert_eq!(config.snapshot_mode, Some(ScmMode::Direct));
    }

    #[test]
    fn the_binding_parses_and_an_absent_one_is_none() {
        let config = GitVcsConfig::from_section(&section("binding = 'bound'")).expect("config");
        assert_eq!(config.binding, Some(WorkspaceBinding::Bound));

        let config = GitVcsConfig::from_section(&section("binding = 'copied'")).expect("config");
        assert_eq!(config.binding, Some(WorkspaceBinding::Copied));

        let config =
            GitVcsConfig::from_section(&toml::Value::Table(Default::default())).expect("config");
        assert_eq!(config.binding, None, "an absent binding is not a default");
    }

    #[test]
    fn an_unknown_binding_is_refused_naming_the_values() {
        let error =
            GitVcsConfig::from_section(&section("binding = 'hardlink'")).expect_err("unknown");
        assert!(error.contains("vcs.git"), "{error}");
        assert!(
            error.contains("copied") && error.contains("bound"),
            "{error}"
        );
    }

    #[test]
    fn an_absent_mode_stays_unset() {
        let config =
            GitVcsConfig::from_section(&toml::Value::Table(Default::default())).expect("config");
        assert_eq!(config.snapshot_mode, None);
    }

    #[test]
    fn an_unknown_key_is_refused() {
        let error =
            GitVcsConfig::from_section(&section("image = 'busybox'")).expect_err("unknown key");
        assert!(error.contains("vcs.git"), "{error}");
    }
}
