//! Error conversion shared by orchestration collaborators.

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
