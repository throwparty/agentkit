//! The MCP server for Litterbox sandboxes.
//!
//! `SandboxServer` is the composition root: it resolves a project, opens its
//! orchestrator and hands each tool to the module that implements it.

mod args;
mod docs;
mod error;
mod payload;
mod sandbox_tools;
mod server;
mod tool_error;
mod tools;

#[cfg(test)]
mod tests;

pub use server::{SandboxServer, generate_mcp_docs, run_stdio};
