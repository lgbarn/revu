//! Command-line interface: the clap definitions of every subcommand and its
//! arguments, plus the shared `DisplayFlags` that carry display overrides into
//! config resolution.

use std::ffi::OsString;
use std::path::PathBuf;
use std::str::FromStr;

use clap::{Args, Parser, Subcommand};

use crate::config::ConfigOverrides;
use crate::forge::PrRef;

#[derive(Parser)]
#[command(name = "revu", version, about = "Terminal diff/review tool")]
#[command(
    after_help = "Without a command, revu reviews your uncommitted changes. If there are \
none, it reviews what your branch adds to the default branch, else the last commit."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// What `revu diff` and `revu ask` compare.
#[derive(Args, Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffArgs {
    /// Show only staged changes (alias: --cached)
    #[arg(long, visible_alias = "cached")]
    pub staged: bool,

    /// Omit untracked files from the working-tree review
    #[arg(long)]
    pub exclude_untracked: bool,

    /// Review a pull or merge request by number or link, via your
    /// already-authenticated `gh` or `glab`; revu makes no network call itself.
    /// Ignores the other arguments.
    #[arg(long, visible_alias = "mr", value_name = "N|LINK")]
    pub pr: Option<PrRef>,

    /// Revisions to compare (`main`, `main...HEAD`, `v1 v2`), then paths to
    /// limit the review to. Exactly two existing paths are diffed against
    /// each other. A name that is both a path and a revision is a path.
    pub targets: Vec<String>,

    /// Paths to limit the review to, never read as revisions
    #[arg(last = true)]
    pub paths: Vec<String>,
}

impl DiffArgs {
    /// The command line that means the same, or nothing when all is default.
    pub fn to_args(&self) -> Vec<String> {
        if *self == Self::default() {
            return Vec::new();
        }
        let mut args = vec!["diff".to_string()];
        if self.staged {
            args.push("--staged".into());
        }
        if self.exclude_untracked {
            args.push("--exclude-untracked".into());
        }
        if let Some(pr) = &self.pr {
            args.extend(["--pr".into(), pr.to_string()]);
        }
        args.extend(self.targets.iter().cloned());
        if !self.paths.is_empty() {
            args.push("--".into());
            args.extend(self.paths.iter().cloned());
        }
        args
    }
}

/// What `revu pr` shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Which {
    List,
    One(PrRef),
}

impl FromStr for Which {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> anyhow::Result<Self> {
        match text {
            "list" => Ok(Self::List),
            other => Ok(Self::One(other.parse()?)),
        }
    }
}

/// The command line, where a link alone stands for `pr` and the link.
pub fn with_link(mut args: Vec<OsString>) -> Vec<OsString> {
    let first = args.get(1).and_then(|arg| arg.to_str());
    if first.is_some_and(|arg| arg.starts_with("https://") || arg.starts_with("http://")) {
        args.insert(1, "pr".into());
    }
    args
}

/// Display flags shared by every subcommand that renders a diff interactively.
/// Flattened into each variant so `revu show --theme dracula`, `revu pager
/// --mode split`, etc. all work the same way `revu diff` does. Each is an
/// optional override: unset means "defer to config + saved view-state".
///
/// Each `--flag` / `--no-flag` pair resolves to an `Option<bool>` (unset =>
/// defer to config); `overrides_with` makes the last-specified flag win if both
/// are passed.
#[derive(Args, Default)]
pub struct DisplayFlags {
    /// Show the line-number gutter (overrides config)
    #[arg(long = "line-numbers", overrides_with = "no_line_numbers")]
    line_numbers: bool,
    /// Hide the line-number gutter (overrides config)
    #[arg(long = "no-line-numbers", overrides_with = "line_numbers")]
    no_line_numbers: bool,

    /// Wrap long lines (overrides config)
    #[arg(long = "wrap", overrides_with = "no_wrap")]
    wrap: bool,
    /// Truncate long lines (overrides config)
    #[arg(long = "no-wrap", overrides_with = "wrap")]
    no_wrap: bool,

    /// Show `@@` hunk headers (overrides config)
    #[arg(long = "hunk-headers", overrides_with = "no_hunk_headers")]
    hunk_headers: bool,
    /// Hide `@@` hunk headers (overrides config)
    #[arg(long = "no-hunk-headers", overrides_with = "hunk_headers")]
    no_hunk_headers: bool,

    /// Auto-refresh the diff while editing (overrides config)
    #[arg(long = "live", overrides_with = "no_live")]
    live: bool,
    /// Disable live auto-refresh (overrides config)
    #[arg(long = "no-live", overrides_with = "live")]
    no_live: bool,

    /// Color theme name (e.g. `auto`, `dracula`, `github-dark`)
    #[arg(long)]
    theme: Option<String>,
    /// Layout mode: `auto` (width-responsive), `split`, `stack`/`unified`, or
    /// `vertical` (old block above new block)
    #[arg(long, value_parser = ["auto", "split", "stack", "unified", "vertical"])]
    mode: Option<String>,

    /// Save your line comments to FILE on exit, replacing its contents (empty
    /// when you leave none), instead of printing them
    #[arg(long, value_name = "FILE")]
    comments: Option<PathBuf>,
}

impl DisplayFlags {
    /// Collapse the parsed flags into the config-override struct the app uses.
    pub fn into_overrides(self) -> ConfigOverrides {
        ConfigOverrides {
            theme: self.theme,
            mode: self.mode,
            line_numbers: flag_pair(self.line_numbers, self.no_line_numbers),
            wrap_lines: flag_pair(self.wrap, self.no_wrap),
            hunk_headers: flag_pair(self.hunk_headers, self.no_hunk_headers),
            live: flag_pair(self.live, self.no_live),
            comments: self.comments,
        }
    }
}

/// Collapse a `--flag` / `--no-flag` boolean pair into an `Option<bool>`:
/// `Some(true)`/`Some(false)` when set, `None` when neither was passed (defer to
/// config). clap's `overrides_with` guarantees at most one is true.
fn flag_pair(yes: bool, no: bool) -> Option<bool> {
    if yes {
        Some(true)
    } else if no {
        Some(false)
    } else {
        None
    }
}

#[derive(Subcommand)]
pub enum Command {
    /// Review the working tree, the index, or the changes between revisions
    Diff {
        #[command(flatten)]
        what: DiffArgs,
        #[command(flatten)]
        display: DisplayFlags,
    },

    /// Review a pull request or merge request, on GitHub or GitLab
    ///
    /// `revu pr` and `revu mr` do the same. The git remote tells which host it is.
    /// Uses your `gh` or `glab` CLI. A link works from any directory, and
    /// `revu LINK` is short for `revu pr LINK`.
    #[command(visible_alias = "mr")]
    Pr {
        /// Its number or its link, or `list` to choose from those that wait for
        /// your review (default: the one of the current branch, else the list)
        #[arg(value_name = "N|LINK|list")]
        which: Option<Which>,
        #[command(flatten)]
        display: DisplayFlags,
    },

    /// For a coding agent: open a review for the user and wait for their comments
    ///
    /// Without arguments, uses the review that is open, else opens the same
    /// changes as plain `revu`. Prints comments that were already sent at once.
    Ask {
        /// Do not open a window: wait for the user to run revu
        #[arg(long)]
        wait: bool,
        #[command(flatten)]
        what: DiffArgs,
    },

    /// For a coding agent: answer a comment
    Reply {
        /// The number `revu ask` printed
        id: u64,
        /// The answer; read from stdin when left out
        text: Vec<String>,
    },

    /// For a coding agent: leave findings or explanations on changed lines
    ///
    /// Without arguments, reads one note per line from stdin, written as
    /// `PATH:LINE TEXT`. That is a whole review, so it replaces the earlier notes
    /// that the reviewer has not answered.
    Note {
        /// The line, by its number in the new version of the file, or in the old
        /// version with a minus sign (`src/main.rs:-42`)
        #[arg(value_name = "PATH:LINE")]
        place: Option<String>,
        /// The note; read from stdin when left out
        text: Vec<String>,
        /// The pull or merge request it is about (default: the review that is open)
        #[arg(
            long,
            visible_alias = "mr",
            value_name = "N|LINK",
            conflicts_with = "diff"
        )]
        pr: Option<PrRef>,
        /// The revisions it is about, such as `main...HEAD`
        #[arg(long, value_name = "REVISIONS")]
        diff: Option<String>,
    },

    /// For a coding agent: print the changes to review, with line numbers
    Changes(DiffArgs),

    /// Print the saved comments with their replies
    Comments,

    /// Teach your coding agents to use revu, by installing a skill for them
    Setup,

    /// Review a commit (defaults to HEAD)
    Show {
        /// Commit to review (default HEAD)
        reff: Option<String>,
        #[command(flatten)]
        display: DisplayFlags,
    },

    /// Review stash entries
    Stash {
        #[command(subcommand)]
        cmd: StashCmd,
    },

    /// Diff two files, as invoked by `git difftool`
    ///
    /// To set it up: `git config --global diff.tool revu`, then
    /// `git config --global difftool.revu.cmd 'revu difftool "$LOCAL" "$REMOTE" "$MERGED"'`.
    /// No repository is required.
    Difftool {
        /// Left (LOCAL) file path
        left: String,
        /// Right (REMOTE) file path
        right: String,
        /// The file's name in the repository (MERGED): shown as its name, and opened
        /// by `e`
        path: Option<String>,
        #[command(flatten)]
        display: DisplayFlags,
    },

    /// Render a diff piped on stdin; usable as git's core.pager
    Pager {
        #[command(flatten)]
        display: DisplayFlags,
    },

    /// Review a patch file, or a piped diff with `-` (or no argument)
    Patch {
        /// Patch file to review; `-` or omitted reads from stdin
        file: Option<String>,
        #[command(flatten)]
        display: DisplayFlags,
    },
}

#[derive(Subcommand)]
pub enum StashCmd {
    /// Review a stash entry (default latest)
    Show {
        /// Stash entry to review (default stash@{0})
        reff: Option<String>,
        #[command(flatten)]
        display: DisplayFlags,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_diff_pr_number() {
        let cli = Cli::parse_from(["revu", "diff", "--pr", "123"]);
        match cli.command.unwrap() {
            Command::Diff { what, .. } => assert_eq!(what.pr, Some(PrRef::Number(123))),
            _ => panic!("expected Diff"),
        }
        // Absent by default.
        let cli = Cli::parse_from(["revu", "diff"]);
        match cli.command.unwrap() {
            Command::Diff { what, .. } => assert!(what.pr.is_none()),
            _ => panic!("expected Diff"),
        }
    }

    #[test]
    fn comments_file_reaches_the_overrides() {
        let cli = Cli::parse_from(["revu", "show", "--comments", "review.txt"]);
        match cli.command.unwrap() {
            Command::Show { display, .. } => {
                let file = display.into_overrides().comments;
                assert_eq!(file, Some(PathBuf::from("review.txt")));
            }
            _ => panic!("expected Show"),
        }
    }

    #[test]
    fn parses_difftool_with_path() {
        let cli = Cli::parse_from(["revu", "difftool", "LOCAL", "REMOTE", "src/x.rs"]);
        match cli.command.unwrap() {
            Command::Difftool {
                left, right, path, ..
            } => {
                assert_eq!(left, "LOCAL");
                assert_eq!(right, "REMOTE");
                assert_eq!(path.as_deref(), Some("src/x.rs"));
            }
            _ => panic!("expected Difftool"),
        }
    }

    #[test]
    fn parses_difftool_path_optional() {
        let cli = Cli::parse_from(["revu", "difftool", "LOCAL", "REMOTE"]);
        match cli.command.unwrap() {
            Command::Difftool {
                left, right, path, ..
            } => {
                assert_eq!((left.as_str(), right.as_str()), ("LOCAL", "REMOTE"));
                assert!(path.is_none());
            }
            _ => panic!("expected Difftool"),
        }
    }

    #[test]
    fn show_accepts_display_flags() {
        let cli = Cli::parse_from([
            "revu",
            "show",
            "HEAD",
            "--theme",
            "dracula",
            "--mode",
            "split",
            "--no-line-numbers",
        ]);
        match cli.command.unwrap() {
            Command::Show { reff, display } => {
                assert_eq!(reff.as_deref(), Some("HEAD"));
                let ov = display.into_overrides();
                assert_eq!(ov.theme.as_deref(), Some("dracula"));
                assert_eq!(ov.mode.as_deref(), Some("split"));
                assert_eq!(ov.line_numbers, Some(false));
            }
            _ => panic!("expected Show"),
        }
    }

    #[test]
    fn live_flags_resolve_to_override() {
        // --no-live -> Some(false).
        let cli = Cli::parse_from(["revu", "diff", "--no-live"]);
        match cli.command.unwrap() {
            Command::Diff { display, .. } => {
                assert_eq!(display.into_overrides().live, Some(false));
            }
            _ => panic!("expected Diff"),
        }
        // --live -> Some(true).
        let cli = Cli::parse_from(["revu", "diff", "--live"]);
        match cli.command.unwrap() {
            Command::Diff { display, .. } => {
                assert_eq!(display.into_overrides().live, Some(true));
            }
            _ => panic!("expected Diff"),
        }
        // Neither -> None (defer to config).
        let cli = Cli::parse_from(["revu", "diff"]);
        match cli.command.unwrap() {
            Command::Diff { display, .. } => assert_eq!(display.into_overrides().live, None),
            _ => panic!("expected Diff"),
        }
    }

    #[test]
    fn pager_parses_with_and_without_flags() {
        // Bare `revu pager` (how git invokes it) must still parse.
        assert!(matches!(
            Cli::parse_from(["revu", "pager"]).command,
            Some(Command::Pager { .. })
        ));
        let cli = Cli::parse_from(["revu", "pager", "--theme", "nord"]);
        match cli.command.unwrap() {
            Command::Pager { display } => {
                assert_eq!(display.into_overrides().theme.as_deref(), Some("nord"));
            }
            _ => panic!("expected Pager"),
        }
    }

    #[test]
    fn diff_keeps_arguments_after_the_separator_as_paths() {
        let cli = Cli::try_parse_from(["revu", "diff", "main", "src", "--", "main"]).unwrap();
        let Some(Command::Diff { what, .. }) = cli.command else {
            panic!("parsed a different subcommand");
        };
        assert_eq!(what.targets, ["main", "src"]);
        assert_eq!(what.paths, ["main"]);
    }

    #[test]
    fn diff_arguments_survive_being_written_out_again() {
        for args in [
            vec!["diff", "--staged", "--exclude-untracked"],
            vec!["diff", "main...HEAD", "src", "--", "main"],
            vec!["diff", "--pr", "12"],
            vec!["diff", "--pr", "https://github.com/acme/app/pull/12"],
        ] {
            let argv = std::iter::once("revu").chain(args.iter().copied());
            let Some(Command::Diff { what, .. }) = Cli::parse_from(argv).command else {
                panic!("parsed a different subcommand");
            };
            assert_eq!(what.to_args(), args);
        }
        assert!(DiffArgs::default().to_args().is_empty());
        assert!(Cli::parse_from(["revu"]).command.is_none());
    }

    #[test]
    fn unknown_layout_mode_is_rejected() {
        let error = Cli::try_parse_from(["revu", "diff", "--mode", "bogus"])
            .err()
            .expect("bogus mode must not parse");
        assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
    }

    #[test]
    fn a_link_alone_opens_it() {
        let link = "https://git.corp.test/ops/tf/-/merge_requests/7";
        let which = |args: &[&str]| {
            let args = args.iter().map(OsString::from).collect();
            match Cli::try_parse_from(with_link(args)).ok()?.command {
                Some(Command::Pr { which, .. }) => which,
                _ => None,
            }
        };
        let expected = Some(Which::One(link.parse().unwrap()));
        assert_eq!(which(&["revu", link]), expected);
        assert_eq!(which(&["revu", link, "--no-wrap"]), expected);
        assert_eq!(which(&["revu", "mr", link]), expected);
        assert_eq!(which(&["revu", "pr", "list"]), Some(Which::List));
        assert_eq!(which(&["revu", "pr"]), None);
        assert!(Cli::try_parse_from(["revu", "pr", "main"]).is_err());
    }
}
