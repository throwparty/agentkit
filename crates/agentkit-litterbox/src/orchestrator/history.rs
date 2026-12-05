use crate::orchestrator::outcome::SourceStatusKind;
use crate::vcs::HistoryStep;

/// The operator's view of one sandbox's history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryReport {
    /// The sandbox.
    pub sandbox: String,
    /// The steps, newest first.
    pub steps: Vec<HistoryStep>,
    /// `clean`, `diverged` or `resolving`.
    pub state: SourceStatusKind,
    /// The sandbox branch commit, when it is readable.
    pub sandbox_tip: Option<String>,
    /// The next command, when the sandbox needs one.
    pub next: Option<String>,
}

/// What restore did to the sandbox workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkspaceOutcome {
    /// The copied workspace was replaced with the target tree.
    Replaced,
    /// The VCS updated the bound workspace with the restored refs.
    UpdatedByVcs,
    /// Repair will materialise the restored revision later.
    Deferred,
}

impl WorkspaceOutcome {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Replaced => "replaced",
            Self::UpdatedByVcs => "updated-by-vcs",
            Self::Deferred => "deferred",
        }
    }

    pub(crate) fn from_token(token: &str) -> Option<Self> {
        match token {
            "replaced" => Some(Self::Replaced),
            "updated-by-vcs" => Some(Self::UpdatedByVcs),
            "deferred" => Some(Self::Deferred),
            _ => None,
        }
    }
}

/// The result of a restore.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct HistoryRestore {
    /// The sandbox.
    pub sandbox: String,
    /// The commit the operator selected.
    pub target: String,
    /// The commit the shared branch now points at.
    pub revision: String,
    /// Whether a new commit was created.
    pub created: bool,
    /// What happened to the sandbox workspace.
    pub workspace: WorkspaceOutcome,
}

/// What a restore may discard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RestoreFlags {
    /// Discard a held merge, unsaved work or a staging workspace.
    pub discard_work: bool,
    /// Discard an open resolution.
    pub discard_resolution: bool,
}

#[cfg(test)]
mod tests {
    use super::{HistoryRestore, WorkspaceOutcome};

    #[test]
    fn restore_workspace_outcomes_have_stable_json_tokens() {
        assert_eq!(
            serde_json::to_value([
                WorkspaceOutcome::Replaced,
                WorkspaceOutcome::UpdatedByVcs,
                WorkspaceOutcome::Deferred,
            ])
            .expect("serialise"),
            serde_json::json!(["replaced", "updated-by-vcs", "deferred"])
        );

        let restored = HistoryRestore {
            sandbox: "demo".to_string(),
            target: "target".to_string(),
            revision: "revision".to_string(),
            created: true,
            workspace: WorkspaceOutcome::UpdatedByVcs,
        };
        assert_eq!(
            serde_json::to_value(restored).expect("serialise"),
            serde_json::json!({
                "sandbox": "demo",
                "target": "target",
                "revision": "revision",
                "created": true,
                "workspace": "updated-by-vcs"
            })
        );
    }
}
