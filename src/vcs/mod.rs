//! Version-control access behind a neutral adapter trait.
//!
//! Only git is implemented today, but every review operation the UI needs is
//! expressed through [`VcsAdapter`] so that jj/sl adapters can be added later
//! without touching callers.

pub mod git;
mod uncover;

use std::path::{Path, PathBuf};

use anyhow::Result;

/// How a working-tree (or index) diff should be scoped.
#[derive(Debug, Clone, Default)]
pub struct DiffOptions {
    /// Diff the index against HEAD (staged changes) instead of the working tree.
    pub staged: bool,
    /// Revisions or one range to compare (`main`, `main...HEAD`, `v1 v2`). Empty
    /// compares the working tree (or index) as plain `git diff` does.
    pub revs: Vec<String>,
    /// Restrict the diff to these pathspecs. Empty means no path filter.
    pub paths: Vec<String>,
    /// Include untracked files in the working-tree diff. Ignored when `staged`.
    pub include_untracked: bool,
}

/// Neutral review operations the UI depends on, independent of the underlying
/// version-control system.
pub trait VcsAdapter {
    /// Absolute path to the repository root. Errors if the working directory is
    /// not inside a repository.
    fn repo_root(&self) -> Result<PathBuf>;

    /// The unified diff selected by `opts`, with the VCS's colors: they tell which
    /// lines moved. [`crate::diff::parse_unified_diff_colored`] reads and strips them.
    fn diff(&self, opts: &DiffOptions) -> Result<String>;

    /// The unified diff between two arbitrary files, which need not be inside a
    /// repository.
    fn diff_files(&self, left: &str, right: &str) -> Result<String>;

    /// The colored diff for a single revision (e.g. `HEAD`, a commit SHA), as
    /// the VCS would print it for `show`.
    fn revision_show(&self, reff: &str) -> Result<String>;

    /// The colored diff for a stash entry (e.g. `stash@{0}`).
    fn stash_show(&self, reff: &str) -> Result<String>;

    /// `git blame --porcelain` for `path`, optionally at revision `reff` (the
    /// new side of the diff). `None` blames the working-tree file. The caller
    /// parses the porcelain with [`crate::blame::parse_blame`].
    fn blame(&self, reff: Option<&str>, path: &Path) -> Result<String>;
}
