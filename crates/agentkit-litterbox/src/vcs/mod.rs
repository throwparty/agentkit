//! The VCS contract.
//!
//! The orchestrator names this module and nothing below it. Revisions and trees
//! are opaque: a backend decides what they contain, and no backend type appears
//! in a signature here. Implementations live in [`crate::vcs::git`] and
//! [`crate::vcs::jj`].

mod capabilities;
mod config;
mod conflict;
mod contract;
mod error;
pub mod git;
pub mod git_common;
mod history;
pub mod jj;
mod reconcile;
mod types;

pub use capabilities::{Capabilities, ConflictModel, ExportSupport};
pub use conflict::{Conflict, ConflictSides, Merge};
pub use contract::Vcs;
pub use error::Error;
pub use history::{HistoryStep, Restored};
pub use reconcile::{Begun, Finished, Report, Staged};
pub use types::{BranchName, Prepared, Revision, TreeId, Workspace};

/// Whether `path` is one of Litterbox's VCS stores.
///
/// A remote that points at a store is ours: switching the selected tool leaves
/// it pointing at the other tool's store, and `remote` may repoint it. Any
/// other URL belongs to the user and is refused.
pub fn is_store_path(path: &std::path::Path) -> bool {
    let stores = agentkit_common::data_dir("litterbox").join("vcs");
    path.starts_with(stores)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[test]
    fn only_litterbox_stores_are_ours() {
        let stores = agentkit_common::data_dir("litterbox").join("vcs");
        assert!(super::is_store_path(
            &stores.join("git").join("project-1234")
        ));
        assert!(super::is_store_path(
            &stores.join("jj").join("project-1234")
        ));
        assert!(!super::is_store_path(Path::new("/tmp/elsewhere")));
        assert!(!super::is_store_path(
            &agentkit_common::data_dir("litterbox")
                .join("metadata")
                .join("project")
        ));
    }
}
