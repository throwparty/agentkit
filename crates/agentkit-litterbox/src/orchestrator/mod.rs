//! Pairing a branch with compute.
//!
//! `orchestrator/service.rs` is the only module that creates or deletes a
//! branch; a backend is handed a prepared workspace and never learns that a
//! branch exists.

pub mod bulk;
pub mod history;
pub mod lock;
pub mod machine;
pub mod outcome;
pub mod reconcile;
pub(crate) mod resolve;
pub mod service;
pub mod source;

pub use bulk::PauseSummary;
pub use history::{HistoryReport, HistoryRestore, RestoreFlags};
pub use outcome::{DeleteGuards, Deletion, InspectionReport, Performed, Recovery, StagedMerge};
pub use service::{
    HostReport, HostRequirement, Listing, PausedPolicy, PlannedStep, Preflight, RecordedSource,
    SandboxIo, Sandboxes, preflight, preflight_host, recorded_tool, recorded_tool_in,
    resolve_project_slug,
};
