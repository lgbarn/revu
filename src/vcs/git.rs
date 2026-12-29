//! Git implementation of the `VcsAdapter` trait: builds and runs `git`
//! subprocesses (always via argument vectors, never a shell string) to produce
//! the diff text that the rest of revu parses and renders.

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::process::{Command, Output};

use anyhow::{anyhow, bail, Context, Result};

use super::{DiffOptions, VcsAdapter};

/// Talks to git by shelling out via argument vectors. There is no shell
/// interpolation anywhere: every argument is passed as a discrete vector
/// element, so no input can be interpreted as a shell command.
pub struct GitAdapter {
    program: String,
    /// Working directory to run git in. `None` uses the process CWD; tests set
    /// it to a fixture repo via `GitAdapter::in_dir` (test-only).
    cwd: Option<PathBuf>,
}

/// Start the argument list for a git command whose patch output revu parses.
///
/// The output format is pinned here because the user's own git config can
/// change it: an external diff tool replaces the patch entirely, and
/// `diff.noprefix` / `diff.mnemonicPrefix` / `diff.relative` alter the paths.
///
/// - `color.ui=always` and `--color-moved=zebra` mark moved blocks with fixed
///   colors, which `parse_unified_diff_colored` reads and strips.
/// - `--unified=100000` loads the whole file as context. The renderer folds
///   long unchanged runs, so the view stays small (see src/fold.rs).
fn patch_args(command: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    for setting in [
        "color.ui=always",
        "core.quotepath=true",
        "color.diff.old=red",
        "color.diff.new=green",
        "color.diff.oldMoved=magenta",
        "color.diff.newMoved=cyan",
        "color.diff.oldMovedAlternative=yellow",
        "color.diff.newMovedAlternative=blue",
    ] {
        args.extend(["-c".to_string(), setting.to_string()]);
    }
    args.extend(command.iter().map(|arg| arg.to_string()));
    args.extend(
        [
            "--no-ext-diff",
            "--full-index",
            "--no-relative",
            "--submodule=short",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--color-moved=zebra",
            "--unified=100000",
        ]
        .map(str::to_string),
    );
    args
}

#[cfg(unix)]
fn null_device() -> &'static str {
    "/dev/null"
}

fn pathbuf_from_git_line(mut bytes: Vec<u8>) -> Result<PathBuf> {
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(PathBuf::from(OsString::from_vec(bytes)))
    }
    #[cfg(not(unix))]
    {
        Ok(PathBuf::from(
            String::from_utf8(bytes).context("git printed non-UTF-8 path")?,
        ))
    }
}

#[cfg(windows)]
fn null_device() -> &'static str {
    "NUL"
}

impl GitAdapter {
    pub fn new() -> Self {
        Self {
            program: "git".to_string(),
            cwd: None,
        }
    }

    /// Run git from an explicit directory. Repository-rooted callers use this
    /// to keep model paths, blame paths, and synthesized untracked diffs in the
    /// same root-relative namespace.
    pub(crate) fn at(dir: impl Into<PathBuf>) -> Self {
        Self {
            program: "git".to_string(),
            cwd: Some(dir.into()),
        }
    }

    #[cfg(test)]
    fn in_dir(dir: impl Into<PathBuf>) -> Self {
        Self::at(dir)
    }

    fn run(&self, args: &[&str]) -> Result<Output> {
        let mut cmd = self.command();
        cmd.args(args);
        cmd.output()
            .with_context(|| format!("failed to execute `{}` (is git installed?)", self.program))
    }

    /// A git command in this adapter's directory. `GIT_OPTIONAL_LOCKS=0` stops
    /// the live poll from taking the index lock, which would make a `git add`
    /// or `git commit` in another terminal fail at random.
    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.env("GIT_OPTIONAL_LOCKS", "0");
        if let Some(cwd) = &self.cwd {
            cmd.current_dir(cwd);
        }
        cmd
    }

    /// Whether `arg` names a commit, or a `A..B` / `A...B` range of them (an
    /// omitted side means `HEAD`, as in git).
    pub fn is_revision(&self, arg: &str) -> bool {
        let sides = match arg.split_once("...").or_else(|| arg.split_once("..")) {
            Some((a, b)) => vec![a, b],
            None => vec![arg],
        };
        if sides.iter().all(|side| side.is_empty()) {
            return false;
        }
        sides.iter().all(|side| {
            let side = if side.is_empty() { "HEAD" } else { side };
            let commit = format!("{side}^{{commit}}");
            self.run(&["rev-parse", "--verify", "-q", "--end-of-options", &commit])
                .is_ok_and(|out| out.status.success())
        })
    }

    /// The first line git prints for `args`, when it succeeds and prints one.
    fn line(&self, args: &[&str]) -> Option<String> {
        let out = self.run(args).ok().filter(|out| out.status.success())?;
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines().next().map(str::to_string)
    }

    /// The full id of the commit that `rev` names.
    pub fn commit_id(&self, rev: &str) -> Option<String> {
        let commit = format!("{rev}^{{commit}}");
        self.line(&["rev-parse", "--verify", "-q", "--end-of-options", &commit])
    }

    /// The file at `path` (from the root) in a commit, if this repository has it.
    pub fn file_at(&self, commit: &str, path: &str) -> Option<String> {
        if commit.is_empty() || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let out = self.run(&["cat-file", "blob", &format!("{commit}:{path}")]);
        let out = out.ok().filter(|out| out.status.success())?;
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Where this worktree's private files go.
    pub fn git_dir(&self) -> Result<PathBuf> {
        self.repo_root()?;
        let out = self.run(&["rev-parse", "--absolute-git-dir"])?;
        if !out.status.success() {
            return Err(anyhow!("git did not say where its directory is"));
        }
        pathbuf_from_git_line(out.stdout)
    }

    /// Whether anything is uncommitted: staged, unstaged, or untracked.
    pub fn has_changes(&self) -> Result<bool> {
        let out = self.run(&["status", "--porcelain"])?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(anyhow!("git status failed: {}", stderr.trim()));
        }
        Ok(!out.stdout.is_empty())
    }

    /// The changes between two commits or trees, given by id.
    fn diff_commits(&self, old: &str, new: &str) -> Result<String> {
        let mut args = patch_args(&["diff"]);
        args.extend([old, new, "--"].map(str::to_string));
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = self.run(&refs)?;
        if !out.status.success() {
            bail!(
                "git diff failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// The URL of the remote that this branch uses, else of `origin`, else of the
    /// first one.
    pub fn remote_url(&self) -> Option<String> {
        let branch = self.line(&["symbolic-ref", "-q", "--short", "HEAD"]);
        let used = branch
            .and_then(|branch| self.line(&["config", &format!("branch.{branch}.remote")]))
            // `.` is this repository itself.
            .filter(|remote| remote != ".");
        let url = |remote: String| self.line(&["remote", "get-url", "--", &remote]);
        used.and_then(url)
            .or_else(|| url("origin".to_string()))
            .or_else(|| self.line(&["remote"]).and_then(url))
    }

    /// The commit where `HEAD` left the default branch: the remote's, else a
    /// local `main` or `master`.
    pub fn branch_base(&self) -> Option<String> {
        let remote = self.line(&["symbolic-ref", "-q", "refs/remotes/origin/HEAD"]);
        let usual = [
            "refs/remotes/origin/main",
            "refs/remotes/origin/master",
            "refs/heads/main",
            "refs/heads/master",
        ];
        let mut candidates = remote.into_iter().chain(usual.map(str::to_string));
        let default = candidates.find(|name| self.commit_id(name).is_some())?;
        self.line(&["merge-base", "HEAD", &default])
    }

    /// Whether git knows a path matching `arg`, including an untracked file that
    /// is not ignored, and a tracked file that was deleted from the working tree
    /// or from the index.
    pub fn is_known_path(&self, arg: &str) -> bool {
        let lists: [&[&str]; 2] = [
            &[
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "--",
                arg,
            ],
            &["diff", "--cached", "--name-only", "--", arg],
        ];
        lists.iter().any(|args| {
            self.run(args)
                .is_ok_and(|out| out.status.success() && !out.stdout.is_empty())
        })
    }
}

impl Default for GitAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl VcsAdapter for GitAdapter {
    fn repo_root(&self) -> Result<PathBuf> {
        let out = self.run(&["rev-parse", "--show-toplevel"])?;
        if !out.status.success() {
            return Err(anyhow!(
                "not a git repository (run revu inside a git working tree)"
            ));
        }
        pathbuf_from_git_line(out.stdout)
    }

    fn diff(&self, opts: &DiffOptions) -> Result<String> {
        let mut args = patch_args(&["diff"]);
        if opts.staged {
            args.push("--staged".into());
        }
        args.extend(opts.revs.iter().cloned());
        if !opts.paths.is_empty() {
            args.push("--".into());
            args.extend(opts.paths.iter().cloned());
        }
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = self.run(&arg_refs)?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(anyhow!("git diff failed: {}", stderr.trim()));
        }
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();

        // Untracked files never appear in `git diff`; synthesize a diff for each
        // by comparing against /dev/null. Staged-only reviews skip this.
        if opts.include_untracked && !opts.staged {
            let root = self.repo_root()?;
            let rooted = GitAdapter::at(&root);
            let untracked = if opts.paths.is_empty() {
                rooted.untracked_files(&opts.paths)?
            } else {
                self.untracked_files(&opts.paths)?
            };
            for path in untracked {
                text.push_str(&rooted.no_index_diff(OsStr::new(null_device()), &path)?);
            }
        }
        Ok(text)
    }

    fn diff_files(&self, left: &str, right: &str) -> Result<String> {
        self.no_index_diff(OsStr::new(left), OsStr::new(right))
    }

    fn revision_show(&self, reff: &str) -> Result<String> {
        // `--end-of-options` stops a ref that begins with `-` from being parsed
        // as a flag, while still treating it as a revision (unlike `--`, which
        // would force pathspec interpretation).
        let mut args = patch_args(&["show"]);
        args.extend(["--end-of-options".to_string(), reff.to_string()]);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = self.run(&refs)?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(anyhow!("git show failed: {}", stderr.trim()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn stash_show(&self, reff: &str) -> Result<String> {
        let metadata = self.run(&["show", "-s", "--format=fuller", "--end-of-options", reff])?;
        if !metadata.status.success() {
            let stderr = String::from_utf8_lossy(&metadata.stderr);
            return Err(anyhow!("git stash show failed: {}", stderr.trim()));
        }

        // Not `git stash show`: git 2.55 prints freed memory where the path
        // prefixes belong. A stash is a commit on top of the one it started from.
        let commit = |suffix: &str| self.commit_id(&format!("{reff}{suffix}"));
        let (Some(base), Some(_index), Some(stash)) = (commit("^1"), commit("^2"), commit(""))
        else {
            bail!("`{reff}` is not a stash");
        };
        let mut patch = self.diff_commits(&base, &stash)?;
        let setting = ["config", "--type=bool", "stash.showIncludeUntracked"];
        if self.line(&setting).as_deref() == Some("true") {
            let empty = self.line(&["hash-object", "-t", "tree", null_device()]);
            if let (Some(untracked), Some(empty)) = (commit("^3"), empty) {
                patch.push_str(&self.diff_commits(&empty, &untracked)?);
            }
        }
        let mut text = String::from_utf8_lossy(&metadata.stdout).into_owned();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push('\n');
        text.push_str(&patch);
        Ok(text)
    }

    fn blame(&self, reff: Option<&str>, path: &std::path::Path) -> Result<String> {
        // `--porcelain` is the stable, parse-friendly format; the caller feeds
        // it to `blame::parse_blame`. `<reff>` (when given) blames the file at
        // that revision so the line numbers match the diff's new side; without
        // it, the working-tree file is blamed. `--` separates the pathspec so a
        // path beginning with `-` is never read as a flag.
        let resolved_ref;
        let mut command = self.command();
        if let Some(r) = reff {
            let verify = format!("{r}^{{commit}}");
            let out = self.run(&["rev-parse", "--verify", "--end-of-options", &verify])?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Err(anyhow!("invalid blame revision {r:?}: {}", stderr.trim()));
            }
            resolved_ref = String::from_utf8(out.stdout)
                .context("git printed a non-UTF-8 object id")?
                .trim()
                .to_string();
            command.args(["blame", "--porcelain", &resolved_ref, "--"]);
        } else {
            command.args(["blame", "--porcelain", "--"]);
        }
        command.arg(path);
        let out = command
            .output()
            .with_context(|| format!("failed to execute `{}` (is git installed?)", self.program))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(anyhow!("git blame failed: {}", stderr.trim()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

impl GitAdapter {
    /// List untracked, non-ignored files, optionally scoped by `paths`. Uses
    /// `-z` (NUL-separated) so paths with spaces/newlines survive intact.
    fn untracked_files(&self, paths: &[String]) -> Result<Vec<OsString>> {
        let mut args: Vec<String> = vec![
            "ls-files".into(),
            "--others".into(),
            "--exclude-standard".into(),
            "--full-name".into(),
            "-z".into(),
        ];
        if !paths.is_empty() {
            args.push("--".into());
            args.extend(paths.iter().cloned());
        }
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = self.run(&arg_refs)?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(anyhow!("git ls-files failed: {}", stderr.trim()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            Ok(out
                .stdout
                .split(|byte| *byte == 0)
                .filter(|path| !path.is_empty())
                .map(|path| OsString::from_vec(path.to_vec()))
                .collect())
        }
        #[cfg(not(unix))]
        {
            Ok(String::from_utf8_lossy(&out.stdout)
                .split('\0')
                .filter(|path| !path.is_empty())
                .map(OsString::from)
                .collect())
        }
    }

    /// Diff two paths with `--no-index`. git exits 1 (not 0) when the files
    /// differ, which is the normal, expected case here, so only a status > 1 or
    /// a spawn failure is treated as an error.
    fn no_index_diff(&self, left: &OsStr, right: &OsStr) -> Result<String> {
        let mut command = self.command();
        command
            .args([
                "-c",
                "color.ui=never",
                "-c",
                "core.quotepath=true",
                "diff",
                "--no-index",
                "--no-ext-diff",
                "--full-index",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--unified=100000",
                "--",
            ])
            .arg(left)
            .arg(right);
        let out = command
            .output()
            .with_context(|| format!("failed to execute `{}` (is git installed?)", self.program))?;
        let code = out.status.code();
        if !out.status.success() && code != Some(1) {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(anyhow!("git diff --no-index failed: {}", stderr.trim()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

// These tests shell out to real git and synthesize untracked diffs against
// `/dev/null`, so they only run on unix.
#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    use tempfile::tempdir;

    use super::*;

    /// Run a git command in `dir`, asserting it succeeds (fixture setup).
    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("failed to spawn git");
        assert!(status.success(), "git {args:?} failed in {dir:?}");
    }

    /// A repo with: a committed file modified but unstaged, a new staged file,
    /// and an untracked file.
    fn fixture_repo() -> tempfile::TempDir {
        let dir = tempdir().expect("tempdir");
        let p = dir.path();
        git(p, &["init", "-q"]);
        git(p, &["config", "user.email", "test@example.com"]);
        git(p, &["config", "user.name", "Test"]);

        fs::write(p.join("committed.txt"), "original\n").unwrap();
        git(p, &["add", "committed.txt"]);
        git(p, &["commit", "-q", "-m", "initial"]);

        // Unstaged modification to the committed file.
        fs::write(p.join("committed.txt"), "original\nUNSTAGED_LINE\n").unwrap();

        // A brand-new file added to the index (staged-only).
        fs::write(p.join("staged.txt"), "STAGED_LINE\n").unwrap();
        git(p, &["add", "staged.txt"]);

        // An untracked file (never added).
        fs::write(p.join("untracked.txt"), "UNTRACKED_LINE\n").unwrap();

        dir
    }

    #[test]
    fn repo_root_line_preserves_spaces_and_native_bytes() {
        assert_eq!(
            pathbuf_from_git_line(b" /tmp/repo with spaces \n".to_vec()).unwrap(),
            PathBuf::from(" /tmp/repo with spaces ")
        );
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let path = pathbuf_from_git_line(b"/tmp/repo-\xff\n".to_vec()).unwrap();
            assert_eq!(path.as_os_str().as_bytes(), b"/tmp/repo-\xff");
        }
    }

    #[test]
    fn diff_default_includes_unstaged_and_untracked() {
        let dir = fixture_repo();
        let adapter = GitAdapter::in_dir(dir.path());
        let out = adapter
            .diff(&DiffOptions {
                revs: vec![],
                staged: false,
                paths: vec![],
                include_untracked: true,
            })
            .unwrap();
        assert!(
            out.contains("committed.txt"),
            "missing committed.txt: {out}"
        );
        assert!(
            out.contains("UNSTAGED_LINE"),
            "missing unstaged change: {out}"
        );
        assert!(
            out.contains("untracked.txt"),
            "missing untracked file: {out}"
        );
        assert!(
            out.contains("UNTRACKED_LINE"),
            "missing untracked content: {out}"
        );
    }

    #[test]
    fn diff_staged_shows_staged_not_unstaged() {
        let dir = fixture_repo();
        let adapter = GitAdapter::in_dir(dir.path());
        let out = adapter
            .diff(&DiffOptions {
                revs: vec![],
                staged: true,
                paths: vec![],
                include_untracked: true,
            })
            .unwrap();
        assert!(out.contains("staged.txt"), "missing staged file: {out}");
        assert!(out.contains("STAGED_LINE"), "missing staged content: {out}");
        // Unstaged-only change and untracked files must not leak into --staged.
        assert!(
            !out.contains("UNSTAGED_LINE"),
            "staged diff leaked unstaged: {out}"
        );
        assert!(
            !out.contains("UNTRACKED_LINE"),
            "staged diff leaked untracked: {out}"
        );
    }

    #[test]
    fn diff_exclude_untracked_omits_untracked() {
        let dir = fixture_repo();
        let adapter = GitAdapter::in_dir(dir.path());
        let out = adapter
            .diff(&DiffOptions {
                revs: vec![],
                staged: false,
                paths: vec![],
                include_untracked: false,
            })
            .unwrap();
        assert!(
            out.contains("UNSTAGED_LINE"),
            "missing unstaged change: {out}"
        );
        assert!(
            !out.contains("untracked.txt"),
            "untracked not excluded: {out}"
        );
    }

    #[test]
    fn diff_paths_scopes_to_pathspec() {
        let dir = fixture_repo();
        let adapter = GitAdapter::in_dir(dir.path());
        let out = adapter
            .diff(&DiffOptions {
                revs: vec![],
                staged: false,
                paths: vec!["committed.txt".to_string()],
                include_untracked: true,
            })
            .unwrap();
        assert!(out.contains("committed.txt"), "missing scoped file: {out}");
        assert!(
            out.contains("UNSTAGED_LINE"),
            "missing scoped change: {out}"
        );
        // The untracked file is outside the pathspec, so it must be excluded.
        assert!(
            !out.contains("untracked.txt"),
            "pathspec did not scope: {out}"
        );
    }

    #[test]
    fn diff_from_nested_dir_includes_root_relative_untracked_files() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        git(root, &["init", "-q"]);
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(root.join("other")).unwrap();
        fs::write(root.join("root.txt"), "root\n").unwrap();
        fs::write(root.join("sub/in.txt"), "in\n").unwrap();
        fs::write(root.join("other/out.txt"), "out\n").unwrap();

        let adapter = GitAdapter::in_dir(root.join("sub"));
        let out = adapter
            .diff(&DiffOptions {
                revs: vec![],
                staged: false,
                paths: Vec::new(),
                include_untracked: true,
            })
            .unwrap();
        for path in ["root.txt", "sub/in.txt", "other/out.txt"] {
            assert!(out.contains(path), "missing {path}: {out}");
        }

        let scoped = adapter
            .diff(&DiffOptions {
                revs: vec![],
                staged: false,
                paths: vec!["in.txt".to_string()],
                include_untracked: true,
            })
            .unwrap();
        assert!(
            scoped.contains("sub/in.txt"),
            "wrong scoped identity: {scoped}"
        );
        assert!(!scoped.contains("root.txt"));
    }

    #[test]
    fn diff_colored_marks_moved_block_via_real_git() {
        use crate::diff::parse_unified_diff_colored;

        let dir = tempdir().expect("tempdir");
        let p = dir.path();
        git(p, &["init", "-q"]);
        git(p, &["config", "user.email", "test@example.com"]);
        git(p, &["config", "user.name", "Test"]);

        // A header, an 8-line distinctive block, then a footer. Relocating the
        // footer above the block is a move git's `--color-moved=zebra` flags.
        let mut original = String::from("header line one\nheader line two\n");
        for i in 1..=8 {
            original.push_str(&format!("the moved content number {i} here\n"));
        }
        original.push_str("footer line one\nfooter line two\n");
        fs::write(p.join("f.txt"), &original).unwrap();
        git(p, &["add", "f.txt"]);
        git(p, &["commit", "-q", "-m", "init"]);

        let mut moved = String::from("header line one\nheader line two\n");
        moved.push_str("footer line one\nfooter line two\n");
        for i in 1..=8 {
            moved.push_str(&format!("the moved content number {i} here\n"));
        }
        fs::write(p.join("f.txt"), &moved).unwrap();

        let adapter = GitAdapter::in_dir(p);
        let text = adapter
            .diff(&DiffOptions {
                revs: vec![],
                staged: false,
                paths: vec![],
                include_untracked: false,
            })
            .unwrap();
        let model = parse_unified_diff_colored(&text);

        // At least one added/removed line is flagged as moved, and the genuine
        // (non-moved) context lines are not.
        let moved_count = model
            .files
            .iter()
            .flat_map(|f| f.hunks.iter())
            .flat_map(|h| h.lines.iter())
            .filter(|dl| dl.moved)
            .count();
        assert!(
            moved_count > 0,
            "expected git --color-moved to flag a moved line; diff was:\n{text}"
        );
    }

    #[test]
    fn custom_normal_git_color_does_not_mark_ordinary_add_as_moved() {
        use crate::diff::parse_unified_diff_colored;

        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "test@example.com"]);
        git(root, &["config", "user.name", "Test"]);
        git(root, &["config", "color.diff.new", "cyan"]);
        fs::write(root.join("f.txt"), "base\n").unwrap();
        git(root, &["add", "f.txt"]);
        git(root, &["commit", "-q", "-m", "init"]);
        fs::write(root.join("f.txt"), "base\nordinary\n").unwrap();

        let text = GitAdapter::in_dir(root)
            .diff(&DiffOptions {
                revs: vec![],
                staged: false,
                paths: Vec::new(),
                include_untracked: false,
            })
            .unwrap();
        let model = parse_unified_diff_colored(&text);
        let added = model.files[0].hunks[0]
            .lines
            .iter()
            .find(|line| line.kind == crate::diff::LineKind::Add)
            .expect("added line");
        assert!(!added.moved, "ordinary add inherited user's cyan color");
    }

    #[test]
    fn diff_files_compares_arbitrary_files() {
        let dir = tempdir().expect("tempdir");
        let left = dir.path().join("left.txt");
        let right = dir.path().join("right.txt");
        fs::write(&left, "hello\n").unwrap();
        fs::write(&right, "world\n").unwrap();

        // No repo here; diff_files must not require one.
        let adapter = GitAdapter::new();
        let out = adapter
            .diff_files(left.to_str().unwrap(), right.to_str().unwrap())
            .unwrap();
        assert!(out.contains("-hello"), "missing removed line: {out}");
        assert!(out.contains("+world"), "missing added line: {out}");
    }

    #[test]
    fn revision_show_renders_head_commit() {
        let dir = tempdir().expect("tempdir");
        let p = dir.path();
        git(p, &["init", "-q"]);
        git(p, &["config", "user.email", "test@example.com"]);
        git(p, &["config", "user.name", "Test"]);

        fs::write(p.join("shown.txt"), "SHOWN_LINE\n").unwrap();
        git(p, &["add", "shown.txt"]);
        git(p, &["commit", "-q", "-m", "add shown"]);

        let adapter = GitAdapter::in_dir(p);
        let out = adapter.revision_show("HEAD").unwrap();
        assert!(out.contains("shown.txt"), "missing committed file: {out}");
        assert!(out.contains("SHOWN_LINE"), "missing added line: {out}");
    }

    #[test]
    fn revision_show_bad_ref_errors() {
        let dir = tempdir().expect("tempdir");
        let p = dir.path();
        git(p, &["init", "-q"]);
        git(p, &["config", "user.email", "test@example.com"]);
        git(p, &["config", "user.name", "Test"]);
        fs::write(p.join("f.txt"), "x\n").unwrap();
        git(p, &["add", "f.txt"]);
        git(p, &["commit", "-q", "-m", "init"]);

        let adapter = GitAdapter::in_dir(p);
        assert!(adapter.revision_show("does-not-exist-ref").is_err());
    }

    #[test]
    fn stash_show_keeps_whole_paths_and_untracked_files_if_configured() {
        let dir = fixture_repo();
        let p = dir.path();
        fs::create_dir(p.join("a")).unwrap();
        fs::write(p.join("a/f.txt"), "one\n").unwrap();
        git(p, &["add", "."]);
        git(p, &["commit", "-qm", "add a/f.txt"]);
        fs::write(p.join("a/f.txt"), "two\n").unwrap();
        fs::write(p.join("loose.txt"), "loose\n").unwrap();
        git(p, &["stash", "-q", "--include-untracked"]);

        let adapter = GitAdapter::in_dir(p);
        let paths = || {
            let text = adapter.stash_show("stash@{0}").unwrap();
            let files = crate::diff::parse_unified_diff_colored(&text).files;
            files.into_iter().map(|file| file.path).collect::<Vec<_>>()
        };
        assert_eq!(paths(), ["a/f.txt"]);
        git(p, &["config", "stash.showIncludeUntracked", "true"]);
        assert_eq!(paths(), ["a/f.txt", "loose.txt"]);
        let error = adapter.stash_show("HEAD").unwrap_err().to_string();
        assert_eq!(error, "`HEAD` is not a stash");
    }

    #[test]
    fn stash_show_renders_latest_entry() {
        let dir = tempdir().expect("tempdir");
        let p = dir.path();
        git(p, &["init", "-q"]);
        git(p, &["config", "user.email", "test@example.com"]);
        git(p, &["config", "user.name", "Test"]);

        fs::write(p.join("stashed.txt"), "original\n").unwrap();
        git(p, &["add", "stashed.txt"]);
        git(p, &["commit", "-q", "-m", "init"]);

        // Modify the tracked file, then stash the change.
        fs::write(p.join("stashed.txt"), "original\nSTASHED_LINE\n").unwrap();
        git(p, &["stash", "-q"]);

        let adapter = GitAdapter::in_dir(p);
        let out = adapter.stash_show("stash@{0}").unwrap();
        assert!(out.contains("stashed.txt"), "missing stashed file: {out}");
        assert!(
            out.contains("STASHED_LINE"),
            "missing stashed change: {out}"
        );
        assert!(
            out.starts_with("commit "),
            "missing stash commit metadata: {out}"
        );
        assert!(
            out.contains("AuthorDate:"),
            "missing stash author date: {out}"
        );
    }

    #[test]
    fn blame_porcelain_attributes_committed_and_uncommitted_lines() {
        let dir = fixture_repo();
        let adapter = GitAdapter::in_dir(dir.path());
        // committed.txt: line 1 committed by "Test", line 2 is an unstaged edit.
        let porcelain = adapter.blame(None, Path::new("committed.txt")).unwrap();
        assert!(
            porcelain.contains("author Test"),
            "committed line attributed to its author: {porcelain}"
        );
        assert!(
            porcelain.contains("Not Committed Yet"),
            "the unstaged line shows as not committed yet: {porcelain}"
        );
        // And it parses into one BlameLine per source line (2 here).
        let parsed = crate::blame::parse_blame(&porcelain);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].author, "Test");

        assert!(
            adapter
                .blame(Some("-w"), Path::new("committed.txt"))
                .is_err(),
            "a ref beginning with '-' must not become a blame option"
        );
    }

    #[test]
    fn diff_output_ignores_the_users_diff_config() {
        let dir = fixture_repo();
        let root = dir.path();
        git(root, &["config", "diff.external", "true"]);
        git(root, &["config", "diff.mnemonicPrefix", "true"]);
        let adapter = GitAdapter::in_dir(root);
        let paths = || {
            let out = adapter.diff(&DiffOptions::default()).unwrap();
            let model = crate::diff::parse_unified_diff_colored(&out);
            let paths: Vec<String> = model.files.into_iter().map(|f| f.path).collect();
            paths
        };
        assert_eq!(paths(), ["committed.txt"]);

        git(root, &["config", "--unset", "diff.mnemonicPrefix"]);
        git(root, &["config", "diff.noprefix", "true"]);
        assert_eq!(paths(), ["committed.txt"]);
    }

    #[test]
    fn diff_compares_revisions_and_ranges() {
        let dir = fixture_repo();
        let root = dir.path();
        git(root, &["commit", "-q", "-m", "second"]); // commits staged.txt
        let adapter = GitAdapter::in_dir(root);
        let paths = |revs: &[&str]| {
            let options = DiffOptions {
                revs: revs.iter().map(|r| r.to_string()).collect(),
                ..DiffOptions::default()
            };
            let out = adapter.diff(&options).unwrap();
            let model = crate::diff::parse_unified_diff_colored(&out);
            let paths: Vec<String> = model.files.into_iter().map(|f| f.path).collect();
            paths
        };
        // One revision: against the working tree, which has an unstaged edit.
        assert_eq!(paths(&["HEAD~1"]), ["committed.txt", "staged.txt"]);
        // Both sides committed: only the second commit.
        assert_eq!(paths(&["HEAD~1..HEAD"]), ["staged.txt"]);
        assert_eq!(paths(&["HEAD~1", "HEAD"]), ["staged.txt"]);
    }

    #[test]
    fn revisions_and_paths_are_told_apart() {
        let dir = fixture_repo();
        let root = dir.path();
        git(root, &["branch", "topic"]);
        let adapter = GitAdapter::in_dir(root);
        for rev in ["topic", "HEAD", "topic..HEAD", "topic...", "..topic"] {
            assert!(adapter.is_revision(rev), "{rev} is a revision");
        }
        for other in ["committed.txt", "nope", "topic..nope", "..", "...", ""] {
            assert!(!adapter.is_revision(other), "{other} is not a revision");
        }

        fs::remove_file(root.join("committed.txt")).unwrap();
        assert!(adapter.is_known_path("committed.txt"), "deleted, unstaged");
        git(root, &["rm", "-q", "--cached", "committed.txt"]);
        assert!(adapter.is_known_path("committed.txt"), "deleted, staged");
        assert!(!adapter.is_known_path("nope"));

        fs::write(root.join("fresh.new"), "x").unwrap();
        assert!(adapter.is_known_path("*.new"), "glob, untracked only");
    }
}
