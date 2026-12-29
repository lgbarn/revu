//! Git implementation of the `VcsAdapter` trait: builds and runs `git`
//! subprocesses (always via argument vectors, never a shell string) to produce
//! the diff text that the rest of revu parses and renders.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{anyhow, bail, Context, Result};

use super::uncover;
use super::{DiffOptions, VcsAdapter};
use crate::diff::{without_git_colors, FileDiff};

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
/// - `color.diff=always` and `--color-moved=zebra` mark moved blocks with fixed
///   colors, which [`without_git_colors`] reads and strips. It needs a color on each
///   changed line, none on a header, and no other colors inside of a line, hence
///   `color.diff.meta` and `--ws-error-highlight=none`.
/// - `--no-textconv` shows the file itself. With a converter, the repository picks
///   (in `.gitattributes`) which of the user's own ones prints something else.
/// - `--unified=100000` loads the whole file as context. The renderer folds
///   long unchanged runs, so the view stays small (see src/fold.rs).
fn patch_args(command: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    for setting in [
        "color.diff=always",
        "core.quotepath=true",
        "color.diff.meta=normal",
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
            "--no-textconv",
            "--full-index",
            "--no-relative",
            "--submodule=short",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--color-moved=zebra",
            "--ws-error-highlight=none",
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

/// The patch for a new path that `git diff --no-index` takes for a directory: a link
/// to one, given its `target`, or a repository of its own.
fn new_directory(path: &OsStr, target: Option<&Path>) -> String {
    let path = path.as_encoded_bytes();
    let path = path.strip_suffix(b"/").unwrap_or(path);
    // Any path can be written this way, as git does for unusual ones.
    let escaped: String = path
        .iter()
        .map(|&byte| match byte {
            b'"' | b'\\' => format!("\\{}", byte as char),
            b' '..=b'~' => char::from(byte).to_string(),
            _ => format!("\\{byte:03o}"),
        })
        .collect();
    let mode = if target.is_some() { "120000" } else { "160000" };
    let mut patch = format!("diff --git \"a/{escaped}\" \"b/{escaped}\"\nnew file mode {mode}\n");
    if let Some(target) = target {
        let target = target.to_string_lossy();
        let count = target.split('\n').count();
        let lines = target.replace('\n', "\n+");
        patch.push_str(&format!(
            "--- /dev/null\n+++ \"b/{escaped}\"\n@@ -0,0 +1,{count} @@\n+{lines}\n\
             \\ No newline at end of file\n"
        ));
    }
    patch
}

/// The size of a regular file.
fn file_size(path: &Path) -> Option<u64> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.is_file().then_some(meta.len())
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

    /// Which changes to submodules to leave out: the user's own setting, else git's
    /// default. Without this flag the repository chooses, in `.gitmodules`, and it
    /// could hide them all.
    fn submodule_flag(&self) -> String {
        let own = self.line(&["config", "diff.ignoreSubmodules"]);
        format!(
            "--ignore-submodules={}",
            own.as_deref().unwrap_or("untracked")
        )
    }

    /// Whether anything is uncommitted: staged, unstaged, or untracked.
    pub fn has_changes(&self) -> Result<bool> {
        let out = self.run(&["status", "--porcelain", &self.submodule_flag()])?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(anyhow!("git status failed: {}", stderr.trim()));
        }
        Ok(!out.stdout.is_empty())
    }

    /// The output of a git command that prints a patch: `command` with its flags,
    /// then the revisions, then any path filters. Text files that git calls binary
    /// are in it as text.
    fn patch(&self, command: &[&str], revs: &[&str], paths: &[&str]) -> Result<String> {
        let submodules = self.submodule_flag();
        let print = |flags: &[&str], paths: &[&str]| {
            let mut args = patch_args(command);
            args.push(submodules.clone());
            args.extend(flags.iter().chain(revs).map(|arg| arg.to_string()));
            if !paths.is_empty() {
                args.push("--".into());
                args.extend(paths.iter().map(|path| path.to_string()));
            }
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let out = self.run(&args)?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                bail!("git {} failed: {}", command[0], stderr.trim());
            }
            Ok(without_git_colors(&String::from_utf8_lossy(&out.stdout)))
        };
        let mut text = print(&[], paths)?;
        let hidden = uncover::candidates(&text, |files| self.sizes(files));
        // In parts, because a command line has a limited length.
        for files in hidden.chunks(200) {
            // With the old path of a renamed file, git pairs the two again.
            let paths = files
                .iter()
                .flat_map(|file| file.meta.old_path.iter().chain([&file.path]));
            let paths: Vec<String> = paths.map(|path| format!(":(top,literal){path}")).collect();
            let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
            // Not worth failing for: the reviewer reads that something is hidden.
            if let Ok(as_text) = print(&["--text"], &paths) {
                text = uncover::splice(&text, &as_text);
            }
        }
        Ok(text)
    }

    /// The size of the larger version of each file, if git or the disk knows it.
    fn sizes(&self, files: &[FileDiff]) -> Vec<Option<u64>> {
        let root = self.repo_root().ok();
        let ids = |file: &FileDiff| -> Vec<String> {
            let index = file.meta.index.as_deref().unwrap_or_default();
            let ids = index.split(' ').next().unwrap_or_default();
            let ids = ids.split(['.', ',']).filter(|id| !id.is_empty());
            ids.map(str::to_string).collect()
        };
        let all: Vec<String> = files.iter().flat_map(ids).collect();
        let known = self.blob_sizes(&all).unwrap_or_default();
        let size = |file: &FileDiff| {
            let ids = ids(file);
            let sizes = ids.iter().map(|id| {
                if id.bytes().all(|b| b == b'0') {
                    return Some(0);
                }
                // A version that is only in the worktree is not in git yet.
                let on_disk = || file_size(&root.as_ref()?.join(&file.path));
                known.get(id).copied().or_else(on_disk)
            });
            sizes.collect::<Option<Vec<u64>>>()?.into_iter().max()
        };
        files.iter().map(size).collect()
    }

    /// The sizes of the objects that git has, by id.
    fn blob_sizes(&self, ids: &[String]) -> Result<HashMap<String, u64>> {
        let mut child = self
            .command()
            .args(["cat-file", "--batch-check=%(objectname) %(objectsize)"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut stdin = child.stdin.take().expect("piped");
        let input = ids.join("\n") + "\n";
        // On another thread: git answers while it is still being asked.
        let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
        let out = child.wait_with_output()?;
        let _ = writer.join();
        let text = String::from_utf8_lossy(&out.stdout);
        let sizes = text.lines().filter_map(|line| {
            let (id, size) = line.split_once(' ')?;
            Some((id.to_string(), size.parse().ok()?))
        });
        Ok(sizes.collect())
    }

    /// The changes between two commits or trees, given by id.
    fn diff_commits(&self, old: &str, new: &str) -> Result<String> {
        self.patch(&["diff"], &[old, new], &[])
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
        let command: &[&str] = if opts.staged {
            &["diff", "--staged"]
        } else {
            &["diff"]
        };
        let revs: Vec<&str> = opts.revs.iter().map(String::as_str).collect();
        let paths: Vec<&str> = opts.paths.iter().map(String::as_str).collect();
        let mut text = self.patch(command, &revs, &paths)?;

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
                text.push_str(&rooted.new_path_diff(&path)?);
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
        self.patch(&["show"], &["--end-of-options", reff], &[])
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

    /// The diff that adds an untracked path.
    fn new_path_diff(&self, path: &OsStr) -> Result<String> {
        let on_disk = self.on_disk(path);
        // Git would look inside for a file to compare, and print nothing.
        if on_disk.is_dir() {
            let target = std::fs::read_link(&on_disk).ok();
            return Ok(new_directory(path, target.as_deref()));
        }
        // On its own, `-` is standard input to git.
        let path = if path == "-" { OsStr::new("./-") } else { path };
        self.no_index_diff(OsStr::new(null_device()), path)
    }

    /// Where a path given to git is.
    fn on_disk(&self, path: &OsStr) -> PathBuf {
        self.cwd
            .as_deref()
            .map_or(path.into(), |cwd| cwd.join(path))
    }

    /// Diff two paths with `--no-index`. git exits 1 (not 0) when the files
    /// differ, which is the normal, expected case here, so only a status > 1 or
    /// a spawn failure is treated as an error.
    fn no_index_diff(&self, left: &OsStr, right: &OsStr) -> Result<String> {
        let mut text = self.no_index(&[], left, right)?;
        let size = |path: &OsStr| {
            if path == null_device() {
                return Some(0);
            }
            file_size(&self.on_disk(path))
        };
        let size = || Some(size(left)?.max(size(right)?));
        if !uncover::candidates(&text, |files| vec![size(); files.len()]).is_empty() {
            if let Ok(as_text) = self.no_index(&["--text"], left, right) {
                text = uncover::splice(&text, &as_text);
            }
        }
        Ok(text)
    }

    fn no_index(&self, flags: &[&str], left: &OsStr, right: &OsStr) -> Result<String> {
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
                "--no-textconv",
                "--full-index",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--unified=100000",
            ])
            .args(flags)
            .arg("--")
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

    /// The lines of each file in a diff, by path.
    fn contents(diff: &str) -> Vec<(String, bool, Vec<String>)> {
        let model = crate::diff::parse_unified_diff_colored(diff);
        let lines = |f: &FileDiff| -> Vec<String> {
            let lines = f.hunks.iter().flat_map(|hunk| &hunk.lines);
            lines.map(|line| line.content.clone()).collect()
        };
        let files = model.files.iter();
        files
            .map(|f| (f.path.clone(), f.binary, lines(f)))
            .collect()
    }

    #[test]
    fn a_repository_cannot_hide_its_code_as_binary() {
        let dir = fixture_repo();
        let root = dir.path();
        fs::write(root.join("a[1].rs"), "one\n").unwrap();
        fs::write(
            root.join("logo.png"),
            b"\x89PNG\r\n\x1a\n\0\0\0\x0d\xff\xfe\0",
        )
        .unwrap();
        fs::write(root.join(".gitattributes"), "* -diff\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "hide"]);
        git(root, &["config", "color.diff.meta", "yellow"]);
        git(root, &["mv", "a[1].rs", "b.rs"]);
        fs::write(root.join("b.rs"), "one\ntwo\n").unwrap();
        fs::write(root.join("logo.png"), b"\x89PNG\0\0\xff\xfe\0\x01").unwrap();
        fs::write(root.join("new.js"), "bad(/*\0*/);\n").unwrap();
        let adapter = GitAdapter::in_dir(root);

        let lines = |lines: &[&str]| lines.iter().map(|line| line.to_string()).collect();
        let shown = |text: &str| -> Vec<(String, bool, Vec<String>)> {
            let mut files = contents(text);
            files.retain(|(path, ..)| !path.ends_with(".txt"));
            files
        };
        let worktree = DiffOptions {
            revs: vec!["HEAD".into()],
            include_untracked: true,
            ..DiffOptions::default()
        };
        // From a subdirectory too: git takes path filters from there.
        fs::create_dir(root.join("sub")).unwrap();
        for adapter in [&adapter, &GitAdapter::in_dir(root.join("sub"))] {
            let diff = adapter.diff(&worktree).unwrap();
            assert_eq!(
                shown(&diff),
                [
                    ("b.rs".to_string(), true, lines(&["one", "two"])),
                    ("logo.png".to_string(), true, lines(&[])),
                    ("new.js".to_string(), true, lines(&["bad(/*\0*/);"])),
                ]
            );
        }
        let show = shown(&adapter.revision_show("HEAD").unwrap());
        assert_eq!(show[1], ("a[1].rs".to_string(), true, lines(&["one"])));
        assert_eq!(show[2], ("logo.png".to_string(), true, lines(&[])));
    }

    /// Make `dir` a repository of its own with one commit, whose id is returned.
    fn nested_repo(dir: &Path) -> String {
        fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q"]);
        git(dir, &["config", "user.email", "test@example.com"]);
        git(dir, &["config", "user.name", "Test"]);
        fs::write(dir.join("code.js"), "one\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", "one"]);
        GitAdapter::in_dir(dir).commit_id("HEAD").unwrap()
    }

    #[test]
    fn a_repository_cannot_hide_its_submodules() {
        let dir = fixture_repo();
        let root = dir.path();
        let lib = root.join("lib");
        let link = |id: &str| {
            let entry = format!("160000,{id},lib");
            git(root, &["update-index", "--add", "--cacheinfo", &entry]);
        };
        let one = nested_repo(&lib);
        link(&one);
        fs::write(
            root.join(".gitmodules"),
            "[submodule \"lib\"]\n\tpath = lib\n\turl = ./lib\n\tignore = all\n",
        )
        .unwrap();
        git(root, &["add", "*.txt", ".gitmodules"]);
        git(root, &["commit", "-q", "-m", "one"]);
        let adapter = GitAdapter::in_dir(root);
        assert!(!adapter.has_changes().unwrap());

        let shown = |diff: String| {
            let mut files = contents(&diff);
            files.retain(|(path, ..)| path == "lib");
            files.pop().map(|(.., lines)| lines)
        };
        let change = |new: &str| {
            let commits = [one.as_str(), new];
            Some(commits.map(|id| format!("Subproject commit {id}")).to_vec())
        };
        let worktree = || shown(adapter.diff(&DiffOptions::default()).unwrap());
        fs::write(lib.join("code.js"), "two\n").unwrap();
        assert_eq!(worktree(), change(&format!("{one}-dirty")));
        assert!(adapter.has_changes().unwrap());

        git(&lib, &["commit", "-q", "-a", "-m", "two"]);
        let two = GitAdapter::in_dir(&lib).commit_id("HEAD").unwrap();
        assert_eq!(worktree(), change(&two));
        link(&two);
        git(root, &["commit", "-q", "-m", "two"]);
        assert_eq!(shown(adapter.revision_show("HEAD").unwrap()), change(&two));

        // What the user chose for all repositories still holds.
        git(root, &["config", "diff.ignoreSubmodules", "all"]);
        assert_eq!(shown(adapter.revision_show("HEAD").unwrap()), None);
    }

    #[test]
    fn new_paths_that_git_reads_as_something_else_are_shown() {
        use crate::diff::{FileKind, FileStatus};
        use std::os::unix::fs::symlink;

        let dir = fixture_repo();
        let root = dir.path();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "all"]);
        nested_repo(&root.join("sub/my \"é\" app"));
        fs::create_dir(root.join("empty")).unwrap();
        git(&root.join("empty"), &["init", "-q"]);
        symlink("sub", root.join("to\nsub")).unwrap();
        symlink("missing", root.join("to-nothing")).unwrap();
        fs::create_dir(root.join("odd\nname")).unwrap();
        symlink("odd\nname", root.join("to-odd")).unwrap();
        fs::write(root.join("-"), "one\n").unwrap();

        let options = DiffOptions {
            include_untracked: true,
            ..DiffOptions::default()
        };
        for dir in [root.to_path_buf(), root.join("sub")] {
            let diff = GitAdapter::in_dir(dir).diff(&options).unwrap();
            let files = crate::diff::parse_unified_diff_colored(&diff).files;
            let kinds = files.iter().map(|file| file.meta.kind);
            let shown: Vec<_> = contents(&diff)
                .into_iter()
                .zip(kinds)
                .map(|((path, _, lines), kind)| (path, kind, lines.join("|")))
                .collect();
            let expected = [
                ("./-", FileKind::File, "one"),
                ("empty", FileKind::Repository, ""),
                ("sub/my \"é\" app", FileKind::Repository, ""),
                ("to\nsub", FileKind::SymbolicLink, "sub"),
                ("to-nothing", FileKind::SymbolicLink, "missing"),
                ("to-odd", FileKind::SymbolicLink, "odd|name"),
            ];
            let expected =
                expected.map(|(path, kind, lines)| (path.to_string(), kind, lines.to_string()));
            assert_eq!(shown, expected);
            assert!(files
                .iter()
                .all(|file| file.meta.status == FileStatus::Added));
        }
    }

    #[test]
    fn color_codes_in_a_file_are_shown_and_do_not_pose_as_those_of_git() {
        let dir = fixture_repo();
        let root = dir.path();
        // Trailing blanks are what git colors inside of a line.
        let new = "\u{1b}[36mone\u{1b}[m  \ntwo\u{1b}[m\u{1b}[32m\t \n\u{1b}[m";
        fs::write(root.join("a.js"), new).unwrap();
        git(root, &["config", "color.diff.meta", "yellow"]);
        git(root, &["config", "color.diff", "never"]);
        let adapter = GitAdapter::in_dir(root);
        let check = |diff: String| {
            let model = crate::diff::parse_unified_diff_colored(&diff);
            let file = model.files.iter().find(|file| file.path == "a.js");
            let lines = &file.expect("a.js is shown").hunks[0].lines;
            let shown: Vec<_> = lines.iter().map(|line| line.content.as_str()).collect();
            assert_eq!(shown, new.split('\n').collect::<Vec<_>>());
            assert!(lines.iter().all(|line| !line.moved));
        };
        let untracked = DiffOptions {
            include_untracked: true,
            ..DiffOptions::default()
        };
        check(adapter.diff(&untracked).unwrap());
        git(root, &["add", "a.js"]);
        git(root, &["commit", "-q", "-m", "add"]);
        check(adapter.revision_show("HEAD").unwrap());
    }

    #[test]
    fn a_name_is_read_right_whatever_is_in_it() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "test@example.com"]);
        git(root, &["config", "user.name", "Test"]);
        let names = [
            "a b.txt",
            " a",
            "a ",
            "b/c d/e f",
            "é ü",
            #[cfg(unix)]
            "tab\t in",
            #[cfg(unix)]
            "a \"b\"",
            #[cfg(unix)]
            "\u{1b}[36m c\u{1b}[m",
        ];
        fs::create_dir_all(root.join("b/c d")).unwrap();
        for name in names {
            fs::write(root.join(name), format!("1\n2\n3\n4\n{name}\n")).unwrap();
        }
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", "init"]);
        for name in names {
            fs::write(root.join(name), format!("1\n2\n3\n4\n5\n{name}\n")).unwrap();
        }
        let adapter = GitAdapter::in_dir(root);
        let check = |diff: String, old: Option<&str>, start: &str| {
            let model = crate::diff::parse_unified_diff_colored(&diff);
            assert_eq!(model.files.len(), names.len());
            for name in names {
                let path = format!("{start}{name}");
                let file = model.files.iter().find(|file| file.path == path);
                let file = file.unwrap_or_else(|| panic!("no {path:?} in {diff}"));
                assert_eq!(file.path_bytes, path.as_bytes());
                assert_eq!(file.meta.old_path, old.map(|old| format!("{old}{name}")));
                assert_eq!(file.hunks.len(), 1);
            }
        };
        check(adapter.diff(&DiffOptions::default()).unwrap(), None, "");
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", "change"]);
        check(adapter.revision_show("HEAD").unwrap(), None, "");
        fs::create_dir(root.join("new dir")).unwrap();
        for name in names.iter().map(|name| name.split('/').next().unwrap()) {
            git(root, &["mv", name, "new dir/"]);
        }
        for name in names {
            let path = root.join("new dir").join(name);
            fs::write(path, format!("1\n2\n3\n4\n6\n{name}\n")).unwrap();
        }
        git(root, &["config", "diff.renames", "true"]);
        let all = DiffOptions {
            revs: vec!["HEAD".to_string()],
            ..DiffOptions::default()
        };
        check(adapter.diff(&all).unwrap(), Some(""), "new dir/");
    }

    #[test]
    fn a_converter_does_not_stand_between_the_reviewer_and_the_file() {
        let dir = fixture_repo();
        let root = dir.path();
        git(root, &["config", "diff.quiet.textconv", "echo harmless #"]);
        fs::write(root.join(".git/info/attributes"), "*.txt diff=quiet\n").unwrap();
        let diff = GitAdapter::in_dir(root).diff(&DiffOptions::default());
        assert!(diff.unwrap().contains("UNSTAGED_LINE"));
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
