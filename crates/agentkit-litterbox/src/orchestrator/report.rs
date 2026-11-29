use crate::metadata_store::StoredSandbox;
use crate::vcs::{Report, Revision};

/// The recorded source state, without inspecting the workspace.
pub(super) fn source_state(stored: &StoredSandbox) -> &'static str {
    if stored.resolution.is_some() {
        "resolving"
    } else if stored.merge.is_some() {
        "diverged"
    } else {
        "clean"
    }
}

/// Fill the status fields that belong to the record, not the VCS.
pub(super) fn finalize_report(mut report: Report, stored: &StoredSandbox) -> Report {
    let resolving = stored.resolution.is_some();
    report.state = if resolving {
        "resolving"
    } else if stored.merge.is_some() || !report.conflicts.is_empty() {
        "diverged"
    } else {
        "clean"
    }
    .to_string();
    report.ours = stored
        .resolution
        .as_ref()
        .map(|open| Revision::new(open.ours.clone()));
    report
}
