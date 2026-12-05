//! The platform- and mechanism-neutral sandbox contract.
//!
//! Nothing here names a container, an image, a namespace or a backend. A
//! backend is a mechanism that implements this trait; the CLI and the MCP
//! server hold a boxed trait object and do not know which one they hold.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use futures_util::future::BoxFuture;

use crate::sandbox::environment::{Environment, Origin, Provenance};

/// A sandbox as it is remembered between processes.
///
/// The record carries only the identity every surface needs and a payload the
/// backend that created it understands. A backend's own identifier lives in
/// `data`, never in the record's identity.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SandboxRecord {
    /// The sandbox name, unique within a project.
    pub name: String,
    /// The backend that hosts this sandbox.
    pub backend: String,
    /// The project the sandbox belongs to.
    pub project_slug: String,
    /// Backend-owned addressing data.
    pub data: toml::Value,
}

/// How a sandbox presents its workspace.
///
/// The choice belongs to the contract because persistence and configuration
/// both carry it, and neither may name a VCS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkspaceBinding {
    /// The backend receives a private copy of the workspace.
    Copied,
    /// The backend binds a host directory the VCS backend owns.
    Bound,
}

impl WorkspaceBinding {
    /// The stable name a surface reports and configuration accepts.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Copied => "copied",
            Self::Bound => "bound",
        }
    }
}

/// How a backend can present its workspace to a sandbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingSupport {
    /// The workspace is copied into the sandbox.
    Copied,
    /// The workspace is bound into the sandbox.
    Bound,
    /// Both presentations are available.
    Both,
}

impl BindingSupport {
    /// Whether this support can present the workspace the given way.
    pub fn honours(self, binding: WorkspaceBinding) -> bool {
        match (self, binding) {
            (Self::Both, _) => true,
            (Self::Copied, WorkspaceBinding::Copied) => true,
            (Self::Bound, WorkspaceBinding::Bound) => true,
            (Self::Copied | Self::Bound, _) => false,
        }
    }
}

/// A workspace prepared for materialisation inside a sandbox.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Workspace {
    /// Host directory holding the tree to materialise.
    pub source: PathBuf,
    /// Whether the backend receives a copy or binds the directory.
    pub binding: WorkspaceBinding,
    /// Paths under the workspace the sandbox must not see, relative to the
    /// workspace root.
    pub masked_paths: Vec<PathBuf>,
}

impl Workspace {
    /// A workspace the sandbox receives as a private copy.
    pub fn copied(source: impl Into<PathBuf>) -> Self {
        Self {
            source: source.into(),
            binding: WorkspaceBinding::Copied,
            masked_paths: Vec::new(),
        }
    }

    /// A workspace the sandbox sees at its host path.
    ///
    /// The masked paths are relative to the workspace root and name the VCS
    /// metadata the backend has to hide.
    pub fn bound(source: impl Into<PathBuf>, masked_paths: Vec<PathBuf>) -> Self {
        Self {
            source: source.into(),
            binding: WorkspaceBinding::Bound,
            masked_paths,
        }
    }

    /// Check the invariants a bound workspace needs to keep VCS metadata hidden.
    pub fn validate(&self) -> Result<(), Error> {
        if self.binding != WorkspaceBinding::Bound {
            return Ok(());
        }
        if self.masked_paths.is_empty() {
            return Err(Error::Misconfigured {
                message: "a bound workspace requires at least one VCS metadata mask".to_string(),
            });
        }
        if self.masked_paths.iter().any(|path| {
            path.is_absolute()
                || path
                    .components()
                    .any(|component| matches!(component, std::path::Component::ParentDir))
        }) {
            return Err(Error::Misconfigured {
                message: "masked paths must stay relative to the bound workspace".to_string(),
            });
        }
        Ok(())
    }
}

/// A port a project expects to have forwarded.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct RequestedPort {
    /// Stable name for the port, used to derive the environment variable.
    pub name: String,
    /// Port inside the sandbox.
    pub target: u16,
}

/// The environment variable that carries a forwarded port's host port.
///
/// This is the one place the name rule lives: configuration validation and
/// every backend use it, so a name that loads is a name that can be forwarded.
pub fn forwarded_port_env_var(name: &str) -> Result<String, String> {
    let slug = name.trim().to_ascii_lowercase().replace(' ', "-");
    let valid = !slug.is_empty()
        && slug.len() <= 63
        && slug
            .chars()
            .any(|character| character.is_ascii_alphanumeric())
        && slug.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        });
    if !valid {
        let name: String = name.chars().flat_map(char::escape_default).collect();
        return Err(format!(
            "'{name}' is not a valid port name; use lowercase letters, digits and hyphens"
        ));
    }
    Ok(format!(
        "LITTERBOX_FWD_PORT_{}",
        slug.replace('-', "_").to_ascii_uppercase()
    ))
}

/// Where a provisioning step runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Placement {
    /// On the host, before the sandbox exists.
    Host,
    /// Inside the sandbox, once it exists.
    Sandbox,
}

/// Which store view a devshell step binds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StoreView {
    /// The devShell's store closure.
    #[default]
    Closure,
    /// The whole Nix store.
    Whole,
}

/// A sort of contribution a host step produces.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum ContributionSort {
    /// Environment variables a command receives.
    Environment,
    /// Read-only paths mounted into the sandbox.
    Mount,
}

impl ContributionSort {
    /// The stable name a surface reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Environment => "environment",
            Self::Mount => "mount",
        }
    }
}

/// What a backend says about one contribution sort.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ContributionSupport {
    /// The contribution sort.
    pub sort: ContributionSort,
    /// Whether the backend can apply it.
    pub state: crate::sandbox::report::State,
    /// Why it is in this state.
    pub reason: Option<String>,
    /// What the user can do about it.
    pub remedy: Option<String>,
    /// The weaker mechanism the backend substitutes when degraded.
    pub fallback: Option<crate::sandbox::report::Fallback>,
}

/// A provisioning step: the project's declaration and the resolved value.
///
/// The kind is a name, not a closed enum. The registry in `provision::kind`
/// owns the settings each kind accepts; the contract carries them opaquely so
/// a backend never needs to know a kind.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProvisionStep {
    /// The step's stable identity.
    pub identity: String,
    /// The kind name.
    pub kind: String,
    /// The settings that kind owns, keyed by name.
    #[serde(flatten)]
    pub settings: BTreeMap<String, toml::Value>,
}

impl ProvisionStep {
    /// The step's identity.
    pub fn identity(&self) -> &str {
        &self.identity
    }

    /// The step's kind name.
    pub fn kind(&self) -> &str {
        &self.kind
    }
}

/// A command a sandbox step runs inside the sandbox.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SandboxAction {
    /// The shell command to run.
    pub run: String,
}

/// What a host step contributes to the sandbox.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Contributions {
    /// Variable names and values the sandbox should receive.
    pub environment: BTreeMap<String, String>,
    /// Where the contributions came from and what changed.
    pub provenance: Provenance,
    /// Absolute read-only paths to mount.
    pub mounts: Vec<PathBuf>,
    /// The host path the recorded workspace variables name.
    pub workspace_root: Option<PathBuf>,
    /// The variables whose values name the workspace root.
    pub workspace_variables: Vec<String>,
}

impl Default for Contributions {
    fn default() -> Self {
        Self {
            environment: BTreeMap::new(),
            provenance: Provenance {
                origin: Origin::Default,
                variables: Vec::new(),
                host_paths: Vec::new(),
                steps: Vec::new(),
            },
            mounts: Vec::new(),
            workspace_root: None,
            workspace_variables: Vec::new(),
        }
    }
}

impl Contributions {
    /// Build the runtime environment for a workspace path.
    ///
    /// Only the recorded workspace variables are rewritten; store paths are
    /// left alone, because the store is mounted at its own path.
    pub fn environment_for(&self, workspace: &str) -> Environment {
        let mut variables = self.environment.clone();
        if let Some(root) = &self.workspace_root {
            let root = root.to_string_lossy();
            for name in &self.workspace_variables {
                if let Some(value) = variables.get_mut(name) {
                    *value = rebase_workspace(value, &root, workspace);
                }
            }
        }
        Environment {
            variables,
            provenance: self.provenance.clone(),
            workspace: workspace.to_string(),
        }
    }
}

/// Rewrite the workspace root where it names a whole path, leaving sibling paths
/// such as `/repo-cache` and store paths that merely contain the text alone.
fn rebase_workspace(value: &str, root: &str, workspace: &str) -> String {
    if root.is_empty() {
        return value.to_string();
    }
    let mut rebased = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(offset) = rest.find(root) {
        let after = offset + root.len();
        let starts_a_path = rest[..offset]
            .chars()
            .next_back()
            .is_none_or(|character| !continues_a_path(character));
        let ends_a_path = rest[after..]
            .chars()
            .next()
            .is_none_or(|character| character == '/' || !continues_a_path(character));
        rebased.push_str(&rest[..offset]);
        if starts_a_path && ends_a_path {
            rebased.push_str(workspace);
        } else {
            rebased.push_str(root);
        }
        rest = &rest[after..];
    }
    rebased.push_str(rest);
    rebased
}

/// Whether a character continues a path or a path component.
fn continues_a_path(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.' | '/')
}

/// A step resolved against a backend: what to run and what to apply.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResolvedStep {
    /// The step's stable identity.
    pub identity: String,
    /// The kind name, for attribution.
    pub kind: String,
    /// Where the step runs.
    pub placement: Placement,
    /// The command to run inside the sandbox, when the step runs there.
    pub sandbox: Option<SandboxAction>,
    /// What the step contributes, when it runs on the host.
    pub contributions: Contributions,
}

impl ResolvedStep {
    /// The step's identity.
    pub fn identity(&self) -> &str {
        &self.identity
    }

    /// The step's kind name.
    pub fn kind(&self) -> &str {
        &self.kind
    }
}

/// Whether a create starts a new sandbox or repairs an existing one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CreateMode {
    /// A new sandbox: the state directory must not exist.
    #[default]
    Fresh,
    /// Repair an existing record: reuse the workspace when it is there.
    ReuseExisting,
}

/// Everything a backend needs to create a sandbox.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct CreateRequest {
    /// The sandbox name.
    pub name: String,
    /// The project the sandbox belongs to.
    pub project_slug: String,
    /// The prepared workspace.
    pub workspace: Workspace,
    /// The ordered provisioning steps for this sandbox.
    pub provision: Vec<ResolvedStep>,
    /// The host address forwarded ports bind to, from user configuration.
    pub forward_bind: String,
    /// Ports the project expects to be forwarded.
    pub ports: Vec<RequestedPort>,
    /// Whether this is a fresh create or a repair of an existing record.
    pub mode: CreateMode,
}

/// Which sandboxes an enumeration covers.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub enum Scope {
    /// Every sandbox belonging to one project.
    Repository {
        /// The project slug to enumerate.
        project_slug: String,
    },
    /// Every sandbox belonging to any project.
    Machine,
}

/// The state of a sandbox, in terms every backend can report.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub enum SandboxStatus {
    /// Running and able to accept commands.
    Active,
    /// Paused, and resumable.
    Paused,
    /// The record exists but the compute does not.
    Missing,
    /// The backend could not be asked.
    Unknown,
    /// The backend reported a failure.
    Error {
        /// Why the sandbox is in an error state.
        reason: String,
    },
}

/// The result of running one command in a sandbox.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Execution {
    /// The command's exit status.
    pub exit_code: i32,
    /// Everything the command wrote to standard output.
    pub stdout: String,
    /// Everything the command wrote to standard error.
    pub stderr: String,
}

impl fmt::Display for Execution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "exit_code={}, stdout=\"{}\", stderr=\"{}\"",
            self.exit_code, self.stdout, self.stderr
        )
    }
}

/// A port this sandbox forwards to the host.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Forward {
    /// The port name the project declared.
    pub name: String,
    /// Port inside the sandbox.
    pub target: u16,
    /// Port on the host.
    pub host_port: u16,
    /// Address on the host the port is bound to.
    pub bind: String,
    /// Environment variable carrying the host port.
    pub env_var: String,
}

/// What a neutral inspection reports about a sandbox.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Inspection {
    /// The sandbox name.
    pub name: String,
    /// The backend hosting it.
    pub backend: String,
    /// Its state.
    pub status: SandboxStatus,
    /// How it reaches the network.
    pub egress: crate::sandbox::report::EgressPosture,
    /// Where the sandbox sees the workspace.
    pub workspace: String,
    /// Where its environment came from and what was changed.
    pub environment: crate::sandbox::environment::Provenance,
    /// Ports forwarded to the host.
    pub forwards: Vec<Forward>,
}

/// What a backend removed when it tore a sandbox down.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Teardown {
    /// Whether the compute was known to be stopped.
    pub compute_stopped: bool,
    /// State paths the backend removed.
    pub state_paths: Vec<PathBuf>,
    /// Anything the caller should know, such as compute that could not be identified.
    pub detail: Option<String>,
}

impl Teardown {
    /// A teardown that removed nothing and stopped nothing.
    pub fn unknown(detail: impl Into<String>) -> Self {
        Self {
            compute_stopped: false,
            state_paths: Vec::new(),
            detail: Some(detail.into()),
        }
    }
}

/// The class of a provisioning failure, independent of the surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProvisioningClass {
    /// The project's configuration is unusable.
    Misconfigured,
    /// The backend cannot apply this kind.
    Unsupported,
    /// Consent was refused.
    Denied,
    /// The host cannot apply this kind right now.
    Unavailable,
    /// The step ran and failed.
    Failed,
}

impl ProvisioningClass {
    /// The stable name a surface reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Misconfigured => "misconfigured",
            Self::Unsupported => "unsupported",
            Self::Denied => "denied",
            Self::Unavailable => "unavailable",
            Self::Failed => "failed",
        }
    }
}

/// A failure that names the provisioning step responsible.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ProvisioningFailure {
    /// The failure's class.
    pub class: ProvisioningClass,
    /// The backend that was asked, when one was.
    pub backend: Option<String>,
    /// The step identity, when one is known.
    pub step: Option<String>,
    /// The step kind, when one is known.
    pub kind: Option<String>,
    /// Why the step could not run.
    pub reason: String,
    /// What the user can do about it.
    pub remedy: String,
    /// The exit status, when a command ran.
    pub exit_code: Option<i32>,
    /// A bounded excerpt of the command's output, when it ran.
    pub output: Option<String>,
}

impl ProvisioningFailure {
    /// A failure with no exit status or output.
    pub fn new(
        class: ProvisioningClass,
        backend: Option<String>,
        step: Option<String>,
        kind: Option<String>,
        reason: impl Into<String>,
        remedy: impl Into<String>,
    ) -> Self {
        Self {
            class,
            backend,
            step,
            kind,
            reason: reason.into(),
            remedy: remedy.into(),
            exit_code: None,
            output: None,
        }
    }
}

/// Render a provisioning failure so a step, remedy and exit status are named
/// even in a bare message.
fn provisioning_message(failure: &ProvisioningFailure) -> String {
    let reason: String = failure
        .reason
        .chars()
        .flat_map(char::escape_default)
        .collect();
    let remedy: String = failure
        .remedy
        .chars()
        .flat_map(char::escape_default)
        .collect();
    let mut message = String::new();
    if let Some(backend) = &failure.backend {
        message.push_str(&format!("{backend}: "));
    }
    match (&failure.step, &failure.kind) {
        (Some(step), Some(kind)) => {
            message.push_str(&format!("provisioning step '{step}' ({kind}): {reason}"));
        }
        (Some(step), None) => {
            message.push_str(&format!("provisioning step '{step}': {reason}"));
        }
        _ => message.push_str(&reason),
    }
    if !remedy.is_empty() {
        message.push_str(&format!(" -- {remedy}"));
    }
    if let Some(exit_code) = failure.exit_code {
        message.push_str(&format!(" (exit code {exit_code})"));
    }
    if let Some(output) = &failure.output {
        message.push('\n');
        message.extend(output.chars().flat_map(char::escape_default));
    }
    message
}

/// A failure classified by meaning rather than by wire format.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The sandbox does not exist.
    #[error("sandbox '{name}' not found")]
    NotFound {
        /// The sandbox that was addressed.
        name: String,
    },
    /// The sandbox already exists.
    #[error("sandbox '{name}' already exists")]
    Conflict {
        /// The sandbox that was addressed.
        name: String,
    },
    /// A VCS-owned workspace already occupies a path.
    #[error("sandbox '{name}' already has a workspace at '{path}'", path = .path.display())]
    WorkspaceConflict {
        /// The sandbox that was addressed.
        name: String,
        /// The existing workspace that blocks the operation.
        path: PathBuf,
    },
    /// Another operation held the sandbox lock until the wait deadline.
    #[error(
        "sandbox '{name}' lock at {path} timed out after {waited:?}; retry the operation",
        path = .path.display()
    )]
    Locked {
        /// The sandbox whose operation could not acquire the lock.
        name: String,
        /// The advisory lock file that remained contested.
        path: std::path::PathBuf,
        /// How long acquisition waited before reaching the deadline.
        waited: std::time::Duration,
    },
    /// The sandbox exists but is paused.
    #[error("sandbox '{name}' is paused; run `litterbox resume {name}` first")]
    Paused {
        /// The sandbox that was addressed.
        name: String,
    },
    /// The backend does not provide this operation.
    #[error("{backend} does not support {operation} (needs {primitive}): {reason}. {remedy}")]
    Unsupported {
        /// The operation that was requested.
        operation: String,
        /// The backend that cannot perform it.
        backend: String,
        /// The primitive the mechanism lacks.
        primitive: String,
        /// Why the mechanism cannot perform it.
        reason: String,
        /// What the user can do instead.
        remedy: String,
    },
    /// Permission was refused.
    #[error("{operation} denied: {reason}")]
    Denied {
        /// The operation that was refused.
        operation: String,
        /// Why it was refused.
        reason: String,
    },
    /// The mechanism this host needs is not available.
    #[error("{backend} is not available here: {reason}. {remedy}")]
    Unavailable {
        /// The backend that cannot run.
        backend: String,
        /// What is missing.
        reason: String,
        /// What the user can do.
        remedy: String,
    },
    /// The configuration is unusable.
    #[error("configuration: {message}")]
    Misconfigured {
        /// What is wrong, naming the key or file.
        message: String,
    },
    /// The operation ran and failed.
    #[error("{message}")]
    Failed {
        /// What went wrong, in the backend's own vocabulary.
        message: String,
        /// The underlying cause, when there is one.
        #[source]
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },
    /// A provisioning step failed, with the step named.
    #[error("{}", provisioning_message(failure))]
    Provisioning {
        /// The structured failure.
        failure: Box<ProvisioningFailure>,
    },
}

impl Error {
    /// A failure with a message and no further cause.
    pub fn failed(message: impl Into<String>) -> Self {
        Self::Failed {
            message: message.into(),
            source: None,
        }
    }
}

/// Decides which paths in a workspace a snapshot carries.
///
/// A backend evaluates this during the transfer, before it reads a path, so a
/// rejected path never leaves the sandbox. Paths are relative to the workspace
/// root and use `/` separators, as a repository records them.
pub trait SnapshotSelector: Send + Sync {
    /// Whether the path, relative to the workspace root, belongs in the
    /// snapshot. `is_dir` says whether the path names a directory, which some
    /// ignore patterns distinguish.
    fn selects(&self, relative: &std::path::Path, is_dir: bool) -> Result<bool, Error>;
}

/// The operations every backend can honour.
///
/// Object-safe: methods take `&self` and return boxed futures, so a caller can
/// hold one value whatever backend the user selected.
pub trait Backend: Send + Sync {
    /// Create a sandbox and return its record.
    fn create<'a>(
        &'a self,
        request: &'a CreateRequest,
    ) -> BoxFuture<'a, Result<SandboxRecord, Error>>;
    /// Enumerate sandboxes in the given scope.
    fn list<'a>(&'a self, scope: &'a Scope) -> BoxFuture<'a, Result<Vec<SandboxRecord>, Error>>;
    /// Run one command.
    /// The program and leading arguments that evaluate a shell string inside
    /// this backend's sandbox.
    ///
    /// A caller that has a script to run asks for this rather than assuming
    /// `sh -c` resolves in the sandbox. The default is `sh -c`, which is what
    /// an image-based backend provides; a backend that mounts its own shell
    /// overrides it and reads it back from the sandbox's own record.
    fn shell(&self, _sandbox: &SandboxRecord) -> Result<Vec<String>, Error> {
        Ok(vec!["sh".to_string(), "-c".to_string()])
    }

    /// Run a command.
    fn exec<'a>(
        &'a self,
        sandbox: &'a SandboxRecord,
        command: &'a [String],
    ) -> BoxFuture<'a, Result<Execution, Error>>;

    /// Copy a host path into a directory inside the sandbox.
    fn upload<'a>(
        &'a self,
        sandbox: &'a SandboxRecord,
        source: &'a std::path::Path,
        destination: &'a str,
    ) -> BoxFuture<'a, Result<(), Error>>;

    /// Copy a sandbox path out to the host.
    ///
    /// A selector narrows the copy to the paths a snapshot carries; every
    /// backend evaluates it before reading a path, so a rejected path is never
    /// transferred. `None` copies everything.
    ///
    /// The selector is owned so the copy can run as blocking work the caller
    /// can bound: a borrowed one would tie the copy to the caller's stack.
    fn download<'a>(
        &'a self,
        sandbox: &'a SandboxRecord,
        source: &'a str,
        destination: &'a std::path::Path,
        selector: Option<std::sync::Arc<dyn SnapshotSelector>>,
    ) -> BoxFuture<'a, Result<(), Error>>;

    /// Describe a sandbox without changing it.
    fn inspect<'a>(
        &'a self,
        sandbox: &'a SandboxRecord,
    ) -> BoxFuture<'a, Result<Inspection, Error>>;
    /// Remove a sandbox and everything the backend created for it.
    fn delete<'a>(&'a self, sandbox: &'a SandboxRecord) -> BoxFuture<'a, Result<Teardown, Error>>;

    /// Stop the sandbox's compute without removing its state or workspace.
    ///
    /// Used when a repair has started new compute but the record cannot be
    /// persisted: the workspace must survive for the next attempt.
    fn stop<'a>(&'a self, sandbox: &'a SandboxRecord) -> BoxFuture<'a, Result<Teardown, Error>>;
    /// Report whether this backend can run here, and why not when it cannot.
    fn readiness<'a>(&'a self) -> BoxFuture<'a, Result<crate::sandbox::report::Readiness, Error>>;
    /// Report which optional operations this backend provides.
    fn capabilities(&self)
    -> BoxFuture<'_, Result<Vec<crate::sandbox::report::Capability>, Error>>;
    /// Report which contribution sorts this backend can apply, and why not.
    ///
    /// Support is a static statement about the mechanism; host-dependent
    /// checks belong in [`Backend::readiness`], which the orchestrator calls
    /// before create.
    fn contribution_support(&self) -> Vec<ContributionSupport>;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use futures_util::future::BoxFuture;

    use super::{
        Backend, Contributions, CreateRequest, Error, Execution, Inspection, ProvisionStep,
        SandboxRecord, Scope, Workspace, WorkspaceBinding,
    };

    #[test]
    fn a_bound_workspace_carries_the_mask_and_a_copied_one_does_not() {
        let copied = Workspace::copied("/tmp/staged");
        assert_eq!(copied.binding, WorkspaceBinding::Copied);
        assert!(copied.masked_paths.is_empty());

        let bound = Workspace::bound("/tmp/checkout", vec![std::path::PathBuf::from(".git")]);
        assert_eq!(bound.binding, WorkspaceBinding::Bound);
        assert_eq!(bound.masked_paths, vec![std::path::PathBuf::from(".git")]);
    }

    #[test]
    fn bound_workspace_masks_are_required_and_workspace_relative() {
        let empty = Workspace::bound("/tmp/checkout", Vec::new());
        assert!(empty.validate().is_err());
        let absolute = Workspace::bound("/tmp/checkout", vec![std::path::PathBuf::from("/etc")]);
        assert!(absolute.validate().is_err());
        let escaping =
            Workspace::bound("/tmp/checkout", vec![std::path::PathBuf::from("../escape")]);
        assert!(escaping.validate().is_err());
        let valid = Workspace::bound("/tmp/checkout", vec![std::path::PathBuf::from(".jj")]);
        assert!(valid.validate().is_ok());
        assert!(Workspace::copied("/tmp/staged").validate().is_ok());
    }

    #[test]
    fn the_binding_round_trips_as_kebab_case() {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Entry {
            binding: WorkspaceBinding,
        }

        let copied = toml::to_string(&Entry {
            binding: WorkspaceBinding::Copied,
        })
        .expect("serialise");
        let bound = toml::to_string(&Entry {
            binding: WorkspaceBinding::Bound,
        })
        .expect("serialise");

        assert_eq!(copied.trim(), "binding = \"copied\"");
        assert_eq!(bound.trim(), "binding = \"bound\"");

        let parsed: Entry = toml::from_str(&copied).expect("parse");
        assert_eq!(parsed.binding, WorkspaceBinding::Copied);
    }

    struct Stub;

    impl Backend for Stub {
        fn create<'a>(
            &'a self,
            _request: &'a CreateRequest,
        ) -> BoxFuture<'a, Result<SandboxRecord, Error>> {
            Box::pin(async { Err(Error::failed("stub")) })
        }

        fn list<'a>(
            &'a self,
            _scope: &'a Scope,
        ) -> BoxFuture<'a, Result<Vec<SandboxRecord>, Error>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn exec<'a>(
            &'a self,
            _sandbox: &'a SandboxRecord,
            _command: &'a [String],
        ) -> BoxFuture<'a, Result<Execution, Error>> {
            Box::pin(async { Err(Error::failed("stub")) })
        }

        fn upload<'a>(
            &'a self,
            _sandbox: &'a SandboxRecord,
            _source: &'a std::path::Path,
            _destination: &'a str,
        ) -> BoxFuture<'a, Result<(), Error>> {
            Box::pin(async { Err(Error::failed("stub")) })
        }

        fn download<'a>(
            &'a self,
            _sandbox: &'a SandboxRecord,
            _source: &'a str,
            _destination: &'a std::path::Path,
            _selector: Option<std::sync::Arc<dyn super::SnapshotSelector>>,
        ) -> BoxFuture<'a, Result<(), Error>> {
            Box::pin(async { Err(Error::failed("stub")) })
        }

        fn inspect<'a>(
            &'a self,
            _sandbox: &'a SandboxRecord,
        ) -> BoxFuture<'a, Result<Inspection, Error>> {
            Box::pin(async { Err(Error::failed("stub")) })
        }

        fn delete<'a>(
            &'a self,
            _sandbox: &'a SandboxRecord,
        ) -> BoxFuture<'a, Result<super::Teardown, Error>> {
            Box::pin(async {
                Ok(super::Teardown {
                    compute_stopped: true,
                    state_paths: Vec::new(),
                    detail: None,
                })
            })
        }

        fn stop<'a>(
            &'a self,
            _sandbox: &'a SandboxRecord,
        ) -> BoxFuture<'a, Result<super::Teardown, Error>> {
            Box::pin(async {
                Ok(super::Teardown {
                    compute_stopped: true,
                    state_paths: Vec::new(),
                    detail: None,
                })
            })
        }

        fn readiness<'a>(
            &'a self,
        ) -> BoxFuture<'a, Result<crate::sandbox::report::Readiness, Error>> {
            Box::pin(async {
                Ok(crate::sandbox::report::Readiness {
                    backend: "stub".to_string(),
                    checks: Vec::new(),
                })
            })
        }

        fn capabilities(
            &self,
        ) -> BoxFuture<'_, Result<Vec<crate::sandbox::report::Capability>, Error>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn contribution_support(&self) -> Vec<super::ContributionSupport> {
            Vec::new()
        }
    }

    #[test]
    fn an_inspection_carries_no_container_or_environment_value() {
        let inspection = Inspection {
            name: "demo".to_string(),
            backend: "docker".to_string(),
            status: super::SandboxStatus::Active,
            egress: crate::sandbox::report::EgressPosture::Direct,
            workspace: "/src".to_string(),
            environment: crate::sandbox::environment::Provenance {
                origin: crate::sandbox::environment::Origin::Backend {
                    from: "the Docker image".to_string(),
                },
                variables: vec![crate::sandbox::environment::Variable {
                    name: "TOKEN".to_string(),
                    change: crate::sandbox::environment::Change::Unchanged,
                }],
                host_paths: Vec::new(),
                steps: Vec::new(),
            },
            forwards: Vec::new(),
        };

        let json = serde_json::to_string(&inspection).expect("serialises");
        assert!(!json.contains("container"), "{json}");
        assert!(!json.contains("SECRET-VALUE"), "{json}");
        assert!(json.contains("TOKEN"), "{json}");
    }

    #[test]
    fn a_provisioning_display_names_the_backend_step_remedy_and_escaped_output() {
        let error = Error::Provisioning {
            failure: Box::new(super::ProvisioningFailure {
                class: super::ProvisioningClass::Failed,
                backend: Some("docker".to_string()),
                step: Some("fetch".to_string()),
                kind: Some("command".to_string()),
                reason: "it failed".to_string(),
                remedy: "fix the step".to_string(),
                exit_code: Some(7),
                output: Some("raw\u{1b}[2J".to_string()),
            }),
        };
        let rendered = error.to_string();
        assert!(rendered.contains("docker"), "{rendered}");
        assert!(rendered.contains("fetch"), "{rendered}");
        assert!(rendered.contains("command"), "{rendered}");
        assert!(rendered.contains("fix the step"), "{rendered}");
        assert!(rendered.contains("exit code 7"), "{rendered}");
        assert!(!rendered.contains('\u{1b}'), "{rendered}");
    }

    #[test]
    fn a_provision_step_keeps_its_settings() {
        let step: ProvisionStep =
            toml::from_str("identity = 'dev'\nkind = 'devshell'\ninstallable = './nix'\n")
                .expect("a provision step parses");
        assert_eq!(step.identity(), "dev");
        assert_eq!(step.kind(), "devshell");
        assert_eq!(
            step.settings
                .get("installable")
                .and_then(toml::Value::as_str),
            Some("./nix")
        );
        let rendered = toml::to_string(&step).expect("a provision step serialises");
        assert!(rendered.contains("installable"), "{rendered}");
    }

    #[test]
    fn only_workspace_variables_move_to_the_sandbox() {
        let contributions = Contributions {
            environment: std::collections::BTreeMap::from([
                ("CARGO_HOME".to_string(), "/host/repo/.cargo".to_string()),
                ("RUSTUP_HOME".to_string(), "/host/repo/.rustup".to_string()),
                (
                    "PATH".to_string(),
                    "/host/repo/.cargo/bin:/nix/store/abc/bin".to_string(),
                ),
                (
                    "NIX_LDFLAGS".to_string(),
                    "-L/nix/store/abc/lib".to_string(),
                ),
            ]),
            workspace_root: Some("/host/repo".into()),
            workspace_variables: vec![
                "CARGO_HOME".to_string(),
                "RUSTUP_HOME".to_string(),
                "PATH".to_string(),
            ],
            ..Contributions::default()
        };
        let environment = contributions.environment_for("/sandbox");
        assert_eq!(environment.variables["CARGO_HOME"], "/sandbox/.cargo");
        assert_eq!(environment.variables["RUSTUP_HOME"], "/sandbox/.rustup");
        assert_eq!(
            environment.variables["PATH"],
            "/sandbox/.cargo/bin:/nix/store/abc/bin"
        );
        assert_eq!(environment.variables["NIX_LDFLAGS"], "-L/nix/store/abc/lib");
        assert_eq!(environment.workspace, "/sandbox");
    }

    #[test]
    fn only_workspace_rooted_components_move() {
        let contributions = Contributions {
            environment: std::collections::BTreeMap::from([
                (
                    "PATH".to_string(),
                    "/host/repo/.cargo/bin:/host/repo-cache/bin:/nix/store/pkg/share/host/repo/bin"
                        .to_string(),
                ),
                ("CARGO_HOME".to_string(), "/host/repo/.cargo".to_string()),
                ("BACKUP".to_string(), "/host/repo.bak".to_string()),
            ]),
            workspace_root: Some("/host/repo".into()),
            workspace_variables: vec![
                "PATH".to_string(),
                "CARGO_HOME".to_string(),
                "BACKUP".to_string(),
            ],
            ..Contributions::default()
        };
        let environment = contributions.environment_for("/sandbox");
        assert_eq!(
            environment.variables["PATH"],
            "/sandbox/.cargo/bin:/host/repo-cache/bin:/nix/store/pkg/share/host/repo/bin",
            "a sibling directory and a store path keep their text"
        );
        assert_eq!(environment.variables["CARGO_HOME"], "/sandbox/.cargo");
        assert_eq!(
            environment.variables["BACKUP"], "/host/repo.bak",
            "a value that merely starts with the root is not the root"
        );
    }

    #[tokio::test]
    async fn the_contract_is_object_safe() {
        let sandbox: Arc<dyn Backend> = Arc::new(Stub);
        assert!(sandbox.list(&Scope::Machine).await.is_ok());
        let record = SandboxRecord {
            name: "demo".to_string(),
            backend: "stub".to_string(),
            project_slug: "project".to_string(),
            data: toml::Value::Table(Default::default()),
        };
        assert_eq!(record.name, "demo");
    }
}
