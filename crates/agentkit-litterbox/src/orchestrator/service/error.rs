use crate::domain::SandboxError;
use crate::sandbox::contract::Error;
use crate::vcs::Error as VcsError;

/// Conversions from the pre-contract error types.
///
/// They live with the orchestrator rather than in the contract, so the contract
/// imports nothing internal.
impl From<SandboxError> for Error {
    fn from(error: SandboxError) -> Self {
        match &error {
            SandboxError::SandboxExists { name } => {
                return Self::Conflict { name: name.clone() };
            }
            SandboxError::WorkspaceExists { name, path } => {
                return Self::WorkspaceConflict {
                    name: name.clone(),
                    path: path.clone(),
                };
            }
            SandboxError::SandboxNotFound { name } => {
                return Self::NotFound { name: name.clone() };
            }
            SandboxError::Config(message) => {
                return Self::Misconfigured {
                    message: message.clone(),
                };
            }
            _ => {}
        }

        Self::Failed {
            message: error.to_string(),
            source: Some(Box::new(error)),
        }
    }
}

impl From<VcsError> for SandboxError {
    fn from(error: VcsError) -> Self {
        match error {
            VcsError::Exists { name } => SandboxError::SandboxExists { name },
            VcsError::WorkspaceExists { name, path } => {
                SandboxError::WorkspaceExists { name, path }
            }
            VcsError::NotFound { name } => SandboxError::SandboxNotFound { name },
            VcsError::Io(source) => SandboxError::Io(source),
            other => SandboxError::Vcs {
                message: other.to_string(),
            },
        }
    }
}
