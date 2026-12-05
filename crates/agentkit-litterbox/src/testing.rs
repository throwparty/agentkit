//! The conformance suite a backend must pass.
//!
//! One generic exercise drives the contract's whole surface. It is run against
//! [`TestBackend`] always, and against the Docker backend when a daemon is
//! available, with no backend-specific branch in the suite itself.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;

use crate::sandbox::contract::{
    Backend, ContributionSort, ContributionSupport, Contributions, CreateMode, CreateRequest,
    Error, Execution, Inspection, Placement, ProvisioningClass, ProvisioningFailure, ResolvedStep,
    SandboxAction, SandboxRecord, SandboxStatus, Scope, Workspace,
};
use crate::sandbox::environment::{Origin, Provenance, StepProvenance};
use crate::sandbox::facets::{Forwarding, Lifecycle};
use crate::sandbox::report::{EgressPosture, Fallback, Readiness, State};

pub mod vcs;
pub use vcs::TestVcs;

/// Whether an injected failure happens before or after an operation's effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultPoint {
    /// Fail before changing anything.
    Before,
    /// Apply the operation's effects, then fail.
    After,
}

/// A call sequence shared by test doubles.
#[derive(Clone, Default)]
pub struct CallLog {
    entries: Arc<Mutex<Vec<String>>>,
}

impl CallLog {
    /// Append one operation to the sequence.
    pub fn record(&self, operation: impl Into<String>) {
        self.entries
            .lock()
            .expect("call log")
            .push(operation.into());
    }

    /// Return the operations recorded so far.
    pub fn entries(&self) -> Vec<String> {
        self.entries.lock().expect("call log").clone()
    }

    /// Discard operations used to arrange a test.
    pub fn clear(&self) {
        self.entries.lock().expect("call log").clear();
    }
}

/// A backend operation gate. Tests release it explicitly instead of sleeping.
#[derive(Clone)]
pub struct Gate {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl Gate {
    fn new() -> Self {
        Self {
            started: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Wait until the gated operation starts.
    pub async fn started(&self) {
        self.started.notified().await;
    }

    /// Allow the gated operation to finish.
    pub fn release(&self) {
        self.release.notify_one();
    }

    async fn wait(&self) {
        self.started.notify_one();
        self.release.notified().await;
    }
}

/// The resolved steps a test backend stores in its record payload.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct StoredSteps {
    steps: Vec<ResolvedStep>,
}

fn command_step(identity: &str, run: &str) -> ResolvedStep {
    ResolvedStep {
        identity: identity.to_string(),
        kind: "command".to_string(),
        placement: Placement::Sandbox,
        sandbox: Some(SandboxAction {
            run: run.to_string(),
        }),
        contributions: Contributions::default(),
    }
}

fn devshell_step(identity: &str, environment: BTreeMap<String, String>) -> ResolvedStep {
    ResolvedStep {
        identity: identity.to_string(),
        kind: "devshell".to_string(),
        placement: Placement::Host,
        sandbox: None,
        contributions: Contributions {
            environment,
            ..Contributions::default()
        },
    }
}

/// The provenance a persisted record carries: its steps, in list order.
fn persisted_provenance(steps: &[ResolvedStep]) -> Provenance {
    Provenance {
        origin: Origin::Default,
        variables: Vec::new(),
        host_paths: Vec::new(),
        steps: steps
            .iter()
            .flat_map(|step| {
                if step.contributions.provenance.steps.is_empty() {
                    vec![StepProvenance {
                        identity: step.identity.clone(),
                        kind: step.kind.clone(),
                        variables: Vec::new(),
                    }]
                } else {
                    step.contributions.provenance.steps.clone()
                }
            })
            .collect(),
    }
}

/// An in-memory backend that honours the contract without confining anything.
/// Collect every file under `dir`, relative to `base`.
fn collect_files(
    base: &std::path::Path,
    dir: &std::path::Path,
    out: &mut Vec<(std::path::PathBuf, Vec<u8>)>,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect_files(base, &path, out)?;
        } else {
            let relative = path.strip_prefix(base).unwrap_or(&path).to_path_buf();
            out.push((relative, std::fs::read(&path)?));
        }
    }
    Ok(())
}

pub struct TestBackend {
    records: Mutex<Vec<SandboxRecord>>,
    files: Mutex<std::collections::HashMap<String, Vec<u8>>>,
    paused: Mutex<std::collections::HashSet<String>>,
    requests: Mutex<Vec<CreateRequest>>,
    deleted: Mutex<std::collections::HashSet<String>>,
    /// Every delete this backend performed, in order.
    delete_log: Mutex<Vec<String>>,
    exec_environments: Mutex<std::collections::HashMap<String, BTreeMap<String, String>>>,
    support: Vec<ContributionSupport>,
    fail_create: bool,
    provision_failure: Option<String>,
    workspace: String,
    refuse_bound: bool,
    unavailable: bool,
    calls: CallLog,
    create_gate: Option<Gate>,
    exec_gate: Option<Gate>,
    upload_faults: Mutex<Vec<FaultPoint>>,
    exec_faults: Mutex<Vec<String>>,
    inspect_faults: Mutex<Vec<String>>,
    replacement_fault: Mutex<bool>,
}

impl Default for TestBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl TestBackend {
    /// An empty backend.
    pub fn new() -> Self {
        Self {
            records: Mutex::new(Vec::new()),
            files: Mutex::new(std::collections::HashMap::new()),
            paused: Mutex::new(std::collections::HashSet::new()),
            requests: Mutex::new(Vec::new()),
            deleted: Mutex::new(std::collections::HashSet::new()),
            delete_log: Mutex::new(Vec::new()),
            exec_environments: Mutex::new(std::collections::HashMap::new()),
            support: Vec::new(),
            fail_create: false,
            provision_failure: None,
            workspace: "/sandbox".to_string(),
            refuse_bound: false,
            unavailable: false,
            calls: CallLog::default(),
            create_gate: None,
            exec_gate: None,
            upload_faults: Mutex::new(Vec::new()),
            exec_faults: Mutex::new(Vec::new()),
            inspect_faults: Mutex::new(Vec::new()),
            replacement_fault: Mutex::new(false),
        }
    }

    /// A backend whose create always fails, for rollback tests.
    pub fn failing() -> Self {
        Self {
            fail_create: true,
            ..Self::new()
        }
    }

    /// A backend whose create fails when it reaches the named step.
    pub fn failing_step(identity: &str) -> Self {
        Self {
            provision_failure: Some(identity.to_string()),
            ..Self::new()
        }
    }

    /// A backend that reports the given contribution support state.
    pub fn with_provision_state(mut self, state: State) -> Self {
        self.support = [ContributionSort::Environment, ContributionSort::Mount]
            .into_iter()
            .map(|sort| ContributionSupport {
                sort,
                state,
                reason: Some("the test backend reports this state".to_string()),
                remedy: Some("accept it or choose another backend".to_string()),
                fallback: (state == State::Degraded).then(|| Fallback {
                    name: "a weaker mechanism".to_string(),
                    does_not_bound: "some of the host".to_string(),
                }),
            })
            .collect();
        self
    }

    /// A backend that reports the given contribution sorts as available.
    pub fn with_support(mut self, sorts: &[crate::sandbox::contract::ContributionSort]) -> Self {
        self.support = sorts
            .iter()
            .map(|sort| ContributionSupport {
                sort: *sort,
                state: State::Available,
                reason: None,
                remedy: None,
                fallback: None,
            })
            .collect();
        self
    }

    /// A backend whose create reports that this host cannot run it.
    ///
    /// Stands in for a mechanism the host policy blocks, so a test can check
    /// that a live suite skips instead of failing.
    pub fn unavailable() -> Self {
        Self {
            unavailable: true,
            ..Self::new()
        }
    }

    /// A backend that records the mask it was given and refuses to mask.
    ///
    /// Stands in for a mechanism that cannot hide a bound workspace's VCS
    /// metadata, such as Seatbelt today.
    pub fn refusing_bound() -> Self {
        Self {
            refuse_bound: true,
            unavailable: false,
            ..Self::new()
        }
    }

    /// Share a call sequence with another test double.
    pub fn with_call_log(mut self, calls: CallLog) -> Self {
        self.calls = calls;
        self
    }

    /// The call sequence shared with another test double.
    pub fn calls(&self) -> CallLog {
        self.calls.clone()
    }

    /// Hold the next create until the test releases it.
    pub fn gate_create(&mut self) -> Gate {
        let gate = Gate::new();
        self.create_gate = Some(gate.clone());
        gate
    }

    /// Hold every exec until the test releases it.
    pub fn gate_exec(&mut self) -> Gate {
        let gate = Gate::new();
        self.exec_gate = Some(gate.clone());
        gate
    }

    /// Fail the next upload at the requested side of its file changes.
    pub fn fail_next_upload(&self, point: FaultPoint) {
        self.upload_faults
            .lock()
            .expect("test backend lock")
            .push(point);
    }

    /// Return the next exec with a nonzero status and this diagnostic.
    pub fn fail_next_exec(&self, stderr: &str) {
        self.exec_faults
            .lock()
            .expect("test backend lock")
            .push(stderr.to_string());
    }

    /// Stop a replacement after its first deleted path.
    pub fn fail_next_replacement(&self) {
        *self.replacement_fault.lock().expect("test backend lock") = true;
    }

    /// Seed one sandbox file.
    pub fn insert_file(&self, path: &str, contents: &[u8]) {
        self.files
            .lock()
            .expect("test backend lock")
            .insert(path.to_string(), contents.to_vec());
    }

    /// Read one sandbox file.
    pub fn file(&self, path: &str) -> Option<Vec<u8>> {
        self.files
            .lock()
            .expect("test backend lock")
            .get(path)
            .cloned()
    }

    /// Fail the next inspection with this diagnostic.
    pub fn fail_next_inspect(&self, message: &str) {
        self.inspect_faults
            .lock()
            .expect("test backend lock")
            .push(message.to_string());
    }

    /// The create requests this backend has seen, in order.
    pub fn requests(&self) -> Vec<CreateRequest> {
        self.requests.lock().expect("test backend lock").clone()
    }

    /// Make a record's compute look gone without removing the record.
    pub fn mark_missing(&self, name: &str) {
        self.deleted
            .lock()
            .expect("test backend lock")
            .insert(name.to_string());
    }

    /// Every delete this backend performed, in order.
    pub fn deletes(&self) -> Vec<String> {
        self.delete_log.lock().expect("test backend lock").clone()
    }

    /// The environment an exec would apply, recorded by name.
    pub fn exec_environment(&self, name: &str) -> Option<BTreeMap<String, String>> {
        self.exec_environments
            .lock()
            .expect("test backend lock")
            .get(name)
            .cloned()
    }

    fn apply_replacement(&self, command: &[String]) -> Result<Execution, Error> {
        let root = &command[4];
        let incoming = &command[5];
        let deleted_count = command[6].parse::<usize>().expect("deleted count");
        let entry_count = command[7].parse::<usize>().expect("entry count");
        let partial =
            std::mem::take(&mut *self.replacement_fault.lock().expect("test backend lock"));
        let mut files = self
            .files
            .lock()
            .map_err(|_| Error::failed("test backend lock poisoned"))?;
        for (index, relative) in command[9..9 + deleted_count].iter().enumerate() {
            let target = format!("{root}/{relative}");
            files.remove(&target);
            let prefix = format!("{target}/");
            files.retain(|path, _| !path.starts_with(&prefix));
            if partial && index == 0 {
                return Ok(Execution {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: "injected partial replacement".to_string(),
                });
            }
        }
        let entries = 9 + deleted_count;
        for index in 0..entry_count {
            let relative = &command[entries + index * 2 + 1];
            let target = format!("{root}/{relative}");
            files.remove(&target);
            let prefix = format!("{target}/");
            files.retain(|path, _| !path.starts_with(&prefix));
            if partial && deleted_count == 0 && index == 0 {
                return Ok(Execution {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: "injected partial replacement".to_string(),
                });
            }
        }
        let prefix = format!("{incoming}/");
        let moved: Vec<(String, String, Vec<u8>)> = files
            .iter()
            .filter_map(|(path, bytes)| {
                path.strip_prefix(&prefix)
                    .map(|relative| (path.clone(), format!("{root}/{relative}"), bytes.clone()))
            })
            .collect();
        for (source, target, bytes) in moved {
            files.remove(&source);
            files.insert(target, bytes);
        }
        Ok(Execution {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    }

    fn take_upload_fault(&self, point: FaultPoint) -> Result<(), Error> {
        let mut faults = self.upload_faults.lock().expect("test backend lock");
        if let Some(index) = faults.iter().position(|candidate| *candidate == point) {
            faults.remove(index);
            return Err(Error::failed(format!("injected {point:?} upload fault")));
        }
        Ok(())
    }

    fn environment_for(&self, sandbox: &SandboxRecord) -> Result<BTreeMap<String, String>, Error> {
        let stored: StoredSteps = sandbox
            .data
            .clone()
            .try_into()
            .map_err(|error: toml::de::Error| Error::failed(error.to_string()))?;
        Ok(stored
            .steps
            .iter()
            .find_map(|step| {
                (!step.contributions.environment.is_empty()).then_some(&step.contributions)
            })
            .map(|contributions| contributions.environment_for(&self.workspace).variables)
            .unwrap_or_default())
    }
}

impl Backend for TestBackend {
    fn create<'a>(
        &'a self,
        request: &'a CreateRequest,
    ) -> BoxFuture<'a, Result<SandboxRecord, Error>> {
        Box::pin(async move {
            request.workspace.validate()?;
            self.calls.record(format!("create:{}", request.name));
            self.requests
                .lock()
                .map_err(|_| Error::failed("test backend lock poisoned"))?
                .push(request.clone());
            if let Some(gate) = &self.create_gate {
                gate.wait().await;
            }
            if self.unavailable {
                return Err(Error::Unavailable {
                    backend: "test".to_string(),
                    reason: "the host policy blocks this mechanism".to_string(),
                    remedy: "run the test on a host that allows it".to_string(),
                });
            }
            if self.refuse_bound
                && request.workspace.binding == crate::sandbox::contract::WorkspaceBinding::Bound
            {
                return Err(Error::Unsupported {
                    operation: format!("bind the workspace for sandbox '{}'", request.name),
                    backend: "test".to_string(),
                    primitive: "a masked host directory".to_string(),
                    reason: "this mechanism cannot hide a bound workspace's VCS metadata"
                        .to_string(),
                    remedy: "use binding = 'copied'".to_string(),
                });
            }
            if self.fail_create {
                return Err(Error::failed("the mechanism refused to create the sandbox"));
            }
            if let Some(identity) = &self.provision_failure
                && request
                    .provision
                    .iter()
                    .any(|step| step.identity() == identity)
            {
                return Err(Error::Provisioning {
                    failure: Box::new(ProvisioningFailure {
                        class: ProvisioningClass::Failed,
                        backend: Some("test".to_string()),
                        step: Some(identity.clone()),
                        kind: Some("command".to_string()),
                        reason: format!("provisioning step '{identity}' failed with exit code 7"),
                        remedy: "fix the step and create again".to_string(),
                        exit_code: Some(7),
                        output: Some("boom".to_string()),
                    }),
                });
            }
            {
                let records = self
                    .records
                    .lock()
                    .map_err(|_| Error::failed("test backend lock poisoned"))?;
                if let Some(existing) = records
                    .iter()
                    .find(|existing| existing.name == request.name)
                {
                    if request.mode == CreateMode::ReuseExisting {
                        let mut deleted = self
                            .deleted
                            .lock()
                            .map_err(|_| Error::failed("test backend lock poisoned"))?;
                        if deleted.remove(&request.name) {
                            return Ok(existing.clone());
                        }
                    }
                    return Err(Error::Conflict {
                        name: request.name.clone(),
                    });
                }
            }
            if let Ok(bytes) = std::fs::read(request.workspace.source.join("README.md")) {
                self.files
                    .lock()
                    .map_err(|_| Error::failed("test backend lock poisoned"))?
                    .insert(format!("{}/README.md", self.workspace), bytes);
            }
            let data = toml::Value::try_from(StoredSteps {
                steps: request.provision.clone(),
            })
            .map_err(|error| Error::failed(error.to_string()))?;
            let record = SandboxRecord {
                name: request.name.clone(),
                backend: "test".to_string(),
                project_slug: request.project_slug.clone(),
                data,
            };
            self.records
                .lock()
                .map_err(|_| Error::failed("test backend lock poisoned"))?
                .push(record.clone());
            self.deleted
                .lock()
                .map_err(|_| Error::failed("test backend lock poisoned"))?
                .remove(&request.name);
            Ok(record)
        })
    }

    fn list<'a>(&'a self, scope: &'a Scope) -> BoxFuture<'a, Result<Vec<SandboxRecord>, Error>> {
        Box::pin(async move {
            let records = self
                .records
                .lock()
                .map_err(|_| Error::failed("test backend lock poisoned"))?
                .clone();
            Ok(match scope {
                Scope::Repository { project_slug } => records
                    .into_iter()
                    .filter(|record| &record.project_slug == project_slug)
                    .collect(),
                Scope::Machine => records,
            })
        })
    }

    fn exec<'a>(
        &'a self,
        sandbox: &'a SandboxRecord,
        command: &'a [String],
    ) -> BoxFuture<'a, Result<Execution, Error>> {
        Box::pin(async move {
            self.calls.record(format!("exec:{}:start", sandbox.name));
            let environment = self.environment_for(sandbox)?;
            self.exec_environments
                .lock()
                .map_err(|_| Error::failed("test backend lock poisoned"))?
                .insert(sandbox.name.clone(), environment);
            if let Some(gate) = &self.exec_gate {
                gate.wait().await;
            }
            let failure = self
                .exec_faults
                .lock()
                .map_err(|_| Error::failed("test backend lock poisoned"))?
                .pop();
            if let Some(stderr) = failure {
                self.calls.record(format!("exec:{}:end", sandbox.name));
                return Ok(Execution {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr,
                });
            }
            if command
                .get(3)
                .is_some_and(|marker| marker == "litterbox-replace")
            {
                let execution = self.apply_replacement(command)?;
                self.calls.record(format!("exec:{}:end", sandbox.name));
                return Ok(execution);
            }
            let script = command.last().cloned().unwrap_or_default();
            if let Some(path) = script.split_whitespace().find(|part| part.starts_with('/')) {
                let files = self
                    .files
                    .lock()
                    .map_err(|_| Error::failed("test backend lock poisoned"))?;
                if let Some(bytes) = files.get(path) {
                    return Ok(Execution {
                        exit_code: 0,
                        stdout: String::from_utf8_lossy(bytes).into_owned(),
                        stderr: String::new(),
                    });
                }
                return Err(Error::NotFound {
                    name: path.to_string(),
                });
            }
            self.calls.record(format!("exec:{}:end", sandbox.name));
            Ok(Execution {
                exit_code: 0,
                stdout: "conformance\n".to_string(),
                stderr: String::new(),
            })
        })
    }

    fn upload<'a>(
        &'a self,
        sandbox: &'a SandboxRecord,
        source: &'a std::path::Path,
        destination: &'a str,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            self.calls.record(format!("upload:{}", sandbox.name));
            self.take_upload_fault(FaultPoint::Before)?;
            (|| -> Result<(), Error> {
                if !destination.starts_with(&self.workspace) {
                    return Err(Error::Denied {
                        operation: format!("upload to {destination}"),
                        reason: "outside the sandbox workspace".to_string(),
                    });
                }
                let mut files = self
                    .files
                    .lock()
                    .map_err(|_| Error::failed("test backend lock poisoned"))?;

                if source.is_dir() {
                    let mut collected = Vec::new();
                    collect_files(source, source, &mut collected).map_err(|error| {
                        Error::failed(format!("could not read the tree: {error}"))
                    })?;
                    for (relative, bytes) in collected {
                        files.insert(
                            format!("{destination}/{}", relative.to_string_lossy()),
                            bytes,
                        );
                    }
                    return Ok(());
                }

                let name = source
                    .file_name()
                    .ok_or_else(|| Error::failed("the upload path has no file name"))?;
                let bytes = std::fs::read(source).map_err(|error| {
                    Error::failed(format!("could not read the fixture: {error}"))
                })?;
                files.insert(format!("{destination}/{}", name.to_string_lossy()), bytes);
                Ok(())
            })()?;
            self.take_upload_fault(FaultPoint::After)
        })
    }

    fn download<'a>(
        &'a self,
        _sandbox: &'a SandboxRecord,
        source: &'a str,
        destination: &'a std::path::Path,
        _selector: Option<std::sync::Arc<dyn crate::sandbox::contract::SnapshotSelector>>,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            if !source.starts_with(&self.workspace) {
                return Err(Error::Denied {
                    operation: format!("download from {source}"),
                    reason: "outside the sandbox workspace".to_string(),
                });
            }
            let files = self
                .files
                .lock()
                .map_err(|_| Error::failed("test backend lock poisoned"))?;

            if let Some(bytes) = files.get(source) {
                let name = std::path::Path::new(source)
                    .file_name()
                    .ok_or_else(|| Error::failed("the transfer path has no file name"))?;
                let target = destination.join(name);
                std::fs::write(&target, bytes).map_err(|error| {
                    Error::failed(format!("could not write the download: {error}"))
                })?;
                return Ok(());
            }

            let prefix = format!("{}/", source.trim_end_matches('/'));
            let mut any = false;
            for (path, bytes) in files.iter().filter(|(path, _)| path.starts_with(&prefix)) {
                let relative = &path[prefix.len()..];
                let target = destination.join(relative);
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(|error| {
                        Error::failed(format!("could not create the download tree: {error}"))
                    })?;
                }
                std::fs::write(&target, bytes).map_err(|error| {
                    Error::failed(format!("could not write the download: {error}"))
                })?;
                any = true;
            }
            if !any {
                if source == self.workspace {
                    return Ok(());
                }
                return Err(Error::NotFound {
                    name: source.to_string(),
                });
            }
            Ok(())
        })
    }

    fn inspect<'a>(
        &'a self,
        sandbox: &'a SandboxRecord,
    ) -> BoxFuture<'a, Result<Inspection, Error>> {
        Box::pin(async move {
            if let Some(message) = self
                .inspect_faults
                .lock()
                .map_err(|_| Error::failed("test backend lock poisoned"))?
                .pop()
            {
                return Err(Error::failed(message));
            }
            // The record is the persisted handle, so a fresh backend reads the
            // provenance from it. Only a delete this backend performed makes a
            // record missing.
            let stored: StoredSteps = sandbox
                .data
                .clone()
                .try_into()
                .map_err(|error: toml::de::Error| Error::failed(error.to_string()))?;
            let deleted = self
                .deleted
                .lock()
                .map_err(|_| Error::failed("test backend lock poisoned"))?
                .contains(&sandbox.name);
            let paused = self
                .paused
                .lock()
                .map_err(|_| Error::failed("test backend lock poisoned"))?
                .contains(&sandbox.name);
            let status = if deleted {
                SandboxStatus::Missing
            } else if paused {
                SandboxStatus::Paused
            } else {
                SandboxStatus::Active
            };
            Ok(Inspection {
                name: sandbox.name.clone(),
                backend: "test".to_string(),
                status,
                egress: EgressPosture::Denied,
                workspace: self.workspace.clone(),
                environment: persisted_provenance(&stored.steps),
                forwards: Vec::new(),
            })
        })
    }

    fn delete<'a>(
        &'a self,
        sandbox: &'a SandboxRecord,
    ) -> BoxFuture<'a, Result<crate::sandbox::contract::Teardown, Error>> {
        Box::pin(async move {
            self.calls.record(format!("delete:{}", sandbox.name));
            self.records
                .lock()
                .map_err(|_| Error::failed("test backend lock poisoned"))?
                .retain(|record| record.name != sandbox.name);
            self.paused
                .lock()
                .map_err(|_| Error::failed("test backend lock poisoned"))?
                .remove(&sandbox.name);
            self.deleted
                .lock()
                .map_err(|_| Error::failed("test backend lock poisoned"))?
                .insert(sandbox.name.clone());
            self.delete_log
                .lock()
                .map_err(|_| Error::failed("test backend lock poisoned"))?
                .push(sandbox.name.clone());
            self.exec_environments
                .lock()
                .map_err(|_| Error::failed("test backend lock poisoned"))?
                .remove(&sandbox.name);
            Ok(crate::sandbox::contract::Teardown {
                compute_stopped: true,
                state_paths: Vec::new(),
                detail: None,
            })
        })
    }

    fn stop<'a>(
        &'a self,
        sandbox: &'a SandboxRecord,
    ) -> BoxFuture<'a, Result<crate::sandbox::contract::Teardown, Error>> {
        Box::pin(async move {
            self.deleted
                .lock()
                .map_err(|_| Error::failed("test backend lock poisoned"))?
                .insert(sandbox.name.clone());
            Ok(crate::sandbox::contract::Teardown {
                compute_stopped: true,
                state_paths: Vec::new(),
                detail: None,
            })
        })
    }

    fn readiness<'a>(&'a self) -> BoxFuture<'a, Result<Readiness, Error>> {
        Box::pin(async {
            Ok(Readiness {
                backend: "test".to_string(),
                checks: Vec::new(),
            })
        })
    }

    fn capabilities<'a>(
        &'a self,
    ) -> BoxFuture<'a, Result<Vec<crate::sandbox::report::Capability>, Error>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn contribution_support(&self) -> Vec<ContributionSupport> {
        self.support.clone()
    }
}

impl Forwarding for TestBackend {
    fn forwards<'a>(
        &'a self,
        _sandbox: &'a SandboxRecord,
    ) -> BoxFuture<'a, Result<Vec<crate::sandbox::contract::Forward>, Error>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

impl Lifecycle for TestBackend {
    fn pause<'a>(&'a self, sandbox: &'a SandboxRecord) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            self.calls.record(format!("pause:{}", sandbox.name));
            self.paused
                .lock()
                .map_err(|_| Error::failed("test backend lock poisoned"))?
                .insert(sandbox.name.clone());
            Ok(())
        })
    }

    fn resume<'a>(&'a self, sandbox: &'a SandboxRecord) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            self.calls.record(format!("resume:{}", sandbox.name));
            self.paused
                .lock()
                .map_err(|_| Error::failed("test backend lock poisoned"))?
                .remove(&sandbox.name);
            Ok(())
        })
    }
}

/// A name that does not collide with a concurrent or previous run.
pub fn run_name(stem: &str) -> String {
    format!("{stem}-{}", std::process::id())
}

/// Drive a backend through the whole contract.
pub async fn exercise<S: Backend + ?Sized>(backend: &S) -> Result<(), Error> {
    let workspace = tempfile::tempdir()
        .map_err(|error| Error::failed(format!("could not stage a workspace: {error}")))?;
    std::fs::write(workspace.path().join("README.md"), "hello\n")
        .map_err(|error| Error::failed(format!("could not write the fixture: {error}")))?;

    let name = run_name("conformance");
    let request = CreateRequest {
        name: name.clone(),
        project_slug: "conformance".to_string(),
        workspace: Workspace::copied(workspace.path().to_path_buf()),
        provision: Vec::new(),
        forward_bind: "127.0.0.1".to_string(),
        ports: Vec::new(),
        mode: CreateMode::Fresh,
    };

    let record = backend.create(&request).await?;
    assert_eq!(record.name, name, "create returns the name");

    match backend.create(&request).await {
        Err(Error::Conflict { .. }) => {}
        other => panic!("a duplicate name must conflict, got {other:?}"),
    }

    let scope = Scope::Repository {
        project_slug: "conformance".to_string(),
    };
    let inspection = backend.inspect(&record).await?;
    let workspace_path = inspection.workspace.clone();
    assert!(
        workspace_path.starts_with('/'),
        "the backend reports an absolute workspace: {workspace_path}"
    );

    let prepared = backend
        .exec(
            &record,
            &[
                "sh".to_string(),
                "-c".to_string(),
                format!("cat {workspace_path}/README.md"),
            ],
        )
        .await?;
    assert_eq!(
        prepared.stdout, "hello\n",
        "create materialised the prepared workspace"
    );

    let listed = backend.list(&scope).await?;
    assert!(
        listed.iter().any(|entry| entry.name == record.name),
        "a created sandbox is enumerable"
    );
    let machine = backend.list(&Scope::Machine).await?;
    assert!(
        machine.iter().any(|entry| entry.name == record.name),
        "a created sandbox appears in machine scope"
    );
    let other = backend
        .list(&Scope::Repository {
            project_slug: "another-project".to_string(),
        })
        .await?;
    assert!(
        other.is_empty(),
        "repository scope does not leak another project: {other:?}"
    );

    let execution = backend
        .exec(
            &record,
            &[
                "sh".to_string(),
                "-c".to_string(),
                "echo conformance".to_string(),
            ],
        )
        .await?;
    assert_eq!(
        execution.exit_code, 0,
        "exec succeeds: {}",
        execution.stderr
    );
    assert!(
        execution.stdout.contains("conformance"),
        "exec returns stdout: {}",
        execution.stdout
    );

    // Uploading into a populated directory merges rather than replaces.
    let extra = tempfile::tempdir()
        .map_err(|error| Error::failed(format!("could not stage an upload: {error}")))?;
    std::fs::write(extra.path().join("notes.txt"), "notes\n")
        .map_err(|error| Error::failed(format!("could not write the fixture: {error}")))?;
    backend
        .upload(&record, &extra.path().join("notes.txt"), &workspace_path)
        .await?;

    let uploaded = backend
        .exec(
            &record,
            &[
                "sh".to_string(),
                "-c".to_string(),
                format!("cat {workspace_path}/notes.txt"),
            ],
        )
        .await?;
    assert_eq!(uploaded.stdout, "notes\n", "the upload landed");

    let existing = backend
        .exec(
            &record,
            &[
                "sh".to_string(),
                "-c".to_string(),
                format!("cat {workspace_path}/README.md"),
            ],
        )
        .await?;
    assert_eq!(
        existing.stdout, "hello\n",
        "an upload merges into a populated directory"
    );

    // A destination outside the workspace is refused, not silently confined.
    match backend
        .upload(&record, &extra.path().join("notes.txt"), "/etc")
        .await
    {
        Err(Error::Denied { .. }) | Err(Error::Unsupported { .. }) => {}
        other => panic!("an escaping upload must be refused, got {other:?}"),
    }

    let downloaded = tempfile::tempdir()
        .map_err(|error| Error::failed(format!("could not stage a download: {error}")))?;
    backend
        .download(
            &record,
            &format!("{workspace_path}/README.md"),
            downloaded.path(),
            None,
        )
        .await?;
    let round_trip = std::fs::read_to_string(downloaded.path().join("README.md"))
        .map_err(|error| Error::failed(format!("the download wrote nothing: {error}")))?;
    assert_eq!(round_trip, "hello\n", "transfer round-trips the bytes");

    let inspection = backend.inspect(&record).await?;
    assert_eq!(
        inspection.status,
        SandboxStatus::Active,
        "inspect reports active"
    );
    assert_eq!(
        inspection.workspace, workspace_path,
        "inspect reports the workspace"
    );

    backend.delete(&record).await?;
    let listed = backend.list(&scope).await?;
    assert!(
        !listed.iter().any(|entry| entry.name == record.name),
        "delete removes the record"
    );
    assert_eq!(
        backend.inspect(&record).await?.status,
        SandboxStatus::Missing,
        "a deleted sandbox is reported missing"
    );
    backend.delete(&record).await?;

    exercise_provisioning(backend).await?;

    Ok(())
}

/// Drive provisioning: an ordered sequence must be applied and reported.
pub async fn exercise_provisioning<S: Backend + ?Sized>(backend: &S) -> Result<(), Error> {
    let workspace = tempfile::tempdir()
        .map_err(|error| Error::failed(format!("could not stage a workspace: {error}")))?;
    std::fs::write(workspace.path().join("README.md"), "hello\n")
        .map_err(|error| Error::failed(format!("could not write the fixture: {error}")))?;

    let request = CreateRequest {
        name: run_name("provisioning"),
        project_slug: "conformance".to_string(),
        workspace: Workspace::copied(workspace.path().to_path_buf()),
        provision: vec![
            command_step("z-first", "true"),
            command_step("a-second", "true"),
        ],
        forward_bind: "127.0.0.1".to_string(),
        ports: Vec::new(),
        mode: CreateMode::Fresh,
    };

    let record = backend.create(&request).await?;
    let inspection = backend.inspect(&record).await?;
    let identities: Vec<&str> = inspection
        .environment
        .steps
        .iter()
        .map(|step| step.identity.as_str())
        .collect();
    assert_eq!(
        identities,
        vec!["z-first", "a-second"],
        "the backend reports the resolved steps in list order"
    );
    assert!(
        inspection
            .environment
            .steps
            .iter()
            .all(|step| step.kind == "command"),
        "the backend reports each step's kind"
    );

    backend.delete(&record).await?;
    Ok(())
}

/// Drive the lifecycle facet: pause, observe, resume, observe.
pub async fn exercise_lifecycle<S: Lifecycle + ?Sized>(backend: &S) -> Result<(), Error> {
    let workspace = tempfile::tempdir()
        .map_err(|error| Error::failed(format!("could not stage a workspace: {error}")))?;
    std::fs::write(workspace.path().join("README.md"), "hello\n")
        .map_err(|error| Error::failed(format!("could not write the fixture: {error}")))?;

    let request = CreateRequest {
        name: run_name("lifecycle"),
        project_slug: "conformance".to_string(),
        workspace: Workspace::copied(workspace.path().to_path_buf()),
        provision: Vec::new(),
        forward_bind: "127.0.0.1".to_string(),
        ports: Vec::new(),
        mode: CreateMode::Fresh,
    };

    let record = backend.create(&request).await?;
    backend.pause(&record).await?;
    assert_eq!(
        backend.inspect(&record).await?.status,
        SandboxStatus::Paused,
        "pause is observable"
    );
    backend.resume(&record).await?;
    assert_eq!(
        backend.inspect(&record).await?.status,
        SandboxStatus::Active,
        "resume is observable"
    );
    backend.delete(&record).await?;
    Ok(())
}

/// A Git backend over a host repository, for tests that need a real one.
///
/// The orchestrator may not name a backend, so tests reach the real Git
/// through this helper instead.
pub fn git_backend(host: &std::path::Path) -> Result<Arc<dyn crate::vcs::Vcs>, Error> {
    Ok(Arc::new(crate::vcs::git::GitVcs::open(host)?))
}

/// An operation the mechanism does not provide is refused structurally.
pub fn exercise_absent_facet() -> Result<(), Error> {
    let core: Arc<dyn Backend> = Arc::new(TestBackend::new());
    let selected = crate::sandbox::selected::Selected::new("test", core);

    match selected.lifecycle_or_unsupported("pause") {
        Err(Error::Unsupported {
            operation,
            backend,
            primitive,
            reason,
            remedy,
        }) => {
            assert_eq!(operation, "pause");
            assert_eq!(backend, "test");
            assert!(!primitive.is_empty(), "the missing primitive is named");
            assert!(!reason.is_empty(), "the reason is given");
            assert!(!remedy.is_empty(), "a remedy is offered");
            Ok(())
        }
        Err(other) => Err(Error::failed(format!(
            "an absent facet must be unsupported, got {other}"
        ))),
        Ok(_) => Err(Error::failed(
            "an absent facet was accepted instead of refused",
        )),
    }
}

/// Drive a backend whose create is expected to fail, and prove nothing
/// survived it.
pub async fn exercise_failed_create<S: Backend + ?Sized>(backend: &S) -> Result<(), Error> {
    exercise_failed_create_with(backend, &run_name("conformance-failure"), Vec::new()).await
}

/// Drive a failing create, optionally failing through a provisioning step.
pub async fn exercise_failed_create_with<S: Backend + ?Sized>(
    backend: &S,
    name: &str,
    provision: Vec<ResolvedStep>,
) -> Result<(), Error> {
    let workspace = tempfile::tempdir()
        .map_err(|error| Error::failed(format!("could not stage a workspace: {error}")))?;
    std::fs::write(workspace.path().join("README.md"), "hello\n")
        .map_err(|error| Error::failed(format!("could not write the fixture: {error}")))?;

    let request = CreateRequest {
        name: name.to_string(),
        project_slug: "conformance".to_string(),
        workspace: Workspace::copied(workspace.path().to_path_buf()),
        provision,
        forward_bind: "127.0.0.1".to_string(),
        ports: Vec::new(),
        mode: CreateMode::Fresh,
    };

    backend
        .create(&request)
        .await
        .expect_err("the backend must refuse to create");

    let listed = backend
        .list(&Scope::Repository {
            project_slug: "conformance".to_string(),
        })
        .await?;
    assert!(
        listed.iter().all(|record| record.name != name),
        "a failed create left a record behind"
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        StoredSteps, TestBackend, command_step, devshell_step, exercise, exercise_absent_facet,
        exercise_failed_create, exercise_lifecycle,
    };
    use crate::sandbox::contract::{
        Backend, ContributionSort, CreateMode, CreateRequest, Error, ResolvedStep, SandboxRecord,
        SandboxStatus, Workspace, WorkspaceBinding,
    };
    use crate::sandbox::report::State;

    #[tokio::test]
    async fn the_test_backend_conforms() {
        let backend = TestBackend::new();
        exercise(&backend).await.expect("the contract is honoured");
    }

    #[tokio::test]
    async fn the_test_backend_honours_the_lifecycle_facet() {
        let backend = TestBackend::new();
        exercise_lifecycle(&backend)
            .await
            .expect("pause and resume are observable");
    }

    #[tokio::test]
    async fn a_failed_create_leaves_no_record() {
        let backend = TestBackend::failing();
        exercise_failed_create(&backend)
            .await
            .expect("a failure leaves nothing behind");
    }

    #[tokio::test]
    async fn an_empty_bound_mask_is_refused_before_create() {
        let backend = TestBackend::new();
        let mut request = request(Vec::new());
        request.workspace = Workspace::copied("/tmp/checkout");
        request.workspace.binding = WorkspaceBinding::Bound;
        request.workspace.masked_paths.clear();

        let error = backend.create(&request).await.expect_err("empty mask");
        assert!(matches!(error, Error::Misconfigured { .. }), "{error:?}");
        assert!(error.to_string().contains("metadata mask"), "{error}");
    }

    #[test]
    fn an_absent_facet_is_reported_structurally() {
        exercise_absent_facet().expect("the refusal names its primitive, reason and remedy");
    }

    fn request(provision: Vec<ResolvedStep>) -> CreateRequest {
        CreateRequest {
            name: "recorded".to_string(),
            project_slug: "conformance".to_string(),
            workspace: Workspace::copied(std::path::PathBuf::from("/tmp/workspace")),
            provision,
            forward_bind: "127.0.0.1".to_string(),
            ports: Vec::new(),
            mode: CreateMode::Fresh,
        }
    }

    #[tokio::test]
    async fn the_test_backend_records_the_request_verbatim() {
        let backend = TestBackend::new();
        let provision = vec![
            command_step("first", "true"),
            command_step("second", "true"),
        ];
        backend
            .create(&request(provision.clone()))
            .await
            .expect("create");
        let recorded = backend.requests();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].provision, provision);
    }

    #[tokio::test]
    async fn the_test_backend_records_an_empty_sequence() {
        let backend = TestBackend::new();
        backend.create(&request(Vec::new())).await.expect("create");
        assert!(backend.requests()[0].provision.is_empty());
    }

    #[test]
    fn the_test_backend_reports_no_contributions() {
        assert!(TestBackend::new().contribution_support().is_empty());
    }

    #[test]
    fn a_backend_reports_the_sorts_it_was_given() {
        let support = TestBackend::new()
            .with_support(&[ContributionSort::Environment])
            .contribution_support();
        assert_eq!(support.len(), 1);
        assert_eq!(support[0].sort, ContributionSort::Environment);
        assert_eq!(support[0].state, State::Available);
    }

    #[tokio::test]
    async fn a_recorded_request_carries_only_its_own_steps() {
        let backend = TestBackend::new();
        let provision = vec![command_step("fetch", "true")];
        backend
            .create(&request(provision.clone()))
            .await
            .expect("create");
        let recorded = &backend.requests()[0];
        assert_eq!(
            recorded.provision, provision,
            "the request carries exactly the steps it was given"
        );
    }

    #[tokio::test]
    async fn contributions_reach_the_backend_at_their_step() {
        let backend = TestBackend::new();
        let environment = BTreeMap::from([("TOKEN".to_string(), "secret".to_string())]);
        let provision = vec![
            command_step("before", "true"),
            devshell_step("dev", environment.clone()),
            command_step("after", "true"),
        ];
        backend.create(&request(provision)).await.expect("create");
        let recorded = &backend.requests()[0];
        assert!(recorded.provision[0].contributions.environment.is_empty());
        assert_eq!(
            recorded.provision[1].contributions.environment, environment,
            "the devshell contributions sit at the devshell step"
        );
        assert!(recorded.provision[2].contributions.environment.is_empty());
    }

    #[tokio::test]
    async fn exec_applies_the_recorded_environment() {
        let backend = TestBackend::new();
        let environment = BTreeMap::from([("TOKEN".to_string(), "secret".to_string())]);
        let request = request(vec![devshell_step("dev", environment.clone())]);
        let record = backend.create(&request).await.expect("create");
        backend
            .exec(
                &record,
                &["sh".to_string(), "-c".to_string(), "true".to_string()],
            )
            .await
            .expect("exec");
        assert_eq!(
            backend.exec_environment("recorded").expect("environment"),
            environment
        );
    }

    #[test]
    fn a_record_is_readable_in_another_process() {
        let steps = vec![devshell_step(
            "dev",
            BTreeMap::from([("TOKEN".to_string(), "secret".to_string())]),
        )];
        let data = toml::Value::try_from(StoredSteps { steps }).expect("record data");
        let record = SandboxRecord {
            name: "demo".to_string(),
            backend: "test".to_string(),
            project_slug: "project".to_string(),
            data,
        };
        let stored = crate::metadata_store::StoredSandbox {
            sandbox: record,
            branch_name: "branch".to_string(),
            remote: false,
            binding: None,
            vcs: None,
            merge: None,
            resolution: None,
            restore: None,
        };
        let dir = tempfile::tempdir().expect("tempdir");
        crate::metadata_store::store_sandbox_at(dir.path(), "demo", &stored).expect("store");
        let record_path = dir.path().join("demo.toml");
        let marker = dir.path().join("child-ran");

        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "testing::tests::record_child_helper",
                "--nocapture",
            ])
            .env(
                "LBX_CHILD_RECORD",
                record_path.to_string_lossy().to_string(),
            )
            .env("LBX_CHILD_MARKER", marker.to_string_lossy().to_string())
            .status()
            .expect("child process");
        assert!(status.success(), "the child process failed");
        assert!(marker.exists(), "the child test did not run");
    }

    #[tokio::test]
    async fn record_child_helper() {
        let Ok(path) = std::env::var("LBX_CHILD_RECORD") else {
            return;
        };
        let stored: crate::metadata_store::StoredSandbox =
            toml::from_str(&std::fs::read_to_string(path).expect("record")).expect("record toml");

        let persisted: StoredSteps = stored
            .sandbox
            .data
            .clone()
            .try_into()
            .expect("the record carries the resolved steps");
        assert_eq!(persisted.steps.len(), 1);
        assert_eq!(
            persisted.steps[0].contributions.environment,
            BTreeMap::from([("TOKEN".to_string(), "secret".to_string())]),
            "the record carries the saved contributions"
        );

        // A fresh backend has seen no create: it reads the persisted record.
        let backend = TestBackend::new();
        let inspection = backend.inspect(&stored.sandbox).await.expect("inspect");
        assert_eq!(inspection.status, SandboxStatus::Active);
        assert_eq!(inspection.workspace, "/sandbox");
        assert_eq!(
            inspection
                .environment
                .steps
                .iter()
                .map(|step| step.identity.as_str())
                .collect::<Vec<_>>(),
            vec!["dev"],
            "the provenance comes from the persisted record"
        );
        assert!(
            inspection.environment.variables.is_empty(),
            "provenance carries no value"
        );

        backend
            .exec(
                &stored.sandbox,
                &["sh".to_string(), "-c".to_string(), "true".to_string()],
            )
            .await
            .expect("exec");
        assert_eq!(
            backend.exec_environment("demo").expect("environment"),
            BTreeMap::from([("TOKEN".to_string(), "secret".to_string())]),
            "a fresh backend applies the persisted environment"
        );

        std::fs::write(
            std::env::var("LBX_CHILD_MARKER").expect("marker path"),
            "ok",
        )
        .expect("marker");
    }
}
