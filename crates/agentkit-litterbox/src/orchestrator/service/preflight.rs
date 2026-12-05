use std::time::Instant;

use crate::config::Config;
use crate::provision::StepOutcome;
use crate::provision::kind::KindDescription;
use crate::provision::prepare::{self, SystemRunner};
use crate::sandbox::contract::{
    ContributionSupport, Error, ProvisionStep, ProvisioningClass, ProvisioningFailure,
};

use super::HOST_PREPARE_BUDGET;
use super::refs::{failure_of, step_refusal};

/// One step in a preflight plan.
#[derive(Clone, Debug)]
pub enum PlannedStep {
    /// The step resolved, with an optional consent refusal.
    Resolved {
        /// The generic step.
        step: ProvisionStep,
        /// The kind's placement, contribution sorts and consent requirement.
        description: KindDescription,
        /// The backend's support entries for the step's contribution sorts.
        support: Vec<ContributionSupport>,
        /// Consent refusal for a step that needs it, when one applies.
        refusal: Option<ProvisioningFailure>,
    },
    /// The step could not be resolved.
    Failed {
        /// The structured failure.
        failure: ProvisioningFailure,
    },
}

/// A preflight plan: the steps in order plus a whole-call failure.
#[derive(Debug)]
pub struct Preflight {
    /// Each step's outcome, in the selected backend's order.
    pub steps: Vec<PlannedStep>,
    /// A configuration or compatibility failure that prevented resolution.
    pub failure: Option<Error>,
}

/// Build the shared create/doctor plan for the selected backend.
pub fn preflight(
    config: &Config,
    project_slug: &str,
    backend: &str,
    support: &[ContributionSupport],
) -> Preflight {
    match crate::provision::preflight_steps(config, backend, support) {
        Ok(results) => {
            let mut steps = Vec::with_capacity(results.len());
            for result in results {
                match result {
                    StepOutcome::Resolved(planned) => {
                        let refusal = step_refusal(
                            config,
                            project_slug,
                            backend,
                            &planned.step,
                            planned.description.requires_consent,
                        );
                        let step_support = planned
                            .description
                            .sorts
                            .iter()
                            .filter_map(|sort| {
                                support.iter().find(|entry| entry.sort == *sort).cloned()
                            })
                            .collect();
                        steps.push(PlannedStep::Resolved {
                            step: planned.step,
                            description: planned.description,
                            support: step_support,
                            refusal,
                        });
                    }
                    StepOutcome::Failed(failure) => {
                        steps.push(PlannedStep::Failed { failure: *failure });
                    }
                }
            }
            Preflight {
                steps,
                failure: None,
            }
        }
        Err(error) => Preflight {
            steps: Vec::new(),
            failure: Some(error),
        },
    }
}

/// One host requirement in a doctor report.
#[derive(Clone, Debug)]
pub struct HostRequirement {
    /// The primitive or requirement.
    pub name: String,
    /// Whether it holds.
    pub ok: bool,
    /// What was found.
    pub detail: String,
    /// What the user can do when it does not hold.
    pub remedy: Option<String>,
}

/// What the read-only host check found for one step.
#[derive(Clone, Debug)]
pub struct HostReport {
    /// The step identity.
    pub identity: String,
    /// The installable the step names, when it has one.
    pub installable: Option<String>,
    /// The host requirements.
    pub requirements: Vec<HostRequirement>,
    /// The closure's path count, when it could be derived.
    pub closure_count: Option<usize>,
    /// Why the step cannot run here, when it cannot.
    pub failure: Option<ProvisioningFailure>,
}

/// Build the doctor's plan and its read-only host reports.
pub async fn preflight_host(
    config: &Config,
    project_slug: &str,
    backend: &str,
    support: &[ContributionSupport],
) -> (Preflight, Vec<HostReport>) {
    let plan = preflight(config, project_slug, backend, support);
    let store_view = config.store_view;
    let mut reports = Vec::new();
    for planned in &plan.steps {
        let PlannedStep::Resolved { step, refusal, .. } = planned else {
            continue;
        };
        if refusal.is_some() {
            continue;
        }
        let task_step = step.clone();
        let deadline = Instant::now() + HOST_PREPARE_BUDGET;
        let result = tokio::task::spawn_blocking(move || {
            let runner = SystemRunner::with_deadline(deadline);
            prepare::check_step(
                &task_step,
                &prepare::CheckContext {
                    store_view,
                    runner: &runner,
                },
            )
        })
        .await;

        let (requirements, installable, closure_count, failure) = match result {
            Ok(Ok(report)) => {
                let failure = if !report.requirements.ok() {
                    report
                        .requirements
                        .checks
                        .iter()
                        .find(|check| !check.ok)
                        .map(|check| {
                            ProvisioningFailure::new(
                                ProvisioningClass::Unavailable,
                                Some(backend.to_string()),
                                Some(step.identity.clone()),
                                Some(step.kind.clone()),
                                check.detail.clone(),
                                check
                                    .remedy
                                    .clone()
                                    .unwrap_or_else(|| "run litterbox doctor".to_string()),
                            )
                        })
                } else if let Some(Err(error)) = &report.closure {
                    Some(failure_of(backend, step, error.clone()))
                } else {
                    None
                };
                let requirements = report
                    .requirements
                    .checks
                    .iter()
                    .map(|check| HostRequirement {
                        name: check.name.to_string(),
                        ok: check.ok,
                        detail: check.detail.clone(),
                        remedy: check.remedy.clone(),
                    })
                    .collect();
                (
                    requirements,
                    report.installable,
                    report
                        .closure
                        .as_ref()
                        .and_then(|closure| closure.as_ref().ok())
                        .map(Vec::len),
                    failure,
                )
            }
            Ok(Err(error)) => (
                Vec::new(),
                None,
                None,
                Some(failure_of(backend, step, error)),
            ),
            Err(error) => (
                Vec::new(),
                None,
                None,
                Some(ProvisioningFailure::new(
                    ProvisioningClass::Unavailable,
                    Some(backend.to_string()),
                    Some(step.identity.clone()),
                    Some(step.kind.clone()),
                    format!("host check task failed: {error}"),
                    "retry the doctor",
                )),
            ),
        };

        reports.push(HostReport {
            identity: step.identity.clone(),
            installable,
            requirements,
            closure_count,
            failure,
        });
    }
    (plan, reports)
}
