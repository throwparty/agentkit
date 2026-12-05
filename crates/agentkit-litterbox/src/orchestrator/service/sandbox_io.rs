use futures_util::future::BoxFuture;

use crate::orchestrator::outcome::Performed;
use crate::sandbox::contract::{Error, Execution};

use super::Sandboxes;

/// The operations the file and command tools need, addressed by sandbox name.
///
/// This is the seam the MCP tools are written against: the orchestrator
/// implements it, and tests implement it without a repository or a daemon.
pub trait SandboxIo {
    /// Run a command.
    fn exec<'a>(
        &'a self,
        name: &'a str,
        command: &'a [String],
    ) -> BoxFuture<'a, Result<Performed<Execution>, Error>>;

    /// The program and leading arguments that evaluate a shell string in the
    /// sandbox.
    ///
    /// Callers ask for this rather than prefixing `sh -c` themselves: the
    /// backend is the only thing that knows what its sandbox can run.
    fn shell<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(async move {
            let _ = name;
            Ok(vec!["sh".to_string(), "-c".to_string()])
        })
    }

    /// Copy a host path into the sandbox.
    fn upload<'a>(
        &'a self,
        name: &'a str,
        source: &'a std::path::Path,
        destination: &'a str,
    ) -> BoxFuture<'a, Result<Performed<()>, Error>>;

    /// Copy a sandbox path out to the host.
    fn download<'a>(
        &'a self,
        name: &'a str,
        source: &'a str,
        destination: &'a std::path::Path,
    ) -> BoxFuture<'a, Result<Performed<()>, Error>>;

    /// The path the sandbox sees its workspace at.
    fn workspace<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFuture<'a, Result<String, Error>>;
}

impl SandboxIo for Sandboxes {
    fn exec<'a>(
        &'a self,
        name: &'a str,
        command: &'a [String],
    ) -> BoxFuture<'a, Result<Performed<Execution>, Error>> {
        Box::pin(Sandboxes::exec(self, name, command))
    }

    fn shell<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(Sandboxes::shell(self, name))
    }

    fn upload<'a>(
        &'a self,
        name: &'a str,
        source: &'a std::path::Path,
        destination: &'a str,
    ) -> BoxFuture<'a, Result<Performed<()>, Error>> {
        Box::pin(Sandboxes::upload(self, name, source, destination))
    }

    fn download<'a>(
        &'a self,
        name: &'a str,
        source: &'a str,
        destination: &'a std::path::Path,
    ) -> BoxFuture<'a, Result<Performed<()>, Error>> {
        Box::pin(Sandboxes::download(self, name, source, destination))
    }

    fn workspace<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFuture<'a, Result<String, Error>> {
        Box::pin(Sandboxes::workspace(self, name))
    }
}
