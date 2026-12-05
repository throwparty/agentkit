//! The jj backend.
//!
//! It shells out to the `jj` binary. The clone is a co-located jj repository
//! at `vcs/jj/<slug>`; each sandbox is one jj workspace. It imports `vcs` and
//! `vcs::git_common` and never `vcs::git`.

mod backend;
mod bookmarks;
mod clone;
mod config;
mod conflicts;
mod history;
mod materialise;
mod ops;
mod refs;
mod restore;
mod tree;
mod vcs;
mod workspaces;

#[cfg(test)]
mod tests;

pub use backend::JjVcs;
pub(crate) use backend::store_path;
pub use config::JjVcsConfig;
