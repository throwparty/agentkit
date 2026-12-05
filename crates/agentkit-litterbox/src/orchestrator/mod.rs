//! Pairing a branch with compute.
//!
//! `orchestrator/service.rs` is the only module that creates or deletes a
//! branch; a backend is handed a prepared workspace and never learns that a
//! branch exists.

pub mod bulk;
pub(crate) mod error;
pub mod history;
pub mod lock;
pub mod machine;
pub mod outcome;
pub mod reconcile;
pub mod record;
pub mod report;
pub(crate) mod resolve;
mod restore;
pub mod service;
pub mod source;
mod staging;

pub use bulk::PauseSummary;
pub use history::{HistoryReport, HistoryRestore, RestoreFlags, WorkspaceOutcome};
pub use outcome::{DeleteGuards, Deletion, InspectionReport, Performed, Recovery, StagedMerge};
pub use report::Report;
pub use service::{
    HostReport, HostRequirement, Listing, PausedPolicy, PlannedStep, Preflight, RecordedSource,
    SandboxIo, Sandboxes, preflight, preflight_host, recorded_tool, recorded_tool_in,
    resolve_project_slug,
};
