# AGENTS.md

## Agent skills

### Issue tracker

Issues and PRDs live in the repo's GitHub Issues, managed via the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

Default vocabulary: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: one `CONTEXT.md` + `docs/adr/` at the repo root, created when first
needed (neither exists yet). See `docs/agents/domain.md`.

## Architecture

revu is a single Rust binary: a terminal diff/review tool. Data flows
`git / gh / glab / file / stdin -> parse -> model -> render -> ratatui`. Source modules
(`src/`):

| Module | Role |
|--------|------|
| `main.rs` | Entry point; parses CLI, loads the diff with `source.rs` and reviews it, or runs a `pager::run_*`, `agent::run_*`, or `skill::run_setup`. |
| `cli.rs` | clap command/arg defs (`diff`, `pr`, `show`, `stash`, `difftool`, `pager`, `patch`, and for agents `ask`, `reply`, `changes`, `note`, `comments`, `setup`). |
| `source.rs` | Loads what is reviewed: picks the default diff, splits revisions from paths, and names the saved review (`ReviewTarget`) it belongs to. |
| `app.rs` | Terminal setup + the interactive review loop (`run_loop`): keys, mouse, search prompt, help, theme selector, background live refresh, open-in-editor, sending comments. Hottest file. |
| `render.rs` | Pure `DiffModel` -> styled rows; `stack` (unified), `split` (side-by-side), and `vertical` (old above new) layouts. `render_layout` lays out the whole diff uncolored; `highlight_file` colors only the files on screen. Rows keep the whole text of their lines. |
| `cells.rs` | Draws the rows on screen: wraps or cuts each cell to its width. Every cut gets a mark, so that a long line cannot hide code. |
| `diff.rs` | Pure unified-diff parser (ANSI-aware, including combined merge diffs and file status/mode headers); text in, `DiffModel` out. Reads a patch the way `git apply` does, so that a crafted one cannot pass for something else, and keeps the rest as text. |
| `fold.rs` | Collapsible "N unchanged lines" fold computation, and which folds stay open on a refresh. |
| `expand.rs` | The unchanged lines that a diff leaves out: notices them, and for a pull request counts them and puts them in once the file is loaded. |
| `worddiff.rs` | Intra-line word-level emphasis on modified lines. |
| `highlight.rs` | syntect syntax highlighting (pure-Rust fancy-regex engine) with `two-face`'s syntax definitions. |
| `comments.rs` | Comment threads, suggested edits, and reviewed marks: anchoring to a diff line, following it across a refresh, plain-text export. `render.rs` shows them; `app.rs` owns the cursor, the prompt, and delivery. |
| `store.rs` | Saved reviews in `<git dir>/revu/`, and the lock files by which the reviewer's revu and an agent's `revu ask` notice each other. No server. |
| `agent.rs` | The commands a coding agent runs. |
| `skill.rs` | `revu setup`: installs `skill.md` for coding agents, and replaces an unedited older copy when revu runs. Keep `skill.md` in step with `agent.rs`. |
| `open_window.rs` | Opens revu in a new pane or window for `revu ask`. |
| `forge.rs` | Pull and merge requests: finds the host from the git remote or a link, runs `gh` or `glab`, refuses to submit when the request changed. |
| `github.rs` / `gitlab.rs` | What differs per host: fetching the diff, its files, and its discussion, and submitting a review. |
| `requests.rs` / `picker.rs` | The list behind `revu pr`: what waits for the user's review and what is open here / the screen to choose one. |
| `overview.rs` | A pull request's description, checks, and discussion: cleans what others wrote and lays it out. |
| `search.rs` | In-diff text search over the rendered lines. |
| `blame.rs` | `git blame --porcelain` parsing for the blame gutter. |
| `live.rs` | Which diff sources can be reloaded, and which refresh live by default. |
| `osc.rs` | OSC 52 clipboard copy of selected lines and comments. tmux drops that by default, so inside tmux the text also goes to `tmux load-buffer -w`. |
| `theme.rs` | Theme catalog, custom-theme parsing, terminal light/dark detection. |
| `config.rs` | Layered config (global + repo-local TOML) + CLI overrides. The repo-local file cannot set colors, because it may be a stranger's. |
| `state.rs` | View-state (`state.json`) persistence across runs, for what no config file sets. |
| `pager.rs` | `pager`/`patch` entrypoints; stdin/tty + plain-text pager fallback. |
| `vcs/mod.rs` | `VcsAdapter` trait + `DiffOptions`. |
| `vcs/git.rs` | Git implementation (shells out via argv, never a shell). `patch_args` pins the output format so the user's git config cannot change it, and git's colors are taken out here. Adds what git leaves out: new files, new links to folders, and repositories in the repository. |
| `vcs/uncover.rs` | Puts back the text of files that git calls binary but a person can read. |
| `tui.rs` | The parts of ratatui that revu uses, from its smaller crates. |

Modules keep their tests in an inline `#[cfg(test)]` block; `render.rs`/`app.rs` also have
insta snapshot tests in `src/snapshots/`. `tests/supply_chain.rs` fails CI if a
network/telemetry crate enters the dependency tree. `tests/terminal.rs` runs the real
binary in a pseudo-terminal; add a test there when you change a key, a mouse action, or a
command in `app.rs`, `pager.rs`, or `main.rs`.

## Development

Run the same checks CI runs:

```sh
just check    # fmt + clippy (-D warnings) + tests + crate budget
# or directly:
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets

# CI also runs these, which `just check` does not:
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps
just audit    # cargo-deny + cargo-audit; skips a tool that is not installed
```

CI runs the tests on Linux and macOS; the other checks run on Linux only.
`CONTRIBUTING.md` lists the terminal behavior to verify manually, and which documents
to update with a change: `CHANGELOG.md`, `README.md`, `HELP` in `app.rs`, `skill.md`,
and this file.

New dependencies need a written justification (see the rationale comments in
`Cargo.toml`); a CI job enforces a hard transitive-crate budget. `audit.yml` checks the
dependencies again every week and opens an issue when it finds a vulnerability.

A `v*` tag publishes a release, and a published release cannot be changed. "Releasing"
in `README.md` has the steps. `release.yml` runs only then, so try a change to it
beforehand, in a temporary copy that publishes nothing.
