use std::ops::Deref;

use crate::metadata_store::StoredSandbox;
use crate::orchestrator::outcome::SourceStatusKind;
use crate::vcs::{Report as VcsReport, Revision};

/// A host-side divergence report with the facts owned by the sandbox record.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Report {
    /// The facts observed by the VCS backend.
    #[serde(flatten)]
    vcs: VcsReport,
    /// `clean`, `diverged` or `resolving`, from the stored record and conflicts.
    pub state: SourceStatusKind,
    /// The recorded sandbox revision when a resolution is open.
    pub ours: Option<Revision>,
}

impl Deref for Report {
    type Target = VcsReport;

    fn deref(&self) -> &Self::Target {
        &self.vcs
    }
}

/// Resolve the source state from the record and an optional VCS conflict observation.
///
/// `None` keeps the result record-only. A resolution takes precedence over a
/// held merge or observed conflict; either divergent condition precedes clean.
pub(super) fn source_state(stored: &StoredSandbox, conflicted: Option<bool>) -> SourceStatusKind {
    SourceStatusKind::from_facts(
        stored.resolution.is_some(),
        stored.merge.is_some() || stored.restore.is_some() || conflicted.unwrap_or(false),
    )
}

/// Add the status fields that belong to the record, not the VCS.
pub(super) fn finalize_report(report: VcsReport, stored: &StoredSandbox) -> Report {
    let state = source_state(stored, Some(!report.conflicts.is_empty()));
    let ours = stored
        .resolution
        .as_ref()
        .map(|open| Revision::new(open.ours.clone()));
    Report {
        vcs: report,
        state,
        ours,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::{finalize_report, source_state};
    use crate::metadata_store::{StoredMerge, StoredResolution, StoredSandbox};
    use crate::sandbox::contract::SandboxRecord;
    use crate::vcs::{Report as VcsReport, Revision};

    fn stored() -> StoredSandbox {
        StoredSandbox {
            sandbox: SandboxRecord {
                name: "demo".to_string(),
                backend: "test".to_string(),
                project_slug: "project".to_string(),
                data: toml::Value::Table(Default::default()),
            },
            branch_name: "litterbox/demo".to_string(),
            remote: false,
            binding: None,
            vcs: None,
            merge: None,
            resolution: None,
            restore: None,
        }
    }

    fn merge() -> StoredMerge {
        StoredMerge {
            base: "base".to_string(),
            ours: "ours".to_string(),
            theirs: "branch".to_string(),
        }
    }

    fn resolution() -> StoredResolution {
        StoredResolution {
            phase: crate::metadata_store::ResolutionPhase::Resolving,
            resolved: None,
            synced: "base".to_string(),
            ours: "ours".to_string(),
            conflict: "conflict".to_string(),
            theirs: "branch".to_string(),
        }
    }

    #[test]
    fn source_state_prefers_resolution_then_divergence_then_clean() {
        let mut stored = stored();
        for conflicted in [None, Some(false)] {
            assert_eq!(source_state(&stored, conflicted), "clean");
        }
        assert_eq!(source_state(&stored, Some(true)), "diverged");

        stored.merge = Some(merge());
        for conflicted in [None, Some(false), Some(true)] {
            assert_eq!(source_state(&stored, conflicted), "diverged");
        }

        stored.merge = None;
        assert_eq!(source_state(&stored, Some(true)), "diverged");
        assert_eq!(source_state(&stored, Some(false)), "clean");

        stored.merge = Some(merge());
        stored.resolution = Some(resolution());
        for conflicted in [None, Some(false), Some(true)] {
            assert_eq!(source_state(&stored, conflicted), "resolving");
        }
    }

    #[test]
    fn the_orchestrator_report_flattens_vcs_facts_and_adds_record_facts() {
        let mut stored = stored();
        stored.resolution = Some(resolution());
        let report = finalize_report(
            VcsReport {
                base: Revision::new("base"),
                branch: Revision::new("branch"),
                sandbox: None,
                conflicts: vec![PathBuf::from("src/lib.rs")],
                worktree: Some(PathBuf::from("/tmp/worktree")),
                reflog: Some("refs/litterbox/reflog/demo".to_string()),
                next: Some("recover the workspace".to_string()),
            },
            &stored,
        );

        assert_eq!(report.base.as_str(), "base");
        assert_eq!(
            serde_json::to_value(report).expect("serialize"),
            json!({
                "base": "base",
                "branch": "branch",
                "state": "resolving",
                "ours": "ours",
                "sandbox": null,
                "conflicts": ["src/lib.rs"],
                "worktree": "/tmp/worktree",
                "reflog": "refs/litterbox/reflog/demo",
                "next": "recover the workspace"
            })
        );
    }
}
