//! Bounded execution for Git commands that have no injectable runner.

use std::path::Path;
use std::time::Duration;

use crate::process::{CommandOutput, CommandRunner, SystemRunner};

const FACT_LIMIT: usize = 1024 * 1024;
const DIAGNOSTIC_LIMIT: usize = 4096;

/// Run Git with deadlines and bounded captures.
pub fn run(cwd: Option<&Path>, args: &[String]) -> Result<CommandOutput, String> {
    let output = SystemRunner::with_budgets(Duration::from_secs(30), Duration::from_secs(5 * 60))
        .run_captured("git", args, None, cwd, FACT_LIMIT, DIAGNOSTIC_LIMIT)?;
    if output.stdout_truncated {
        return Err(format!(
            "git stdout exceeded the {FACT_LIMIT}-byte fact limit; refusing to parse truncated output"
        ));
    }
    Ok(output)
}
