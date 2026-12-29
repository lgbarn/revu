//! revu — a fast, memory-safe terminal diff and code-review tool.
//!
//! `main` parses the CLI (`cli`), loads the diff a subcommand names (`source`),
//! and reviews it interactively (`app`). The commands for coding agents (`agent`)
//! need no terminal.

mod agent;
mod app;
mod blame;
mod cells;
mod cli;
mod comments;
mod config;
mod diff;
mod expand;
mod fold;
mod forge;
mod github;
mod gitlab;
mod highlight;
mod live;
mod open_window;
mod osc;
mod overview;
mod pager;
mod picker;
mod render;
mod requests;
mod search;
mod skill;
mod source;
mod state;
mod store;
mod theme;
mod tui;
mod vcs;
mod worddiff;

use clap::Parser;

use cli::{with_link, Cli, Command, DiffArgs, StashCmd, Which};
use config::ConfigOverrides;
use forge::PrRef;

fn main() {
    if let Err(e) = run() {
        // Clean single-line error to stderr, non-zero exit. `{e:#}` includes the
        // anyhow context chain (e.g. "not a git repository"). It may quote file names
        // and config from the repository, so no escape sequence gets through.
        eprintln!("revu: {}", comments::printable_lines(&format!("{e:#}")));
        std::process::exit(1);
    }
}

fn run() -> anyhow::Result<()> {
    let command = Cli::parse_from(with_link(std::env::args_os().collect())).command;
    // Not where git runs revu, maybe once for each file.
    let by_git = matches!(
        command,
        Some(Command::Pager { .. } | Command::Difftool { .. })
    );
    if !by_git && !matches!(command, Some(Command::Setup)) {
        skill::refresh();
    }
    let Some(command) = command else {
        let args = source::default_args()?;
        return source::load_args(&args)?.review(&ConfigOverrides::default());
    };
    match command {
        Command::Diff { what, display } => {
            source::load_diff(what)?.review(&display.into_overrides())
        }
        Command::Pr { which, display } => {
            let overrides = display.into_overrides();
            let current = || forge::current_number().ok().map(PrRef::Number);
            let one = match which {
                Some(Which::List) => None,
                Some(Which::One(one)) => Some(one),
                // No pull request, or none that can be found. If that is because
                // of the connection, the list says why.
                None => current(),
            };
            match one {
                Some(one) => source::load_pr(one)?.review(&overrides),
                None => picker::run(&overrides),
            }
        }
        Command::Ask { wait, what } => agent::run_ask(what, wait),
        Command::Reply { id, text } => agent::run_reply(id, text),
        Command::Note {
            place,
            text,
            pr,
            diff,
        } => {
            let what = DiffArgs {
                pr,
                targets: diff.into_iter().collect(),
                ..DiffArgs::default()
            };
            agent::run_note(place, text, what)
        }
        Command::Changes(what) => agent::run_changes(what),
        Command::Comments => agent::run_comments(),
        Command::Setup => skill::run_setup(),
        Command::Show { reff, display } => {
            source::load_show(reff)?.review(&display.into_overrides())
        }
        Command::Stash {
            cmd: StashCmd::Show { reff, display },
        } => source::load_stash(reff)?.review(&display.into_overrides()),
        Command::Difftool {
            left,
            right,
            path,
            display,
        } => source::load_difftool(left, right, path)?.review(&display.into_overrides()),
        Command::Pager { display } => pager::run_pager(display.into_overrides()),
        Command::Patch { file, display } => pager::run_patch(file, display.into_overrides()),
    }
}
