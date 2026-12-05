//! Error conversion shared by orchestration collaborators.

use crate::metadata_store::StoredRestore;
use crate::sandbox::contract::Error;
use crate::vcs::Error as VcsError;

pub(crate) fn contract_error(error: VcsError) -> Error {
    match error {
        VcsError::Exists { name } => Error::Conflict { name },
        VcsError::WorkspaceExists { name, path } => Error::WorkspaceConflict { name, path },
        VcsError::NotFound { name } => Error::NotFound { name },
        VcsError::Unsupported {
            operation,
            backend,
            primitive,
            reason,
            remedy,
        } => Error::Unsupported {
            operation,
            backend,
            primitive,
            reason,
            remedy,
        },
        VcsError::Io(source) => Error::failed(source.to_string()),
        VcsError::Backend { message, .. } => Error::failed(message),
        VcsError::Raced => Error::failed("the branch moved during the operation".to_string()),
    }
}

/// Explain how to finish an interrupted restore before starting another.
pub(crate) fn pending_restore_error(name: &str, pending: &StoredRestore) -> Error {
    Error::Denied {
        operation: "restore".to_string(),
        reason: format!(
            "restore of '{name}' to {} is incomplete; rerun `litterbox restore {name} {}` to finish it before other sandbox work",
            pending.target, pending.requested
        ),
    }
}
