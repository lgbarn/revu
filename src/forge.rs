//! Pull and merge requests, on whichever host the git remote points to. The same
//! commands and keys work on both, through the user's own `gh` or `glab`: revu
//! makes no network call of its own. `github.rs` and `gitlab.rs` do the parts
//! that differ.

use std::io::{ErrorKind, Write};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;

use crate::comments::Comment;
use crate::diff::DiffModel;
use crate::overview::Overview;
use crate::vcs::git::GitAdapter;
use crate::vcs::VcsAdapter;
use crate::{github, gitlab};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forge {
    GitHub,
    GitLab,
}

/// A pull request, or what GitLab calls a merge request.
#[derive(Debug, Clone)]
pub struct PullRequest {
    pub forge: Forge,
    pub number: u64,
    /// What the diff on screen was made from, when the host could tell.
    pub version: Arc<Mutex<Option<Version>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    /// The newest commit.
    pub head: String,
    /// What GitLab needs besides.
    pub gitlab: Option<gitlab::Refs>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Comment,
    Approve,
    RequestChanges,
}

impl Forge {
    pub fn name(self) -> &'static str {
        match self {
            Forge::GitHub => "GitHub",
            Forge::GitLab => "GitLab",
        }
    }

    pub fn noun(self) -> &'static str {
        match self {
            Forge::GitHub => "pull request",
            Forge::GitLab => "merge request",
        }
    }

    /// Its command line tool.
    fn program(self) -> &'static str {
        match self {
            Forge::GitHub => "gh",
            Forge::GitLab => "glab",
        }
    }

    /// Run its tool with `input` on stdin. An argument vector, never a shell.
    pub fn run(self, args: &[&str], input: &str) -> Result<String> {
        let program = self.program();
        let run = || -> std::io::Result<Output> {
            let mut child = Command::new(program)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            // It may exit without reading; its own error says more than EPIPE.
            let _ = child
                .stdin
                .take()
                .expect("piped")
                .write_all(input.as_bytes());
            child.wait_with_output()
        };
        let output = run().map_err(|error| match error.kind() {
            ErrorKind::NotFound => anyhow!(
                "this needs {}'s command line tool: install `{program}`, then run `{}`",
                self.name(),
                self.login()
            ),
            _ => anyhow!("could not run `{program}`: {error}"),
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // `glab` lays its errors out in a padded box.
            let detail = stderr.split_whitespace().collect::<Vec<_>>().join(" ");
            let command = args[..args.len().min(3)].join(" ");
            if detail.is_empty() {
                bail!("`{program} {command}` failed ({})", output.status);
            }
            bail!("`{program} {command}` failed: {detail}");
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// The command that signs in to the host of this repository.
    fn login(self) -> String {
        let program = self.program();
        match remote_host() {
            Some(host) => format!("{program} auth login --hostname {host}"),
            None => format!("{program} auth login"),
        }
    }

    /// Whether its tool is signed in and finds this repository.
    fn serves_this_repository(self) -> bool {
        let path = match self {
            Forge::GitHub => "repos/{owner}/{repo}",
            Forge::GitLab => "projects/:fullpath",
        };
        self.run(&["api", path], "").is_ok()
    }

    /// Say how to sign in when that is what a failed command needs.
    fn explain(self, error: anyhow::Error) -> anyhow::Error {
        let mut status = vec!["auth", "status"];
        let host = remote_host();
        if let Some(host) = &host {
            status.extend(["--hostname", host]);
        }
        let installed = Command::new(self.program())
            .arg("--version")
            .output()
            .is_ok();
        if !installed || self.run(&status, "").is_ok() {
            return error;
        }
        anyhow!(
            "{error:#}\nIf you are not signed in, run `{}`",
            self.login()
        )
    }
}

/// The host of the remote that this branch uses, else of `origin`, else of the
/// first one.
fn remote_host() -> Option<String> {
    host_of(&GitAdapter::new().remote_url()?)
}

/// The host in a remote's URL: `https://user@host:port/path`, `ssh://git@host/path`,
/// or `git@host:path`. `None` for a local path.
fn host_of(url: &str) -> Option<String> {
    let authority = match url.split_once("://") {
        Some(("file", _)) => return None,
        Some((_, rest)) => rest.split('/').next()?,
        None => {
            let (host, _) = url.split_once(':')?;
            if host.contains('/') {
                return None;
            }
            host
        }
    };
    let host = authority.rsplit('@').next()?;
    let host = host.split(':').next()?.to_lowercase();
    // It ends up in commands that people copy, and as an argument.
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_');
    let usable = !host.is_empty() && !host.starts_with('-') && host.chars().all(plain);
    usable.then_some(host)
}

/// Which host it is, when its name says so.
fn forge_named(host: &str) -> Option<Forge> {
    let gitlab = host.contains("gitlab");
    let github = host.contains("github");
    match (github, gitlab) {
        (true, false) => Some(Forge::GitHub),
        (false, true) => Some(Forge::GitLab),
        _ => None,
    }
}

/// The host of this repository. A company's own address may not say what runs
/// there. Then the tool that finds this repository there decides, else the files
/// that only one of the hosts reads.
fn current() -> Result<Forge> {
    static FOUND: OnceLock<Forge> = OnceLock::new();
    if let Some(forge) = FOUND.get() {
        return Ok(*forge);
    }
    let Some(host) = remote_host() else {
        // `gh` explains what is missing.
        return Ok(Forge::GitHub);
    };
    let known = forge_named(&host).or_else(|| {
        let mut forges = [Forge::GitLab, Forge::GitHub].into_iter();
        forges.find(|forge| forge.serves_this_repository())
    });
    let known = known.or_else(|| {
        let root = GitAdapter::new().repo_root().ok()?;
        match (
            root.join(".github").exists(),
            root.join(".gitlab-ci.yml").exists() || root.join(".gitlab").exists(),
        ) {
            (true, false) => Some(Forge::GitHub),
            (false, true) => Some(Forge::GitLab),
            _ => None,
        }
    });
    let Some(forge) = known else {
        bail!(
            "cannot tell what runs at {host}. Install its command line tool and sign in once:\n  \
             GitLab: {}\n  GitHub: {}",
            Forge::GitLab.login(),
            Forge::GitHub.login()
        );
    };
    Ok(*FOUND.get_or_init(|| forge))
}

/// The number of the current branch's pull request.
pub fn current_number() -> Result<u64> {
    let forge = current()?;
    let number = match forge {
        Forge::GitHub => github::current_number(),
        Forge::GitLab => gitlab::current_number(),
    };
    number.map_err(|error| forge.explain(error))
}

impl PullRequest {
    pub fn new(number: u64) -> Result<Self> {
        Ok(Self {
            forge: current()?,
            number,
            version: Arc::default(),
        })
    }

    /// Such as `PR 12`, or `MR 12` on GitLab.
    pub fn label(&self) -> String {
        match self.forge {
            Forge::GitHub => format!("PR {}", self.number),
            Forge::GitLab => format!("MR {}", self.number),
        }
    }

    fn newest_version(&self) -> Result<Version> {
        match self.forge {
            Forge::GitHub => github::version(self.number),
            Forge::GitLab => gitlab::version(self.number),
        }
    }

    /// Load the diff, and remember which version it is.
    pub fn fetch(&self) -> Result<String> {
        // The version first: a push in between then makes `submit` refuse, and
        // not put comments on lines of a diff that nobody has seen.
        let version = self.newest_version().ok();
        let text = match self.forge {
            Forge::GitHub => github::diff(self.number),
            Forge::GitLab => gitlab::diff(self.number),
        };
        let text = text.map_err(|error| self.forge.explain(error))?;
        *self.version.lock().expect("no panic while held") = version;
        Ok(text)
    }

    /// The files at `paths`, as the newest commit on screen has them.
    pub fn files(&self, paths: &[String]) -> Vec<Result<String>> {
        let version = self.version.lock().expect("no panic while held").clone();
        let load = |path: &String| {
            let version = version.as_ref();
            let version = version.context("cannot tell which commit this is; press r to reload")?;
            // Fetched already, most of the time.
            if let Some(text) = GitAdapter::new().file_at(&version.head, path) {
                return Ok(text);
            }
            match &version.gitlab {
                Some(refs) => gitlab::file(refs, &version.head, path),
                None => github::file(&version.head, path),
            }
        };
        let mut texts = Vec::new();
        for some in paths.chunks(8) {
            std::thread::scope(|scope| {
                let loads: Vec<_> = some.iter().map(|path| scope.spawn(|| load(path))).collect();
                let failed = |_| Err(anyhow!("loading stopped unexpectedly"));
                texts.extend(loads.into_iter().map(|l| l.join().unwrap_or_else(failed)));
            });
        }
        texts
    }

    /// Load what the pull request says besides its diff. Takes a few calls, so run
    /// it beside the review. A part that fails to load is named in the result.
    pub fn overview(&self) -> Overview {
        let loaded = match self.forge {
            Forge::GitHub => github::overview(self.number, self.label()),
            Forge::GitLab => gitlab::overview(self.number, self.label()),
        };
        loaded.unwrap_or_else(|error| {
            let mut failed = Overview::noting(self.label(), "its description did not load");
            failed.note(&format!("{error:#}"));
            failed
        })
    }

    /// Submit a review. Refuses when the pull request changed since it was loaded:
    /// the comments would land on other lines, or approve unseen code. Returns
    /// what the reviewer has to know when only part of it worked.
    pub fn submit(
        &self,
        verdict: Verdict,
        comments: &[Comment],
        model: &DiffModel,
    ) -> Result<Option<String>> {
        if comments.is_empty() && verdict != Verdict::Approve {
            bail!("write a comment first");
        }
        let version = self.version.lock().expect("no panic while held").clone();
        if let Some(version) = &version {
            if self.newest_version()? != *version {
                let noun = self.forge.noun();
                bail!("the {noun} has new commits; press r to load them");
            }
        } else if verdict == Verdict::Approve || self.forge == Forge::GitLab {
            bail!("cannot tell which commit this is; press r to reload");
        }
        match self.forge {
            Forge::GitHub => {
                github::submit(self.number, version.as_ref(), verdict, comments, model)?;
                Ok(None)
            }
            Forge::GitLab => {
                let version = version.context("the version was checked")?;
                gitlab::submit(self.number, &version, verdict, comments, model)
            }
        }
    }
}

/// `text` as one part of a URL. Everything unusual is escaped, also because `gh`
/// and `glab` replace words such as `:branch`.
pub fn url_part(text: &str) -> String {
    let mut part = String::new();
    for byte in text.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                part.push(byte.into())
            }
            _ => part.push_str(&format!("%{byte:02X}")),
        }
    }
    part
}

/// Every item in what a paged call printed: arrays, one for each page.
pub fn items(text: &str) -> Result<Vec<Value>> {
    let mut items = Vec::new();
    for page in serde_json::Deserializer::from_str(text).into_iter::<Value>() {
        match page? {
            Value::Array(page) => items.extend(page),
            other => items.push(other),
        }
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_read_from_every_kind_of_url() {
        for (url, host) in [
            ("git@github.com:me/x.git", Some("github.com")),
            (
                "https://git.example.com/team/x.git",
                Some("git.example.com"),
            ),
            (
                "https://me:pw@git.example.com:8443/x",
                Some("git.example.com"),
            ),
            (
                "ssh://git@Code.Example.com:2222/a/b.git",
                Some("code.example.com"),
            ),
            ("work:team/x.git", Some("work")),
            ("/srv/git/x.git", None),
            ("../x.git", None),
            ("file:///srv/x.git", None),
            ("git@-oProxyCommand=x:y", None),
        ] {
            assert_eq!(host_of(url).as_deref(), host, "{url}");
        }
    }

    #[test]
    fn paths_become_url_parts() {
        assert_eq!(url_part("a/:owner?é"), "a%2F%3Aowner%3F%C3%A9");
    }

    #[test]
    fn a_telling_name_needs_no_network() {
        assert_eq!(forge_named("github.com"), Some(Forge::GitHub));
        assert_eq!(forge_named("gitlab.example.com"), Some(Forge::GitLab));
        assert_eq!(forge_named("git.example.com"), None);
    }
}
