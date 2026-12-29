//! Where the diff under review comes from: the working tree, revisions, a commit,
//! a stash, two files, or a pull request. Loads it and says how to load it again.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Result};
use clap::Parser;

use crate::app::{review_text, ReloadFn, ReviewContext};
use crate::cli::{Cli, Command, DiffArgs};
use crate::config::ConfigOverrides;
use crate::forge::{PrRef, PullRequest};
use crate::live::DiffSource;
use crate::vcs::git::GitAdapter;
use crate::vcs::{DiffOptions, VcsAdapter};

/// A review that can be saved and found again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewTarget {
    /// What is reviewed. The same key means the same comments.
    pub key: String,
    /// The revu arguments that open it.
    pub args: Vec<String>,
    /// The diff leaves out some of the changes that share the key.
    pub partial: bool,
}

/// Which version of the files `git blame` has to read to match the diff's new
/// side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlameSide {
    WorkingTree,
    Commit(String),
}

/// A diff, ready to review.
pub struct Loaded {
    pub text: String,
    fetch: ReloadFn,
    source: DiffSource,
    pub context: ReviewContext,
}

impl Loaded {
    fn new(fetch: ReloadFn, source: DiffSource, context: ReviewContext) -> Result<Self> {
        Ok(Self {
            text: fetch()?,
            fetch,
            source,
            context,
        })
    }

    pub fn review(self, overrides: &ConfigOverrides) -> Result<()> {
        review_text(
            &self.text,
            overrides,
            Some(self.fetch),
            self.source,
            self.context,
        )
    }
}

/// What plain `revu` and `revu ask` review: every uncommitted change, else what
/// this branch adds to the default branch, else the last commit.
///
/// The branch is compared from the working tree, so edits made during the review
/// show up in it.
pub fn default_args() -> Result<Vec<String>> {
    let git = GitAdapter::new();
    git.repo_root()?;
    let owned = |args: &[&str]| args.iter().map(|arg| arg.to_string()).collect();
    let Some(head) = git.commit_id("HEAD") else {
        return Ok(owned(&["diff"]));
    };
    if git.has_changes()? {
        return Ok(owned(&["diff", "HEAD"]));
    }
    Ok(match git.branch_base() {
        Some(base) if base != head => owned(&["diff", &base]),
        _ => owned(&["show", &head]),
    })
}

/// Load what a `revu diff`, `revu show`, or `revu stash show` with these
/// arguments would.
pub fn load_args(args: &[String]) -> Result<Loaded> {
    let argv = std::iter::once("revu").chain(args.iter().map(String::as_str));
    match Cli::try_parse_from(argv)?.command {
        Some(Command::Diff { what, .. }) => load_diff(what),
        Some(Command::Show { reff, .. }) => load_show(reff),
        _ => bail!("cannot reopen `revu {}`", args.join(" ")),
    }
}

/// `revu diff <fileA> <fileB>` (two existing paths) diffs those files directly
/// and does not require a repository. Otherwise `targets` are revisions followed
/// by path filters, and `paths` (after `--`) are always path filters.
pub fn load_diff(what: DiffArgs) -> Result<Loaded> {
    let mut args = what.to_args();
    let DiffArgs {
        staged,
        exclude_untracked,
        pr,
        targets,
        paths,
    } = what;
    // A PR supersedes the working-tree arguments.
    if let Some(pr) = pr {
        return load_pr(pr);
    }
    let two_file = targets.len() == 2
        && paths.is_empty()
        && !staged
        && Path::new(&targets[0]).exists()
        && Path::new(&targets[1]).exists();
    if two_file {
        // Git tells the names of the files in two folders.
        let target = PathBuf::from(&targets[1]);
        let editor_target = Some(target).filter(|path| !path.is_dir());
        let fetch: ReloadFn =
            Arc::new(move || GitAdapter::new().diff_files(&targets[0], &targets[1]));
        // Outside a repository there is nothing else to review.
        let context = ReviewContext {
            editor_target,
            ..ReviewContext::default()
        };
        return Loaded::new(fetch, DiffSource::TwoFile, context);
    }

    let git = GitAdapter::new();
    let repo_root = git.repo_root()?;
    let (revs, mut filters) = split_targets(
        targets,
        |arg| Path::new(arg).exists(),
        |arg| git.is_revision(arg),
        |arg| git.is_known_path(arg),
    )?;
    filters.extend(paths);
    // Whether both sides are commits, so the diff can never change under us.
    let between_commits = revs.len() > 1 || revs.iter().any(|rev| rev.contains(".."));
    // Working-tree and staged diffs change as you edit/stage, so they auto-poll.
    let source = if between_commits {
        DiffSource::Fixed
    } else if staged {
        DiffSource::Staged
    } else {
        DiffSource::WorkingTree
    };
    // The index is not a revision that blame can read.
    let blame = if between_commits {
        let newest = revs.last().map_or("HEAD", |rev| rev.as_str());
        let newest = newest.rsplit("..").next().unwrap_or_default();
        let newest = if newest.is_empty() { "HEAD" } else { newest };
        Some(BlameSide::Commit(newest.to_string()))
    } else {
        (!staged).then_some(BlameSide::WorkingTree)
    };
    // Uncommitted changes are one review, whether staged, unstaged, or both.
    let worktree = revs.is_empty() || revs == ["HEAD"];
    let key = if worktree {
        "worktree".to_string()
    } else {
        format!("range {}", revs.join(" "))
    };
    let partial = revs.is_empty() || staged || exclude_untracked || !filters.is_empty();
    if args.is_empty() {
        args.push("diff".to_string());
    }
    let opts = DiffOptions {
        staged,
        revs,
        paths: filters,
        include_untracked: !exclude_untracked && !between_commits,
    };
    let fetch: ReloadFn = Arc::new(move || GitAdapter::new().diff(&opts));
    let context = ReviewContext {
        repo_root: Some(repo_root),
        blame,
        saved: Some(ReviewTarget { key, args, partial }),
        ..ReviewContext::default()
    };
    Loaded::new(fetch, source, context)
}

/// Review a pull or merge request by delegating the fetch to the user's `gh` or
/// `glab`: revu itself makes no network call.
pub fn load_pr(which: PrRef) -> Result<Loaded> {
    let which = which.simplified();
    let pr = PullRequest::new(&which)?;
    let fetched = pr.clone();
    let fetch: ReloadFn = Arc::new(move || fetched.fetch());
    let context = ReviewContext {
        // The files of another repository are not here.
        repo_root: matches!(which, PrRef::Number(_))
            .then(|| GitAdapter::new().repo_root().ok())
            .flatten(),
        saved: Some(ReviewTarget {
            key: format!("pr {which}"),
            args: vec!["diff".into(), "--pr".into(), which.to_string()],
            partial: false,
        }),
        pr: Some(pr),
        ..ReviewContext::default()
    };
    // Re-fetchable for `r`, but never auto-polled (it hits the network).
    Loaded::new(fetch, DiffSource::Fixed, context)
}

/// Review a commit, by default `HEAD`.
pub fn load_show(reff: Option<String>) -> Result<Loaded> {
    let git = GitAdapter::new();
    let repo_root = git.repo_root()?;
    let reff = reff.unwrap_or_else(|| "HEAD".to_string());
    // By commit, so the comments stay with it when `HEAD` moves on.
    let commit = git.commit_id(&reff);
    let saved = commit.clone().map(|commit| ReviewTarget {
        key: format!("show {commit}"),
        args: vec!["show".into(), commit],
        partial: false,
    });
    let fetch: ReloadFn = Arc::new(move || GitAdapter::new().revision_show(&reff));
    let context = ReviewContext {
        repo_root: Some(repo_root),
        blame: commit.map(BlameSide::Commit),
        saved,
        ..ReviewContext::default()
    };
    Loaded::new(fetch, DiffSource::Fixed, context)
}

/// Review a stash entry, by default the latest.
pub fn load_stash(reff: Option<String>) -> Result<Loaded> {
    let repo_root = GitAdapter::new().repo_root()?;
    let reff = reff.unwrap_or_else(|| "stash@{0}".to_string());
    let fetch: ReloadFn = Arc::new(move || GitAdapter::new().stash_show(&reff));
    let context = ReviewContext {
        repo_root: Some(repo_root),
        ..ReviewContext::default()
    };
    Loaded::new(fetch, DiffSource::Fixed, context)
}

/// `revu difftool <left> <right> [path]`: the diff between two file paths, as
/// invoked by `git difftool` (which passes the LOCAL and REMOTE temp files,
/// optionally the in-repo path). Does not require a repository.
pub fn load_difftool(left: String, right: String, path: Option<String>) -> Result<Loaded> {
    let right_target = PathBuf::from(&right);
    let fetch: ReloadFn = Arc::new(move || GitAdapter::new().diff_files(&left, &right));
    let repo_root = GitAdapter::new().repo_root().ok();
    let editor_target = path.map(PathBuf::from).map(|path| match &repo_root {
        Some(root) => root.join(path),
        None => path,
    });
    let context = ReviewContext {
        repo_root,
        editor_target: editor_target.or(Some(right_target)),
        ..ReviewContext::default()
    };
    // Re-fetchable for `r`; auto-poll is opt-in for an arbitrary file pair.
    Loaded::new(fetch, DiffSource::TwoFile, context)
}

/// Split `revu diff` arguments into leading revisions and trailing paths, as
/// `git diff` does. An existing path wins over a revision of the same name. An
/// argument that is neither is an error: silently filtering on it would show an
/// empty review for a mistyped branch.
fn split_targets(
    targets: Vec<String>,
    exists: impl Fn(&str) -> bool,
    is_revision: impl Fn(&str) -> bool,
    is_known_path: impl Fn(&str) -> bool,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut revs = Vec::new();
    let mut paths = Vec::new();
    for target in targets {
        if exists(&target) {
            paths.push(target);
        } else if paths.is_empty() && is_revision(&target) {
            revs.push(target);
        } else if is_known_path(&target) {
            paths.push(target);
        } else {
            bail!("`{target}` is not a revision or a path in this repository");
        }
    }
    Ok((revs, paths))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_targets_separates_revisions_from_paths() {
        let split = |args: &[&str]| {
            split_targets(
                args.iter().map(|arg| arg.to_string()).collect(),
                |arg| matches!(arg, "src" | "docs"),
                |arg| matches!(arg, "main" | "v1" | "main...HEAD" | "docs"),
                |arg| matches!(arg, "deleted.rs"),
            )
        };
        let owned = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();

        assert_eq!(split(&[]).unwrap(), (owned(&[]), owned(&[])));
        assert_eq!(
            split(&["main...HEAD"]).unwrap(),
            (owned(&["main...HEAD"]), owned(&[]))
        );
        assert_eq!(
            split(&["main", "v1", "src"]).unwrap(),
            (owned(&["main", "v1"]), owned(&["src"]))
        );
        // Both a directory and a branch: the path wins.
        assert_eq!(split(&["docs"]).unwrap(), (owned(&[]), owned(&["docs"])));
        assert_eq!(
            split(&["deleted.rs"]).unwrap(),
            (owned(&[]), owned(&["deleted.rs"]))
        );
        assert_eq!(
            split(&["mian"]).unwrap_err().to_string(),
            "`mian` is not a revision or a path in this repository"
        );
        // A revision cannot follow a path.
        assert_eq!(
            split(&["src", "main"]).unwrap_err().to_string(),
            "`main` is not a revision or a path in this repository"
        );
    }
}
