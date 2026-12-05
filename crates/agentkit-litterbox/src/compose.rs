//! The composition point.
//!
//! This is the only module that constructs a VCS backend. The CLI and MCP
//! server call [`open`] for commands that name no sandbox and [`open_for`] for
//! those that do; neither they nor the orchestrator name a backend.

use std::path::Path;
use std::sync::Arc;

use crate::config::Config;
use crate::domain::{SandboxError, ScmMode};
use crate::orchestrator::{RecordedSource, Sandboxes, resolve_project_slug};
use crate::vcs::git::{GitVcs, GitVcsConfig, VcsStore};
use crate::vcs::jj::{JjVcs, JjVcsConfig};

/// Build the orchestrator for the project the current directory belongs to.
pub fn open(config: Config) -> Result<Sandboxes, SandboxError> {
    open_selected(config, None, None, StorePolicy::CreateIfMissing)
}

/// Build the orchestrator for the tool a named sandbox records.
///
/// A command that names a sandbox serves it with the backend its record
/// names, whatever the workspace selects; the selector still covers a name
/// with no record.
pub fn open_for(config: Config, name: &str) -> Result<Sandboxes, SandboxError> {
    let recorded = crate::orchestrator::recorded_tool(&config, name)?;
    open_selected(config, recorded, Some(name), StorePolicy::CreateIfMissing)
}
/// Build the orchestrator over an existing project store.
///
/// Unlike [`open`], this never creates storage and never installs the default
/// `litterbox` remote. It is for commands that operate on an existing project,
/// such as `remote`, so they report a missing store instead of creating one and
/// do not collide with an unrelated `litterbox` remote.
pub fn open_existing(config: Config) -> Result<Sandboxes, SandboxError> {
    open_selected(config, None, None, StorePolicy::ExistingOnly)
}

/// Build the orchestrator over an existing store, for a named sandbox.
pub fn open_existing_for(config: Config, name: &str) -> Result<Sandboxes, SandboxError> {
    let recorded = crate::orchestrator::recorded_tool(&config, name)?;
    open_selected(config, recorded, Some(name), StorePolicy::ExistingOnly)
}

/// Build the orchestrator for a backend a record names.
///
/// Long-lived servers use this to serve a record whose tool differs from the
/// one they built at startup.
pub fn open_recorded(config: Config, recorded: RecordedSource) -> Result<Sandboxes, SandboxError> {
    open_selected(config, Some(recorded), None, StorePolicy::CreateIfMissing)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VcsTool {
    Git,
    Jj,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StorePolicy {
    CreateIfMissing,
    ExistingOnly,
}

fn open_selected(
    config: Config,
    recorded: Option<RecordedSource>,
    name: Option<&str>,
    store: StorePolicy,
) -> Result<Sandboxes, SandboxError> {
    let project_slug = resolve_project_slug(&config)?;
    let tool = tool_for(&config, recorded.as_ref(), name)?;
    let mode = recorded.as_ref().and_then(git_mode);

    match tool {
        VcsTool::Jj => open_jj(config, &project_slug, store),
        VcsTool::Git => open_git_project(config, &project_slug, mode, store),
    }
}

/// Where a Git record keeps its branch, when the record names Git.
///
/// The record, not the configured section, says whether the branch lives in a
/// bare clone; a section written after the sandbox was created may disagree.
fn git_mode(recorded: &RecordedSource) -> Option<ScmMode> {
    match recorded {
        RecordedSource::Git { mode } => Some(*mode),
        RecordedSource::Jj | RecordedSource::Unsupported { .. } => None,
    }
}

/// The tool this command uses: the record's when it names one, the
/// workspace's selection otherwise.
///
/// A tool with no backend is refused rather than served by the other one.
fn tool_for(
    config: &Config,
    recorded: Option<&RecordedSource>,
    name: Option<&str>,
) -> Result<VcsTool, SandboxError> {
    let tool = recorded
        .map(RecordedSource::tool)
        .or(config.vcs_tool.as_deref())
        .ok_or_else(|| {
            SandboxError::Config(
                "no VCS is selected; set `tool = 'git'` or `tool = 'jj'` under [vcs] in \
                 .agentkit/litterbox/config.local.toml"
                    .to_string(),
            )
        })?;

    match tool {
        "git" => Ok(VcsTool::Git),
        "jj" => Ok(VcsTool::Jj),
        tool => {
            let subject = match name {
                Some(name) => format!("sandbox '{name}' records the VCS tool '{tool}'"),
                None => format!("the VCS tool '{tool}'"),
            };
            Err(SandboxError::Config(format!(
                "{subject}, which has no backend; only `git` and `jj` are implemented. \
                 Rewrite the record's `vcs` field, or add a backend for `[vcs.{tool}]`"
            )))
        }
    }
}

/// Open the bare store as it is, without cloning or attaching it to the host.
fn open_git_bare_existing(config: &Config, project_slug: &str) -> Result<GitVcs, SandboxError> {
    open_git_bare_existing_at(config, project_slug, &VcsStore::resolve_path(project_slug))
}

fn open_git_bare_existing_at(
    config: &Config,
    project_slug: &str,
    bare: &Path,
) -> Result<GitVcs, SandboxError> {
    if !bare.is_dir() {
        return Err(SandboxError::Config(format!(
            "this project has no sandbox store at '{}' yet; create a sandbox first",
            bare.display()
        )));
    }
    open_git_bare_at(config, project_slug, bare)
}

fn open_git_bare_at(
    config: &Config,
    project_slug: &str,
    bare: &Path,
) -> Result<GitVcs, SandboxError> {
    let host_abs = Path::new(".")
        .canonicalize()
        .unwrap_or_else(|_| Path::new(".").to_path_buf());
    GitVcs::open_with_mode_and_prefix(
        bare,
        ScmMode::Remote,
        config.project.slug.clone(),
        Some(host_abs),
    )
    .map(|vcs| vcs.set_store_slug(project_slug.to_string()))
}

/// Build the orchestrator over the Git backend.
fn open_git_project(
    config: Config,
    project_slug: &str,
    mode: Option<ScmMode>,
    store: StorePolicy,
) -> Result<Sandboxes, SandboxError> {
    open_git_project_at(config, project_slug, mode, store, Path::new("."))
}

fn open_git_project_at(
    config: Config,
    project_slug: &str,
    mode: Option<ScmMode>,
    store: StorePolicy,
    host: &Path,
) -> Result<Sandboxes, SandboxError> {
    let git = git_settings(&config)?;
    let mode = mode.or(git.snapshot_mode).unwrap_or_default();
    let vcs = match (mode, store) {
        (_, StorePolicy::CreateIfMissing) => {
            open_git_at(&config, project_slug, mode, git.config.as_deref(), host)?
        }
        (ScmMode::Direct, StorePolicy::ExistingOnly) => {
            open_git_at(&config, project_slug, mode, None, host)?
        }
        (ScmMode::Remote, StorePolicy::ExistingOnly) => {
            open_git_bare_existing(&config, project_slug)?
        }
    };

    Sandboxes::with_vcs(
        config,
        Arc::new(vcs),
        RecordedSource::Git { mode },
        git.binding,
    )
}

/// Build the orchestrator over the jj backend.
fn open_jj(
    config: Config,
    project_slug: &str,
    store: StorePolicy,
) -> Result<Sandboxes, SandboxError> {
    open_jj_at(
        config,
        &crate::vcs::jj::store_path(project_slug),
        std::env::current_dir().map_err(SandboxError::Io)?.as_path(),
        store,
    )
}

fn open_jj_at(
    config: Config,
    root: &Path,
    host: &Path,
    store: StorePolicy,
) -> Result<Sandboxes, SandboxError> {
    if store == StorePolicy::ExistingOnly && !root.join(".jj").is_dir() {
        return Err(SandboxError::Config(format!(
            "this project has no sandbox store at '{}' yet; create a sandbox first",
            root.display()
        )));
    }
    let section = config
        .vcs_settings
        .get("jj")
        .cloned()
        .unwrap_or(toml::Value::Table(Default::default()));
    let jj = JjVcsConfig::from_section(&section).map_err(SandboxError::Config)?;
    let vcs = JjVcs::open_at_root(root.to_path_buf(), host.to_path_buf(), jj.config)?;
    Sandboxes::with_vcs(config, Arc::new(vcs), RecordedSource::Jj, jj.binding)
}

/// Git's section from the workspace's VCS settings.
fn git_settings(config: &Config) -> Result<GitVcsConfig, SandboxError> {
    let section = config
        .vcs_settings
        .get("git")
        .cloned()
        .unwrap_or(toml::Value::Table(Default::default()));
    GitVcsConfig::from_section(&section).map_err(SandboxError::Config)
}

fn open_git_at(
    config: &Config,
    project_slug: &str,
    mode: ScmMode,
    vcs_config: Option<&str>,
    host: &Path,
) -> Result<GitVcs, SandboxError> {
    let vcs = match mode {
        ScmMode::Direct => {
            if vcs_config.is_some() {
                return Err(SandboxError::Config(
                    "vcs.git config applies only when Litterbox owns its clone; remove it or \
                     use snapshot-mode = 'remote'"
                        .to_string(),
                ));
            }
            GitVcs::open_with_mode_and_prefix(host, mode, config.project.slug.clone(), None)?
        }
        ScmMode::Remote => {
            let bare: std::path::PathBuf = VcsStore::clone_bare(host, project_slug)?;
            crate::vcs::git::apply_config(&bare, vcs_config)?;
            VcsStore::install_remote(host, &bare)?;
            let host_abs = host.canonicalize().unwrap_or_else(|_| host.to_path_buf());
            GitVcs::open_with_mode_and_prefix(
                &bare,
                mode,
                config.project.slug.clone(),
                Some(host_abs),
            )?
        }
    };

    Ok(vcs.set_store_slug(project_slug.to_string()))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::process::Command;
    use std::sync::Arc;

    use tempfile::TempDir;

    use git2::Repository;

    use crate::config::{Config, ProjectConfig};
    use crate::domain::ScmMode;
    use crate::orchestrator::{RecordedSource, Sandboxes};
    use crate::sandbox::contract::WorkspaceBinding;
    use crate::sandbox::selected::Selected;
    use crate::testing::TestBackend;
    use crate::vcs::git::GitVcs;
    use crate::vcs::jj::JjVcs;
    use crate::vcs::{Vcs, Workspace};

    #[test]
    fn git_settings_read_the_binding_from_the_section() {
        let mut config = Config::default();
        config.vcs_settings.insert(
            "git".to_string(),
            toml::from_str(
                "binding = 'bound'\nsnapshot-mode = 'direct'\nconfig = '[gc]\\n\\treflogExpire = 30.days\\n'",
            )
            .expect("section"),
        );

        let git = super::git_settings(&config).expect("settings");
        assert_eq!(git.binding, Some(WorkspaceBinding::Bound));
        assert_eq!(git.snapshot_mode, Some(ScmMode::Direct));
        assert!(
            git.config
                .as_deref()
                .is_some_and(|value| value.contains("reflogExpire")),
            "{:?}",
            git.config
        );
    }

    #[test]
    fn git_config_is_refused_under_direct() {
        let config = Config {
            project: ProjectConfig {
                slug: Some("project".to_string()),
                backends: None,
            },
            ..Config::default()
        };
        let result = super::open_git_at(
            &config,
            "project",
            ScmMode::Direct,
            Some("[gc]\n\treflogExpire = 1.day\n"),
            Path::new("."),
        );
        let error = match result {
            Ok(_) => panic!("a direct clone has no place for the config"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("vcs.git config"), "{error}");
    }

    #[test]
    fn an_absent_binding_stays_unset() {
        let git = super::git_settings(&Config::default()).expect("settings");
        assert_eq!(
            git.binding, None,
            "no section must not become a silent copy"
        );
    }

    #[test]
    fn an_unknown_binding_fails_with_the_key_named() {
        let mut config = Config::default();
        config.vcs_settings.insert(
            "git".to_string(),
            toml::from_str("binding = 'hardlink'").expect("section"),
        );

        let error = super::git_settings(&config).expect_err("unknown value");
        let message = error.to_string();
        assert!(message.contains("vcs.git"), "{message}");
        assert!(
            message.contains("copied") && message.contains("bound"),
            "{message}"
        );
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .args(args)
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?}");
    }

    fn jj(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("jj")
            .current_dir(dir)
            .args(args)
            .output()
            .expect("jj runs");
        assert!(
            output.status.success(),
            "jj {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn repository() -> TempDir {
        let dir = TempDir::new().expect("tempdir");
        git(dir.path(), &["init", "-q"]);
        fs::write(dir.path().join("README.md"), "hello").expect("write");
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-qm", "init"]);
        dir
    }

    fn branch_exists(dir: &Path, name: &str) -> bool {
        Command::new("git")
            .current_dir(dir)
            .args(["rev-parse", "--verify", &format!("refs/heads/{name}")])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    fn selected(backend: Arc<TestBackend>) -> Selected {
        Selected::new("test", backend.clone()).with_lifecycle(backend)
    }

    fn integration_config(selected: &str, invalid: bool) -> Config {
        let mut config = Config {
            vcs_tool: Some(selected.to_string()),
            project: ProjectConfig {
                slug: Some("project".to_string()),
                backends: Some(vec!["test".to_string()]),
            },
            ..Config::default()
        };
        let section = if invalid {
            "unknown = true".to_string()
        } else if selected == "git" {
            "binding = 'copied'\nsnapshot-mode = 'direct'".to_string()
        } else {
            "binding = 'copied'".to_string()
        };
        config.vcs_settings.insert(
            selected.to_string(),
            toml::from_str(&section).expect("VCS section"),
        );
        config
    }

    fn composed_recorded(
        config: Config,
        source: RecordedSource,
        host: &Path,
        jj_root: &Path,
        records: &Path,
        backend: Arc<TestBackend>,
    ) -> Sandboxes {
        let project_slug = crate::orchestrator::resolve_project_slug(&config).expect("slug");
        let tool = super::tool_for(&config, Some(&source), Some("demo"))
            .expect("the record selects its own tool");
        let sandboxes = match tool {
            super::VcsTool::Git => super::open_git_project_at(
                config,
                &project_slug,
                super::git_mode(&source),
                super::StorePolicy::CreateIfMissing,
                host,
            ),
            super::VcsTool::Jj => {
                super::open_jj_at(config, jj_root, host, super::StorePolicy::CreateIfMissing)
            }
        }
        .expect("compose the recorded backend");
        sandboxes.with_test_context(records.to_path_buf(), selected(backend))
    }

    #[tokio::test]
    async fn cross_tool_operations_use_the_recorded_store() {
        unsafe {
            std::env::set_var("JJ_USER", "Test");
            std::env::set_var("JJ_EMAIL", "test@example.com");
        }
        for tool in ["git", "jj"] {
            let host = repository();
            let data = TempDir::new().expect("store");
            let root = data.path().join("clone");
            let records = TempDir::new().expect("records");
            let source = if tool == "git" {
                RecordedSource::Git {
                    mode: ScmMode::Direct,
                }
            } else {
                RecordedSource::Jj
            };
            let backend = Arc::new(TestBackend::new());
            let original = composed_recorded(
                integration_config(tool, false),
                source.clone(),
                host.path(),
                &root,
                records.path(),
                backend,
            );
            original.create("demo").await.expect("create");
            let workspace = original.workspace("demo").await.expect("workspace");
            for contents in ["first\n", "second\n"] {
                let upload = TempDir::new().expect("upload");
                std::fs::write(upload.path().join("file.txt"), contents).expect("content");
                original
                    .upload("demo", upload.path(), &workspace)
                    .await
                    .expect("snapshot");
            }
            assert!(
                branch_exists(&root, "litterbox/demo")
                    || branch_exists(host.path(), "litterbox/demo")
            );
            drop(original);

            let other_tool = if tool == "git" { "jj" } else { "git" };
            let reopened = composed_recorded(
                integration_config(other_tool, true),
                source,
                host.path(),
                &root,
                records.path(),
                Arc::new(TestBackend::new()),
            );
            reopened
                .source_status("demo")
                .await
                .expect("status uses the recorded store");
            reopened
                .restore(
                    "demo",
                    "2",
                    crate::orchestrator::RestoreFlags {
                        discard_work: true,
                        discard_resolution: false,
                    },
                )
                .await
                .expect("restore uses the recorded store");
            reopened
                .delete("demo", crate::orchestrator::DeleteGuards::ALL)
                .await
                .expect("delete uses the recorded store");
            assert!(!branch_exists(&root, "litterbox/demo"));
            assert!(!branch_exists(host.path(), "litterbox/demo"));
            assert!(
                crate::metadata_store::load_sandbox_at(records.path(), "demo")
                    .expect("record lookup")
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn create_list_and_delete_through_the_git_backend() {
        let dir = repository();
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let config = Config {
            project: ProjectConfig {
                slug: Some("project".to_string()),
                backends: Some(vec!["test".to_string()]),
            },
            ..Config::default()
        };
        let vcs = GitVcs::open(dir.path()).expect("vcs");
        let sandboxes = Sandboxes::for_test(
            config,
            Arc::new(vcs),
            false,
            "project".to_string(),
            records.path().to_path_buf(),
            selected(backend),
        );

        let created = sandboxes.create("demo").await.expect("create");
        assert_eq!(created.value.name, "demo");
        assert!(
            branch_exists(dir.path(), "litterbox/demo"),
            "the branch is created"
        );
        assert_eq!(sandboxes.list().expect("list").sandboxes.len(), 1);

        sandboxes
            .delete("demo", crate::orchestrator::DeleteGuards::ALL)
            .await
            .expect("delete");
        assert!(
            !branch_exists(dir.path(), "litterbox/demo"),
            "the branch is removed"
        );
    }

    #[tokio::test]
    async fn jj_orchestrator_snapshots_restores_and_adopts_history() {
        unsafe {
            std::env::set_var("JJ_USER", "Test");
            std::env::set_var("JJ_EMAIL", "test@example.com");
        }
        let host = repository();
        let data = TempDir::new().expect("clone data");
        let root = data.path().join("clone");
        let records = TempDir::new().expect("records");
        let backend = Arc::new(TestBackend::new());
        let vcs = Arc::new(JjVcs::open_at(root.clone(), host.path().to_path_buf()).expect("vcs"));
        let sandboxes = Sandboxes::for_test(
            Config {
                project: ProjectConfig {
                    slug: Some("project".to_string()),
                    backends: Some(vec!["test".to_string()]),
                },
                ..Config::default()
            },
            vcs.clone(),
            false,
            "project".to_string(),
            records.path().to_path_buf(),
            selected(backend.clone()),
        );
        let workspace = Workspace::from_branch("litterbox/demo");
        sandboxes.create("demo").await.expect("create");
        let sandbox_path = sandboxes.workspace("demo").await.expect("workspace");

        let first = TempDir::new().expect("first");
        std::fs::write(first.path().join("file.txt"), "first\n").expect("first content");
        sandboxes
            .upload("demo", first.path(), &sandbox_path)
            .await
            .expect("first snapshot");
        let first_revision = vcs.tip(&workspace).expect("first tip");
        assert_eq!(
            vcs.sandbox_tip(&workspace).expect("sandbox"),
            first_revision
        );
        assert_eq!(vcs.synced(&workspace).expect("synced"), first_revision);
        sandboxes
            .snapshot("demo", "unchanged")
            .await
            .expect("unchanged snapshot");
        assert_eq!(vcs.tip(&workspace).expect("unchanged tip"), first_revision);

        let second = TempDir::new().expect("second");
        std::fs::write(second.path().join("file.txt"), "second\n").expect("second content");
        sandboxes
            .upload("demo", second.path(), &sandbox_path)
            .await
            .expect("second snapshot");
        let restored = sandboxes
            .restore("demo", "2", crate::orchestrator::RestoreFlags::default())
            .await
            .expect("restore first snapshot");
        let restored_revision = vcs.tip(&workspace).expect("restored tip");
        assert_eq!(restored.target, first_revision.as_str());
        assert_eq!(restored.revision, restored_revision.as_str());
        let materialised = TempDir::new().expect("materialised");
        vcs.materialise(&workspace, &restored_revision, materialised.path())
            .expect("restored content");
        assert_eq!(
            std::fs::read_to_string(materialised.path().join("file.txt")).expect("content"),
            "first\n"
        );

        sandboxes
            .upload("demo", first.path(), &sandbox_path)
            .await
            .expect("synchronise the restored workspace");
        let adoption_base = vcs.tip(&workspace).expect("adoption base");
        jj(&root, &["new", adoption_base.as_str(), "-m", "rewritten"]);
        let rewritten = jj(&root, &["log", "--no-graph", "-r", "@", "-T", "commit_id"]);
        vcs.set_tip(&workspace, &crate::vcs::Revision::new(rewritten.clone()))
            .expect("rewritten shared tip");
        sandboxes
            .exec("demo", &["true".to_string()])
            .await
            .expect("adopt rewritten history");
        assert_eq!(
            vcs.sandbox_tip(&workspace).expect("adopted sandbox"),
            crate::vcs::Revision::new(rewritten.clone())
        );
        assert_eq!(
            vcs.synced(&workspace).expect("adopted synced"),
            crate::vcs::Revision::new(rewritten.clone())
        );

        jj(&root, &["new", &rewritten, "-m", "third"]);
        std::fs::write(root.join("file.txt"), "third\n").expect("third content");
        let third = jj(&root, &["log", "--no-graph", "-r", "@", "-T", "commit_id"]);
        vcs.set_tip(&workspace, &crate::vcs::Revision::new(third))
            .expect("third shared tip");
        let staged = sandboxes.stage("demo").await.expect("stage");
        std::fs::write(staged.path.join("file.txt"), "resolved\n").expect("resolve");
        jj(&staged.path, &["new", "-m", "resolved"]);
        sandboxes.finish("demo").await.expect("finish");
        let discarded = sandboxes.stage("demo").await.expect("stage again");
        sandboxes.abort_stage("demo").await.expect("discard");
        assert!(!discarded.path.exists());
    }

    fn remote_config(slug: &str) -> Config {
        let mut config = Config {
            vcs_tool: Some("git".to_string()),
            project: ProjectConfig {
                slug: Some(slug.to_string()),
                backends: None,
            },
            ..Config::default()
        };
        config.vcs_settings.insert(
            "git".to_string(),
            toml::from_str("snapshot-mode = 'remote'").expect("section"),
        );
        config
    }

    #[test]
    fn open_existing_refuses_a_missing_store_without_creating_it() {
        let config = remote_config("compose-existing-missing");
        let store = TempDir::new().expect("store parent");
        let missing = store.path().join("missing");

        let error =
            match super::open_git_bare_existing_at(&config, "compose-existing-missing", &missing) {
                Ok(_) => panic!("a missing store must be refused"),
                Err(error) => error,
            };
        assert!(
            error.to_string().contains("create a sandbox first"),
            "{error}"
        );
        assert!(!missing.exists(), "opening must not create the store");
    }

    #[test]
    fn open_existing_refuses_a_missing_jj_store_without_creating_it() {
        let root = TempDir::new().expect("missing store");
        let config = Config {
            vcs_tool: Some("jj".to_string()),
            ..Config::default()
        };

        let error = match super::open_jj_at(
            config,
            root.path(),
            root.path(),
            super::StorePolicy::ExistingOnly,
        ) {
            Ok(_) => panic!("a missing jj store must be refused"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("create a sandbox first"));
        assert!(!root.path().join(".jj").exists());
    }

    #[test]
    fn open_existing_does_not_install_the_default_remote() {
        let host = repository();
        let bare_dir = TempDir::new().expect("bare");
        Repository::init_bare(bare_dir.path()).expect("bare repo");
        let config = Config {
            project: ProjectConfig {
                slug: Some("compose-existing".to_string()),
                backends: None,
            },
            ..Config::default()
        };

        let vcs = super::open_git_bare_at(&config, "compose-existing", bare_dir.path())
            .expect("open the existing store");
        drop(vcs);

        let host = Repository::open(host.path()).expect("host");
        assert!(
            host.find_remote("litterbox").is_err(),
            "the default remote must not be installed"
        );
    }

    fn stored(name: &str, tool: Option<&str>) -> crate::metadata_store::StoredSandbox {
        crate::metadata_store::StoredSandbox {
            sandbox: crate::sandbox::contract::SandboxRecord {
                name: name.to_string(),
                backend: "docker".to_string(),
                project_slug: "project".to_string(),
                data: toml::Value::Table(Default::default()),
            },
            branch_name: format!("litterbox/{name}"),
            remote: true,
            binding: None,
            vcs: tool.map(str::to_string),
            merge: None,
            resolution: None,
            restore: None,
        }
    }

    fn selected_config(tool: &str) -> Config {
        Config {
            vcs_tool: Some(tool.to_string()),
            ..Config::default()
        }
    }

    #[test]
    fn a_recorded_tool_wins_without_mutating_the_selection() {
        let records = TempDir::new().expect("records");
        crate::metadata_store::store_sandbox_at(
            records.path(),
            "demo",
            &stored("demo", Some("jj")),
        )
        .expect("store");
        let config = selected_config("git");
        let recorded =
            crate::orchestrator::recorded_tool_in(records.path(), "demo").expect("record lookup");

        assert_eq!(recorded.as_ref().map(RecordedSource::tool), Some("jj"));
        assert_eq!(
            super::tool_for(&config, recorded.as_ref(), Some("demo")).expect("tool"),
            super::VcsTool::Jj
        );
        assert_eq!(
            config.vcs_tool.as_deref(),
            Some("git"),
            "selection is a pure lookup"
        );
    }

    #[test]
    fn a_legacy_record_selects_git() {
        let records = TempDir::new().expect("records");
        crate::metadata_store::store_sandbox_at(records.path(), "demo", &stored("demo", None))
            .expect("store");
        let config = selected_config("jj");

        let recorded =
            crate::orchestrator::recorded_tool_in(records.path(), "demo").expect("record lookup");
        assert_eq!(
            super::tool_for(&config, recorded.as_ref(), Some("demo")).expect("tool"),
            super::VcsTool::Git,
            "an absent field reads as git, not as the selection"
        );
    }

    #[test]
    fn a_git_record_selects_its_own_store_mode() {
        assert_eq!(
            super::git_mode(&RecordedSource::Git {
                mode: ScmMode::Remote,
            }),
            Some(ScmMode::Remote)
        );
        assert_eq!(
            super::git_mode(&RecordedSource::Git {
                mode: ScmMode::Direct,
            }),
            Some(ScmMode::Direct),
            "the record, not the section, says where the branch lives"
        );
        assert_eq!(
            super::git_mode(&RecordedSource::Jj),
            None,
            "jj has one store"
        );
    }

    #[test]
    fn a_name_without_a_record_uses_the_selection() {
        let records = TempDir::new().expect("records");
        let config = selected_config("jj");

        let recorded =
            crate::orchestrator::recorded_tool_in(records.path(), "absent").expect("record lookup");
        assert_eq!(recorded, None);
        assert_eq!(
            super::tool_for(&config, recorded.as_ref(), Some("absent")).expect("tool"),
            super::VcsTool::Jj
        );
    }

    #[test]
    fn a_recorded_tool_without_a_backend_is_refused() {
        let records = TempDir::new().expect("records");
        crate::metadata_store::store_sandbox_at(
            records.path(),
            "demo",
            &stored("demo", Some("hg")),
        )
        .expect("store");
        let config = selected_config("git");

        let recorded =
            crate::orchestrator::recorded_tool_in(records.path(), "demo").expect("record lookup");
        let error = super::tool_for(&config, recorded.as_ref(), Some("demo"))
            .expect_err("no backend for hg");
        assert_eq!(
            error.to_string(),
            "Configuration error: sandbox 'demo' records the VCS tool 'hg', which has no \
             backend; only `git` and `jj` are implemented. Rewrite the record's `vcs` field, or \
             add a backend for `[vcs.hg]`"
        );
        assert_eq!(
            config.vcs_tool.as_deref(),
            Some("git"),
            "a refusal leaves the selection alone"
        );
    }

    #[test]
    fn a_selected_tool_without_a_backend_is_refused() {
        let config = selected_config("svn");
        let error = super::tool_for(&config, None, None).expect_err("no backend for svn");
        assert_eq!(
            error.to_string(),
            "Configuration error: the VCS tool 'svn', which has no backend; only `git` and `jj` \
             are implemented. Rewrite the record's `vcs` field, or add a backend for `[vcs.svn]`"
        );
    }

    #[test]
    fn no_record_and_no_selection_names_the_file() {
        let config = Config::default();
        let error = super::tool_for(&config, None, Some("demo")).expect_err("no selection");
        assert_eq!(
            error.to_string(),
            "Configuration error: no VCS is selected; set `tool = 'git'` or `tool = 'jj'` under \
             [vcs] in .agentkit/litterbox/config.local.toml"
        );
    }
}
