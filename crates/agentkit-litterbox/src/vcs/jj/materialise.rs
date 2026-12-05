//! Writing a revision or tree into a directory.

use std::path::Path;

use crate::vcs::Error;

use super::JjVcs;
use super::ops;

impl JjVcs {
    pub(super) fn archive(&self, spec: &str, into: &Path) -> Result<(), Error> {
        let args = vec![
            "archive".to_string(),
            "--format=tar".to_string(),
            spec.to_string(),
        ];
        let mut consume = move |stdout: &mut dyn std::io::Read| {
            crate::vcs::git_common::archive::unpack_reader(stdout, into)
                .map_err(|error| error.to_string())
        };
        let output = self
            .runner
            .run_stream("git", &args, None, Some(&self.root), 4096, &mut consume)
            .map_err(|message| Error::Backend {
                operation: "materialise".to_string(),
                message,
            })?;
        ops::checked("materialise", &output)
    }
}
