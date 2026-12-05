use std::path::Path;

use crate::config::Config;
use crate::metadata_store::StoredSandbox;
use crate::orchestrator::outcome::DeleteGuards;
use crate::provision::prepare::PrepareError;
use crate::sandbox::contract::{
    Error, ProvisionStep, ProvisioningClass, ProvisioningFailure, RequestedPort, SandboxRecord,
};

pub(super) fn unsupported(
    operation: &str,
    record: &SandboxRecord,
    primitive: &str,
    reason: &str,
    remedy: &str,
) -> Error {
    Error::Unsupported {
        operation: operation.to_string(),
        backend: record.backend.clone(),
        primitive: primitive.to_string(),
        reason: reason.to_string(),
        remedy: remedy.to_string(),
    }
}

pub(super) fn port(port: &crate::config::PortRequest) -> RequestedPort {
    RequestedPort {
        name: port.name.clone(),
        target: port.target,
    }
}

/// The ref that holds a sandbox's own work.
pub(super) fn sandbox_ref(branch: &str) -> String {
    let slug = branch.strip_prefix("litterbox/").unwrap_or(branch);
    format!("refs/litterbox/workspaces/{slug}")
}

/// The ref that records the revision both sides last agreed on.
pub(super) fn synced_ref(branch: &str) -> String {
    let slug = branch.strip_prefix("litterbox/").unwrap_or(branch);
    format!("refs/litterbox/synced/{slug}")
}

/// The refs a delete removes for `branch`.
pub(super) fn deleted_refs(branch: &str) -> Vec<String> {
    vec![branch.to_string(), sandbox_ref(branch), synced_ref(branch)]
}

/// Which guard flags the record needs and which were passed without their
/// condition holding.
pub(super) fn guard_set(
    guards: DeleteGuards,
    running: bool,
    invalid: bool,
    unmerged: bool,
) -> (Vec<String>, Vec<String>) {
    let mut needed = Vec::new();
    let mut unused = Vec::new();
    for (holds, passed, flag) in [
        (running, guards.running, "--ignore-running"),
        (invalid, guards.invalid, "--ignore-invalid"),
        (unmerged, guards.unmerged, "--ignore-unmerged"),
    ] {
        if holds && !passed {
            needed.push(flag.to_string());
        }
        if !holds && passed {
            unused.push(flag.to_string());
        }
    }
    (needed, unused)
}

/// The refusal that names what a delete would remove and the flags it needs.
pub(super) fn refusal(
    state: &str,
    stored: &StoredSandbox,
    staging: Option<&Path>,
    needed: &[String],
) -> String {
    let mut held = format!(
        "the record '{}', branches '{}' and '{}'",
        stored.sandbox.name,
        stored.branch_name,
        sandbox_ref(&stored.branch_name)
    );
    if let Some(staging) = staging {
        held.push_str(&format!(
            ", and the staging workspace '{}'",
            staging.display()
        ));
    }
    format!(
        "it is {state}; {held} may hold work the shared branch does not. Pass {} to delete \
         the record, state and branches.",
        needed.join(" and ")
    )
}

/// Why a step that runs project code is refused when the project has no consent.
const STEP_REASON: &str = "this project defines a provisioning step that runs or evaluates \
     project code; add its namespace to allowed-projects, or set allow-project-setup = true, in \
     ~/.config/agentkit/litterbox/config.toml to let it run";

/// What the user can do about a refused step.
const STEP_REMEDY: &str = "grant setup consent in \
     ~/.config/agentkit/litterbox/config.toml";

/// The structured refusal for a step this project may not run.
pub(super) fn step_refusal(
    config: &Config,
    project_slug: &str,
    backend: &str,
    step: &ProvisionStep,
    requires_consent: bool,
) -> Option<ProvisioningFailure> {
    if !requires_consent || config.command_steps_allowed(project_slug) {
        return None;
    }
    Some(ProvisioningFailure::new(
        ProvisioningClass::Denied,
        Some(backend.to_string()),
        Some(step.identity.clone()),
        Some(step.kind.clone()),
        STEP_REASON,
        format!("{STEP_REMEDY}, adding '{project_slug}' to allowed-projects"),
    ))
}

/// Turn a preparation error into a structured provisioning failure.
pub(super) fn failure_of(
    backend: &str,
    step: &ProvisionStep,
    error: PrepareError,
) -> ProvisioningFailure {
    ProvisioningFailure::new(
        error.class,
        Some(backend.to_string()),
        Some(step.identity.clone()),
        Some(step.kind.clone()),
        error.reason,
        error.remedy,
    )
}

/// Turn a preparation error into a contract error.
pub(super) fn preparation_failure(
    backend: &str,
    step: &ProvisionStep,
    error: PrepareError,
) -> Error {
    Error::Provisioning {
        failure: Box::new(failure_of(backend, step, error)),
    }
}

/// Log a structured provisioning refusal with its class and step fields.
pub(super) fn log_refusal(sandbox: &str, backend: &str, failure: &ProvisioningFailure) {
    tracing::warn!(
        sandbox = %sandbox,
        backend = %backend,
        class = failure.class.as_str(),
        step = failure.step.as_deref().unwrap_or(""),
        kind = failure.kind.as_deref().unwrap_or(""),
        reason = %failure.reason,
        "provisioning refused before create"
    );
}
