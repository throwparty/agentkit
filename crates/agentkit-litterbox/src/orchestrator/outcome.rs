//! Outcomes the orchestrator returns so a surface can warn about a repair.

use std::path::PathBuf;

use crate::orchestrator::source::SourceState;
use crate::sandbox::contract::{Inspection, SandboxStatus};
use crate::vcs::{Conflict, Revision};

/// What a repair did, carried alongside the operation's own result.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Recovery {
    /// The sandbox that was repaired.
    pub sandbox: String,
    /// The state the repair started from.
    pub from: SandboxStatus,
    /// What the repair did.
    pub action: String,
    /// The branch the sandbox is paired with.
    pub branch: String,
    /// Where the workspace was materialised from: `sandbox` or `shared`.
    pub source: String,
    /// Why the shared branch was used, when the sandbox branch was absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
}

/// One conflicted path, as the model sees it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ConflictView {
    /// The path, relative to the workspace root.
    pub path: String,
    /// How many separate conflict regions the path holds.
    pub hunks: usize,
    /// How many content sides the conflict has.
    pub sides: usize,
    /// Whether the conflict has a common ancestor.
    pub base: bool,
}

impl From<&Conflict> for ConflictView {
    fn from(conflict: &Conflict) -> Self {
        Self {
            path: conflict.path.to_string_lossy().into_owned(),
            hunks: conflict.hunks,
            sides: conflict.sides,
            base: conflict.base,
        }
    }
}

/// The source-state vocabulary shared by runtime and stored-record views.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceStatusKind {
    Clean,
    Diverged,
    Resolving,
}

impl SourceStatusKind {
    pub fn from_facts(resolving: bool, diverged: bool) -> Self {
        if resolving {
            Self::Resolving
        } else if diverged {
            Self::Diverged
        } else {
            Self::Clean
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Diverged => "diverged",
            Self::Resolving => "resolving",
        }
    }
}

impl std::fmt::Display for SourceStatusKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl PartialEq<&str> for SourceStatusKind {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

/// The source state a status call reports.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SourceStatus {
    /// The revision both sides last agreed on.
    pub synced: String,
    /// The shared branch tip.
    pub branch: String,
    /// The sandbox branch tip, when it is addressable.
    ///
    /// This stays in the payload as `null` when absent: the MCP and CLI status
    /// shapes must agree for the same recovery case.
    pub sandbox: Option<String>,
    /// The recorded sandbox tip when a resolution began, when one is open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ours: Option<String>,
    /// `clean`, `diverged` or `resolving`.
    pub state: SourceStatusKind,
    /// Why the source state is not `clean`, when it is not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// What the user does next, when the sandbox revision is absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// Whether a resolution is open.
    pub resolution: bool,
    /// The conflicts the working copy or shared branch carries, with counts and no text.
    pub conflicts: Vec<ConflictView>,
}

/// The resolution an operation observed, when one is open.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ResolutionView {
    /// The revision both sides agreed on when resolution began.
    pub synced: String,
    /// The conflicted paths and their counts the working copy still carries.
    pub conflicts: Vec<ConflictView>,
    /// What the agent does next.
    pub next: String,
}

/// The model-facing workspace block appended to a single-sandbox tool result.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct WorkspaceBlock {
    /// `clean`, `diverged` or `resolving`.
    pub state: SourceStatusKind,
    /// Why the branch is held, when it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The revision both sides last agreed on.
    pub synced: String,
    /// The shared branch tip.
    pub branch: String,
    /// The sandbox branch tip, when it is addressable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    /// The conflicted paths and their counts, when there are any.
    pub conflicts: Vec<ConflictView>,
    /// The next step the user takes, when one is needed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// The resolution the operation observed, when one is open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<ResolutionView>,
    /// The sandbox tip adoption dropped, when it dropped one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped: Option<String>,
}

impl WorkspaceBlock {
    /// Build the common workspace view from a source status.
    ///
    /// Operation-specific resolution and adoption details are attached by the
    /// operation that observed them.
    pub fn from_status(status: SourceStatus) -> Self {
        let resolution = status.resolution.then(|| ResolutionView {
            synced: status.synced.clone(),
            conflicts: status.conflicts.clone(),
            next: "resolve the conflicts in the workspace, then finish or abandon".to_string(),
        });
        Self {
            state: status.state,
            reason: status.reason,
            synced: status.synced,
            branch: status.branch,
            sandbox: status.sandbox,
            conflicts: status.conflicts,
            next: status.next,
            resolution,
            dropped: None,
        }
    }
}

/// What one reconciliation plan achieved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reconciled {
    /// The state after the plan ran.
    pub(crate) state: SourceState,
    /// The sandbox tip adoption dropped, when it dropped one.
    pub(crate) dropped: Option<Revision>,
    /// The model-facing block for this operation.
    pub(crate) block: WorkspaceBlock,
}

/// One operation's result, plus the repair it performed on the way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Performed<T> {
    /// The operation's own result.
    pub value: T,
    /// The repair, when the operation had to recreate compute.
    pub recovery: Option<Recovery>,
    reconciliation: Option<Reconciled>,
    recording_error: Option<String>,
}

impl<T> Performed<T> {
    /// A result that did not repair anything.
    pub fn fresh(value: T) -> Self {
        Self {
            value,
            recovery: None,
            reconciliation: None,
            recording_error: None,
        }
    }

    /// A result that repaired the sandbox first.
    pub fn repaired(value: T, recovery: Recovery) -> Self {
        Self {
            value,
            recovery: Some(recovery),
            reconciliation: None,
            recording_error: None,
        }
    }

    /// Keep the result and attach a second recovery if this one has none.
    pub fn or_recovery(self, recovery: Option<Recovery>) -> Self {
        if self.recovery.is_some() {
            self
        } else {
            Self {
                value: self.value,
                recovery,
                reconciliation: self.reconciliation,
                recording_error: self.recording_error,
            }
        }
    }

    /// Keep the result and attach the reconciliation the operation performed.
    pub(crate) fn with_reconciliation(mut self, reconciled: Reconciled) -> Self {
        self.reconciliation = Some(reconciled);
        self
    }

    /// Keep the result and report separately why it could not be recorded.
    ///
    /// The operation itself succeeded; only the snapshot that should make it
    /// durable failed. Callers must not treat this as a failed operation.
    pub(crate) fn with_recording_error(mut self, error: String) -> Self {
        self.recording_error = Some(error);
        self
    }

    /// Why the operation's result could not be recorded, when it could not.
    pub fn recording_error(&self) -> Option<&str> {
        self.recording_error.as_deref()
    }

    /// Map the operation's value while preserving the recovery and the
    /// reconciliation the operation reported.
    pub(crate) fn map<U>(self, map: impl FnOnce(T) -> U) -> Performed<U> {
        Performed {
            value: map(self.value),
            recovery: self.recovery,
            reconciliation: self.reconciliation,
            recording_error: self.recording_error,
        }
    }

    /// The source state after the reconciliation, when one ran.
    pub fn state(&self) -> Option<&SourceState> {
        self.reconciliation.as_ref().map(|done| &done.state)
    }

    /// The workspace block the operation should report, when a plan ran.
    pub fn block(&self) -> Option<WorkspaceBlock> {
        self.reconciliation.as_ref().map(|done| done.block.clone())
    }

    /// The sandbox tip adoption dropped, when it dropped one.
    pub fn dropped(&self) -> Option<&Revision> {
        self.reconciliation
            .as_ref()
            .and_then(|done| done.dropped.as_ref())
    }
}

/// What enumeration could say about one record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InspectionReport {
    /// The backend was asked and answered.
    Inspected(Inspection),
    /// The backend could not be asked, or answered that the record cannot be
    /// addressed. The status is `Unknown` or `Error` and is never fabricated.
    Status {
        /// The sandbox name.
        name: String,
        /// The backend that could not answer.
        backend: String,
        /// The status-only report.
        status: SandboxStatus,
        /// Why there is no inspection.
        reason: String,
    },
}

impl InspectionReport {
    /// The sandbox name.
    pub fn name(&self) -> &str {
        match self {
            Self::Inspected(inspection) => &inspection.name,
            Self::Status { name, .. } => name,
        }
    }

    /// The status the report carries.
    pub fn status(&self) -> &SandboxStatus {
        match self {
            Self::Inspected(inspection) => &inspection.status,
            Self::Status { status, .. } => status,
        }
    }
}

/// What finishing a staged merge did.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub enum StagedMerge {
    /// The branch was fast-forwarded to the merge commit.
    Landed {
        /// The new branch tip.
        branch: String,
    },
    /// The user's checkout holds the branch, so the command to run is printed.
    Deferred {
        /// The command the user runs in their checkout.
        command: String,
    },
}

/// Which delete guards the caller has overridden.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeleteGuards {
    /// Permit deleting a sandbox whose compute is running.
    pub running: bool,
    /// Permit deleting a record whose compute cannot be determined.
    pub invalid: bool,
    /// Permit deleting work that may not be merged into the shared branch.
    pub unmerged: bool,
}

impl DeleteGuards {
    /// No guard overridden.
    pub const NONE: Self = Self {
        running: false,
        invalid: false,
        unmerged: false,
    };

    /// Every guard overridden.
    pub const ALL: Self = Self {
        running: true,
        invalid: true,
        unmerged: true,
    };
}

/// What a delete removed and what it could not stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deletion {
    /// The metadata file removed, when there was one.
    pub record_path: Option<PathBuf>,
    /// State paths the backend removed.
    pub state_paths: Vec<PathBuf>,
    /// The refs the delete removed: shared branch, sandbox branch, synced ref.
    pub branches: Vec<String>,
    /// Whether the backend knew it stopped the compute.
    pub compute_stopped: bool,
    /// The staging workspace removed, when there was one.
    pub staging: Option<PathBuf>,
    /// Guard flags passed for conditions that did not hold.
    pub unused: Vec<String>,
    /// Anything the caller should know, such as compute it could not identify.
    pub detail: Option<String>,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{ConflictView, SourceStatus, SourceStatusKind, WorkspaceBlock};
    use crate::vcs::Conflict;

    fn block(
        state: &str,
        reason: Option<&str>,
        conflicts: &[&str],
        next: Option<&str>,
    ) -> WorkspaceBlock {
        WorkspaceBlock {
            state: SourceStatusKind::from_facts(state == "resolving", state == "diverged"),
            reason: reason.map(str::to_string),
            synced: "s".to_string(),
            branch: "b".to_string(),
            sandbox: Some("x".to_string()),
            conflicts: conflicts
                .iter()
                .map(|path| ConflictView {
                    path: path.to_string(),
                    hunks: 1,
                    sides: 2,
                    base: true,
                })
                .collect(),
            next: next.map(str::to_string),
            resolution: None,
            dropped: None,
        }
    }

    #[test]
    fn a_conflict_view_preserves_the_vcs_conflict_details() {
        let conflict = Conflict {
            path: PathBuf::from("src/lib.rs"),
            hunks: 3,
            sides: 4,
            base: false,
        };

        assert_eq!(
            ConflictView::from(&conflict),
            ConflictView {
                path: "src/lib.rs".to_string(),
                hunks: 3,
                sides: 4,
                base: false,
            }
        );
    }

    #[test]
    fn a_status_block_preserves_the_complete_conflict_view() {
        let conflict = ConflictView {
            path: "src/lib.rs".to_string(),
            hunks: 3,
            sides: 2,
            base: false,
        };
        let status = SourceStatus {
            synced: "synced".to_string(),
            branch: "branch".to_string(),
            sandbox: Some("sandbox".to_string()),
            ours: None,
            state: SourceStatusKind::Diverged,
            reason: Some("shared branch is conflicted".to_string()),
            next: Some("resolve".to_string()),
            resolution: false,
            conflicts: vec![conflict.clone()],
        };

        let block = WorkspaceBlock::from_status(status);

        assert_eq!(block.conflicts, vec![conflict]);
        assert_eq!(
            serde_json::to_value(block).expect("serialise")["conflicts"],
            serde_json::json!([{
                "path": "src/lib.rs",
                "hunks": 3,
                "sides": 2,
                "base": false
            }])
        );
    }

    #[test]
    fn a_status_block_without_a_sandbox_omits_the_empty_revision() {
        let status = SourceStatus {
            synced: "synced".to_string(),
            branch: "branch".to_string(),
            sandbox: None,
            ours: Some("ours".to_string()),
            state: SourceStatusKind::Resolving,
            reason: None,
            next: Some("recover".to_string()),
            resolution: true,
            conflicts: Vec::new(),
        };

        let block = WorkspaceBlock::from_status(status);
        let json = serde_json::to_value(&block).expect("serialise");

        assert!(json.get("sandbox").is_none(), "{json}");
        assert_ne!(json["sandbox"], "");
        assert!(block.resolution.is_some());
        assert!(block.dropped.is_none());
    }

    #[test]
    fn a_source_status_without_a_sandbox_keeps_the_null_field() {
        let status = SourceStatus {
            synced: "s".to_string(),
            branch: "b".to_string(),
            sandbox: None,
            ours: None,
            state: SourceStatusKind::Resolving,
            reason: None,
            next: None,
            resolution: true,
            conflicts: Vec::new(),
        };

        let value = serde_json::to_value(&status).expect("json");
        assert_eq!(
            value["sandbox"],
            serde_json::Value::Null,
            "the field is present as null, not omitted"
        );
        assert_eq!(value["state"], "resolving");
    }

    #[test]
    fn a_diverged_block_carries_its_reason_and_conflicts() {
        let text = toml::to_string(&block(
            "diverged",
            Some("shared branch is conflicted"),
            &["src/lib.rs"],
            Some("resolve"),
        ))
        .expect("toml");
        assert!(text.contains("state = \"diverged\""), "{text}");
        assert!(text.contains("shared branch is conflicted"), "{text}");
        assert!(text.contains("src/lib.rs"), "{text}");
    }

    #[test]
    fn a_clean_block_omits_reason_and_next() {
        let text = toml::to_string(&block("clean", None, &[], None)).expect("toml");
        assert!(!text.contains("reason"), "{text}");
        assert!(!text.contains("next"), "{text}");
    }

    #[test]
    fn a_dropped_tip_is_carried_in_the_block() {
        let mut block = block("clean", None, &[], None);
        block.dropped = Some("abcd".to_string());
        let text = toml::to_string(&block).expect("toml");
        assert!(text.contains("dropped = \"abcd\""), "{text}");
    }
}
