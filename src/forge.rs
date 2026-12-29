//! Pull and merge requests, on whichever host the git remote points to. The same
//! commands and keys work on both, through the user's own `gh` or `glab`: revu
//! makes no network call of its own. `github.rs` and `gitlab.rs` do the parts
//! that differ.

use std::fmt;
use std::io::{ErrorKind, Write};
use std::process::{Command, Output, Stdio};
use std::str::FromStr;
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
    /// Where it is, unless in the repository that revu runs in.
    repo: Option<Repo>,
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

/// A repository on a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    /// With its port, when it has an unusual one.
    pub host: String,
    pub path: String,
}

/// The address of a pull request. Its form tells which host it is, so opening one
/// needs no clone and asks nobody.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub forge: Forge,
    pub repo: Repo,
    pub number: u64,
}

/// How the user names a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrRef {
    /// Of the repository that revu runs in.
    Number(u64),
    /// Of another one.
    Link(Link),
}

impl FromStr for Link {
    type Err = anyhow::Error;

    /// A link as a browser shows it, whichever page of the pull request it is.
    fn from_str(text: &str) -> Result<Self> {
        let parsed = || {
            let (scheme, rest) = text.split_once("://")?;
            let rest = rest.split(['?', '#']).next()?;
            let (host, page) = rest.split_once('/')?;
            let (forge, path, number) = match page.split_once("/-/merge_requests/") {
                Some((path, number)) => (Forge::GitLab, path, number),
                None => {
                    let (path, number) = page.split_once("/pull/")?;
                    (Forge::GitHub, path, number)
                }
            };
            // All of this ends up in arguments and in what `gh` and `glab` read.
            let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_');
            let word = |part: &str| {
                let name = part.chars().all(plain) && part.contains(char::is_alphanumeric);
                name && !part.starts_with('-')
            };
            let (name, port) = host.split_once(':').unwrap_or((host, "1"));
            let parts = path.split('/').count();
            let usable = matches!(scheme, "http" | "https")
                && word(name)
                && port.parse::<u16>().is_ok()
                && path.split('/').all(word)
                && (parts == 2 || parts > 2 && forge == Forge::GitLab);
            let number = number.split('/').next()?.parse().ok()?;
            usable.then(|| Self {
                forge,
                repo: Repo {
                    host: host.to_lowercase(),
                    path: path.to_string(),
                },
                number,
            })
        };
        parsed().context("not a link to a pull or merge request")
    }
}

impl fmt::Display for Link {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let page = match self.forge {
            Forge::GitHub => "pull",
            Forge::GitLab => "-/merge_requests",
        };
        let Repo { host, path } = &self.repo;
        write!(f, "https://{host}/{path}/{page}/{}", self.number)
    }
}

impl Link {
    /// Whether it is in the repository that revu runs in.
    pub fn is_here(&self) -> bool {
        let host = self.repo.host.split(':').next().map(str::to_string);
        let Some(url) = GitAdapter::new().remote_url() else {
            return false;
        };
        host_of(&url) == host && path_of(&url).eq_ignore_ascii_case(&self.repo.path)
    }
}

impl FromStr for PrRef {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let text = text.trim();
        if text.contains("://") {
            return Ok(Self::Link(text.parse()?));
        }
        let number = text.strip_prefix(['#', '!']).unwrap_or(text);
        let number = number.parse().ok().filter(|&number| number > 0);
        let number = number.context("not a number or a link to a pull or merge request")?;
        Ok(Self::Number(number))
    }
}

impl fmt::Display for PrRef {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Number(number) => number.fmt(f),
            Self::Link(link) => link.fmt(f),
        }
    }
}

impl PrRef {
    /// A link to this very repository means the same as the number.
    pub fn simplified(self) -> Self {
        match self {
            Self::Link(link) if link.is_here() => Self::Number(link.number),
            other => other,
        }
    }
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

    /// Run its tool with `input` on stdin, by default for the repository that
    /// revu runs in. An argument vector, never a shell.
    pub fn run(self, repo: Option<&Repo>, args: &[&str], input: &str) -> Result<String> {
        let program = self.program();
        let run = || -> std::io::Result<Output> {
            let mut command = Command::new(program);
            if let Some(repo) = repo {
                self.point_at(repo, &mut command);
            }
            let mut child = command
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
                self.login(repo)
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

    /// Make its tool ask about `repo`, wherever it runs.
    fn point_at(self, repo: &Repo, command: &mut Command) {
        let Repo { host, path } = repo;
        // `GH_TOKEN` is not among the tokens, because `gh` keeps it to GitHub's own hosts.
        let (host_name, default, tokens): (_, _, &[_]) = match self {
            Forge::GitHub => {
                command.env("GH_REPO", format!("{host}/{path}"));
                let tokens = &["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"];
                ("GH_HOST", "github.com", tokens)
            }
            Forge::GitLab => {
                command.env("GITLAB_REPO", format!("https://{host}/{path}"));
                let tokens = &["GITLAB_TOKEN", "GITLAB_ACCESS_TOKEN", "OAUTH_TOKEN"];
                ("GITLAB_HOST", "gitlab.com", tokens)
            }
        };
        // These tokens go to whatever host is asked. A link can name any host, so
        // they are only for the one they were set up for.
        let usual = std::env::var(host_name).unwrap_or_else(|_| default.to_string());
        let usual = usual.rsplit("://").next().unwrap_or_default();
        let bare = |host: &str| host.split([':', '/']).next().map(str::to_lowercase);
        let known = bare(host) == bare(usual) || bare(host) == remote_host();
        if !known {
            tokens.iter().for_each(|name| {
                command.env_remove(name);
            });
        }
        command.env(host_name, host);
    }

    /// The command that signs in to the host of `repo`, by default of this one.
    fn login(self, repo: Option<&Repo>) -> String {
        let program = self.program();
        match repo.map(|repo| repo.host.clone()).or_else(remote_host) {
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
        self.run(None, &["api", path], "").is_ok()
    }

    /// Say how to sign in when that is what a failed command needs.
    pub fn explain(self, repo: Option<&Repo>, error: anyhow::Error) -> anyhow::Error {
        let mut status = vec!["auth", "status"];
        let host = repo.map(|repo| repo.host.clone()).or_else(remote_host);
        if let Some(host) = &host {
            status.extend(["--hostname", host]);
        }
        let installed = Command::new(self.program())
            .arg("--version")
            .output()
            .is_ok();
        if !installed || self.run(repo, &status, "").is_ok() {
            return error;
        }
        anyhow!(
            "{error:#}\nIf you are not signed in, run `{}`",
            self.login(repo)
        )
    }
}

/// The host of the remote that this branch uses, else of `origin`, else of the
/// first one.
pub fn remote_host() -> Option<String> {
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

/// The path in a remote's URL, such as `group/app`.
fn path_of(url: &str) -> &str {
    let path = match url.split_once("://") {
        Some((_, rest)) => rest.split_once('/'),
        None => url.split_once(':'),
    };
    let path = path.map_or("", |(_, path)| path).trim_matches('/');
    path.strip_suffix(".git").unwrap_or(path)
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
pub fn current() -> Result<Forge> {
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
            Forge::GitLab.login(None),
            Forge::GitHub.login(None)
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
    number.map_err(|error| forge.explain(None, error))
}

impl PullRequest {
    pub fn new(which: &PrRef) -> Result<Self> {
        let (forge, repo, number) = match which {
            PrRef::Number(number) => (current()?, None, *number),
            PrRef::Link(link) => (link.forge, Some(link.repo.clone()), link.number),
        };
        Ok(Self {
            forge,
            repo,
            number,
            version: Arc::default(),
        })
    }

    /// Such as `PR 12`, or `MR 12` on GitLab. One of another repository names it.
    pub fn label(&self) -> String {
        let label = match self.forge {
            Forge::GitHub => format!("PR {}", self.number),
            Forge::GitLab => format!("MR {}", self.number),
        };
        match &self.repo {
            Some(repo) => format!("{label} of {}", repo.path),
            None => label,
        }
    }

    fn repo(&self) -> Option<&Repo> {
        self.repo.as_ref()
    }

    fn newest_version(&self) -> Result<Version> {
        match self.forge {
            Forge::GitHub => github::version(self.repo(), self.number),
            Forge::GitLab => gitlab::version(self.repo(), self.number),
        }
    }

    /// Load the diff, and remember which version it is.
    pub fn fetch(&self) -> Result<String> {
        // The version first: a push in between then makes `submit` refuse, and
        // not put comments on lines of a diff that nobody has seen.
        let version = self.newest_version().ok();
        let text = match self.forge {
            Forge::GitHub => github::diff(self.repo(), self.number),
            Forge::GitLab => gitlab::diff(self.repo(), self.number),
        };
        let text = text.map_err(|error| self.forge.explain(self.repo(), error))?;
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
                Some(refs) => gitlab::file(self.repo(), refs, &version.head, path),
                None => github::file(self.repo(), &version.head, path),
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
            Forge::GitHub => github::overview(self.repo(), self.number, self.label()),
            Forge::GitLab => gitlab::overview(self.repo(), self.number, self.label()),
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
                github::submit(
                    self.repo(),
                    self.number,
                    version.as_ref(),
                    verdict,
                    comments,
                    model,
                )?;
                Ok(None)
            }
            Forge::GitLab => {
                let version = version.context("the version was checked")?;
                gitlab::submit(self.repo(), self.number, &version, verdict, comments, model)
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
    use std::ffi::OsStr;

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

    #[test]
    fn a_link_names_its_repository_and_host() {
        for (text, clean) in [
            (
                "https://github.com/acme/app/pull/12",
                "https://github.com/acme/app/pull/12",
            ),
            (
                "https://GitHub.com/acme/app.js/pull/12/files?w=1#diff-3",
                "https://github.com/acme/app.js/pull/12",
            ),
            (
                "http://git.corp.test:8443/ops/infra/tf/-/merge_requests/7/diffs#note_5",
                "https://git.corp.test:8443/ops/infra/tf/-/merge_requests/7",
            ),
        ] {
            let which: PrRef = text.parse().unwrap();
            assert_eq!(which.to_string(), clean);
            assert!(matches!(which, PrRef::Link(_)));
        }
        for text in ["12", "#12", "!12", " 12\n"] {
            assert_eq!(text.parse::<PrRef>().unwrap(), PrRef::Number(12));
        }
    }

    #[test]
    fn a_link_cannot_smuggle_anything_into_a_command() {
        for text in [
            "",
            "0",
            "-1",
            "https://github.com/acme/app",
            "https://github.com/acme/app/issues/12",
            "https://github.com/acme/deep/app/pull/12",
            "https://github.com/../app/pull/12",
            "https://github.com/acme/-app/pull/12",
            "https://github.com/acme/a%2Fb/pull/12",
            "https://github.com/acme/a b/pull/12",
            "https://me@github.com/acme/app/pull/12",
            "https://-host/acme/app/pull/12",
            "https://github.com:x/acme/app/pull/12",
            "https:///acme/app/pull/12",
            "file://github.com/acme/app/pull/12",
            "https://git.corp.test/app/-/merge_requests/7",
            "https://git.corp.test/team/app/-/merge_requests/seven",
        ] {
            assert!(text.parse::<PrRef>().is_err(), "{text}");
        }
    }

    #[test]
    fn paths_are_read_from_every_kind_of_url() {
        for (url, path) in [
            ("git@github.com:me/x.git", "me/x"),
            ("https://git.example.com/a/b/c", "a/b/c"),
            ("https://me:pw@git.example.com:8443/a/x.git/", "a/x"),
            ("ssh://git@code.example.com:2222/a/b.git", "a/b"),
            ("/srv/git/x.git", ""),
        ] {
            assert_eq!(path_of(url), path, "{url}");
        }
    }

    #[test]
    fn a_link_to_a_strange_host_does_not_get_the_token() {
        let told = |forge: Forge, host: &str| {
            let mut command = Command::new("true");
            let (host, path) = (host.to_string(), "a/b".to_string());
            forge.point_at(&Repo { host, path }, &mut command);
            let envs = command.get_envs();
            let text = |name: &OsStr| name.to_string_lossy().into_owned();
            let envs = envs.map(|(name, value)| (text(name), value.map(text)));
            envs.collect::<Vec<_>>()
        };
        let set = |name: &str, value: &str| (name.to_string(), Some(value.to_string()));
        let gone = |name: &str| (name.to_string(), None);
        assert_eq!(
            told(Forge::GitLab, "evil.example"),
            [
                gone("GITLAB_ACCESS_TOKEN"),
                set("GITLAB_HOST", "evil.example"),
                set("GITLAB_REPO", "https://evil.example/a/b"),
                gone("GITLAB_TOKEN"),
                gone("OAUTH_TOKEN"),
            ]
        );
        assert!(told(Forge::GitHub, "evil.example").contains(&gone("GH_ENTERPRISE_TOKEN")));
        assert_eq!(
            told(Forge::GitHub, "github.com"),
            [
                set("GH_HOST", "github.com"),
                set("GH_REPO", "github.com/a/b")
            ]
        );
    }
}
