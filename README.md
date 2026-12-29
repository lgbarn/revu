# revu

[![CI](https://github.com/lgbarn/revu/actions/workflows/ci.yml/badge.svg)](https://github.com/lgbarn/revu/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/lgbarn/revu)](https://github.com/lgbarn/revu/releases/latest)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](#license)

A fast, memory-safe **terminal diff and code-review tool** in Rust, shipped as a
single static binary with no runtime.

```sh
revu           # review what you changed, comment on lines
revu setup     # once: your coding agent can now ask you for a review with /revu
```

## Why revu

revu is a review-first terminal diff viewer that is easy to install, audit, and
trust:

- **No npm, no runtime** — one static binary per platform, nothing to install
  alongside it.
- **Memory safety, no C in the core** — pure-Rust throughout, including syntax
  highlighting (`syntect` on the `fancy-regex` engine, not oniguruma).
- **A small, auditable dependency tree** — enforced in CI with `cargo-deny`,
  `cargo-audit`, and a hard transitive-crate budget. New dependencies need a
  written justification.
- **No telemetry, ever** — revu makes zero network calls. There is no update
  check and no analytics.

## Features

- **Review anything**: the working tree, staged changes, a branch or revision
  range, a commit, a stash, a merge, a patch file, or two arbitrary files. `show` and `stash show` display the commit
  metadata header (hash, author, date, message) above the diff.
- **Drop-in git pager**: set `revu pager` as git's `core.pager` and every
  `git diff` / `git show` opens in revu; non-diff output falls back to your
  plain-text pager.
- **Side-by-side, unified, or top/bottom**: `--mode split`, `stack`, `vertical`
  (old block above new), or `auto` (responsive to terminal width); cycle live
  with `m`.
- **Syntax highlighting** for the languages `bat` supports, plus **intra-line word-diff** emphasis and
  **moved-line** coloring (via git's `--color-moved`).
- **File sidebar** with git status letters and add/remove counts; move with the
  keyboard or click a file.
- **Fast on large diffs**: only the files on screen are highlighted, and live
  refresh runs in the background.
- **Works with coding agents**: your agent opens the review, waits for your
  comments, acts on them, and answers next to them
  (see [Reviewing with a coding agent](#reviewing-with-a-coding-agent)).
- **Comments** on a line, a range, or the whole change, kept between sessions
  (see [Comments](#comments)).
- **Reviewed marks**: `R` folds a file away until it changes again.
- **Pull and merge requests**, on GitHub and GitLab with the same commands: `revu pr`
  shows the description, the checks, and the discussion with the diff, and `S` submits
  your comments, an approval, or a request for changes.
- **Search, blame, and reload**: in-diff search (`/`), an optional `git blame`
  gutter (`B`, unified layout), and reload-from-source (`r`).
- **12 built-in themes** + custom TOML themes + automatic light/dark detection,
  switchable live from a theme picker.
- **Configurable** via `~/.config/revu/config.toml` and a repo-local
  `.revu/config.toml`. View toggles persist between runs.
- **Good terminal citizen**: clean `Ctrl-Z` suspend/resume, `Ctrl-C` exit, and
  open-in-`$EDITOR` at the line you are reading.

## Install

revu is a single static binary with no runtime and no npm package.

### Homebrew

```sh
brew install lgbarn/tap/revu
```

### Prebuilt binaries

Download the archive for your platform from the
[latest release](https://github.com/lgbarn/revu/releases/latest) — static musl
Linux (x86_64, aarch64) and macOS (Intel, Apple Silicon) — unpack it, and put
`revu` on your `PATH`.

For every release after 0.5.2, each archive comes with a signed record of the commit and the
workflow that built it. The [GitHub CLI](https://cli.github.com) checks it:

```sh
gh attestation verify revu-*.tar.gz --repo lgbarn/revu
```

### From source

```sh
cargo install --git https://github.com/lgbarn/revu
```

(Once revu is published to crates.io, `cargo install revu` and
`cargo binstall revu` will also work.)

## Usage

```sh
revu                          # uncommitted changes, else this branch, else HEAD
revu diff                     # unstaged and untracked changes
revu diff --staged            # only staged changes
revu diff main                # working tree against a branch
revu diff main...HEAD         # what this branch changed, as in a pull request
revu diff v1.0 v1.1           # between two revisions
revu diff -- src/             # scope to a path
revu diff old.txt new.txt     # compare two arbitrary files
revu pr                       # this branch's pull or merge request
revu pr 123                   # number 123 (`revu mr` does the same)
revu show                     # review HEAD
revu show <commit>            # review a specific commit
revu stash show               # review the latest stash
revu patch changes.patch      # review a patch file
git diff | revu patch -       # review a piped diff
```

An argument that is both a path and a revision is read as the path; write
`refs/heads/<name>` for the branch. Arguments after `--` are always paths.

### Use as git's pager

```sh
git config --global core.pager "revu pager"
# now `git diff`, `git show`, `git log -p` all open in revu
```

`revu difftool <local> <remote>` is also wired for `git difftool`.

### Reviewing with a coding agent

Run `revu setup` once. It installs a skill for Claude Code, Codex, and other
agents that read `~/.agents/skills`. After an upgrade, revu updates that skill by itself
the next time it runs, unless you edited it or the new one needs more permissions. Then, in a new agent session:

1. Type `/revu` (Codex: `$revu`), or ask to review the changes. revu opens next
   to the agent, in a pane of tmux, Zellij, kitty (with remote control on),
   WezTerm, iTerm2, or Ghostty 1.3+, else in a Terminal window on a Mac.
2. Comment on lines and press `S`, or `q` to send and quit. The agent gets your
   comments at once; there is nothing to copy.
3. The agent makes the changes. If revu is still open, the diff updates and the
   agent's answers appear under your comments. Reply with `Enter`, or press `q`.

**Let the agent look first.** Type `/revu check`, and the agent reviews the changes
itself before it opens revu, at the first of its findings. Each is on the line it is
about, and `.` goes to the next one. Press `f` to have it fixed, `x` to dismiss it, or `Enter` to answer
in your own words, then `S`. The agent changes only what you answered. `F` hides the
findings. It never does this unless you ask.

You can also start from your side: run `revu`, comment, quit, and tell the agent
to run `revu ask`. That works without `revu setup` and with any agent that can run
a command, because `revu ask` prints what to do next. With no agent waiting, `S`
also copies the comments, ready to paste.

What the agent runs:

| Command | Action |
| --- | --- |
| `revu ask [DIFF]` | open the review if needed, wait, and print the comments |
| `revu ask --wait [DIFF]` | the same, but wait for you to open it |
| `revu reply <N> <TEXT>` | answer comment `N` |
| `revu changes [DIFF]` | print the changes with line numbers, to review them |
| `revu note <PATH>:<LINE> <TEXT>` | leave a note on a changed line |
| `revu note < FILE` | leave a review: one `PATH:LINE TEXT` per line |
| `revu comments` | print every comment and answer |

`DIFF` is what `revu diff` takes, such as `main...HEAD` or `--pr 12`. The text can
also come from stdin. There is no server: both sides read and write
`.git/revu/reviews.json`. An agent in a sandbox has to run revu outside of it, to
write there and to open a window.

### Comments

Press `a` to put a cursor on the first change in view (or click a line), move it
with `j` / `k`, and press `Enter` to write a comment. It appears below its line.
`v` starts a range of lines instead, and `A` comments on the change as a whole.
`Enter` on a commented line edits the comment, or replies once an agent has read
it. `x` deletes it with its replies, and `Esc` puts the cursor away. In the split
layout, `Left` / `Right` choose the old or new side.

Quitting prints your new comments, `y` copies all of them to the clipboard at any
time, and `--comments <FILE>` saves the new ones to a file on exit instead:

```text
src/app.rs:42
> let total = 0;
Rename this to `count`.

src/app.rs:57 (removed line)
> validate(&input)?;
Why was this check dropped?
```

- A comment follows its line through a refresh. If the line is changed or gone,
  the comment moves to the nearest line left, marked outdated, and the export
  says `no longer in the diff`.
- Comments are kept in the git directory, separately for uncommitted changes, each
  range, each commit, and each PR. One goes away when the agent has answered it and
  you quit, or when you review again after its change was committed or undone.
- Comments on a stash, a patch file, two arbitrary files, or a piped diff last for
  one session.
- A comment on a line that is folded away is hidden with it, but still exported.

### Pull and merge requests

`revu pr` opens the current branch's pull request, or merge request on GitLab.
`revu mr` is the same command, so either word works on either host. Press `S` to
choose where your comments go: to your agent, or to the host as plain comments, with
an approval, or with a request for changes. Nothing is posted until you choose. If
new commits arrived since you opened it, revu refuses; press `r` to load them.

Above the diff are the title, the checks (failed ones by name), the description, and
the comments on the whole request. Other people's comments on a line are below that
line, each with its author, such as `@dana`; resolved ones take one row. `.` and `,` go
to those too. They are not passed on to your agent.

As in a local diff, `o`, `O`, or a click opens the unchanged code between the changes.
revu then loads that file from your clone, or from the host if you have not fetched the
commit. Files over 1 MB are not loaded. GitHub accepts comments only on lines of its own diff, so one on a line further
away is submitted in the text of the review, with its place.

revu looks at the git remote to know the host, also when your company runs its own.
It works through that host's command line tool, where you sign in once:

| Host | Tool | Sign in |
| --- | --- | --- |
| GitHub | [`gh`](https://cli.github.com) | `gh auth login` |
| GitLab 16.4 or newer | [`glab`](https://docs.gitlab.com/cli/) | `glab auth login --hostname <your GitLab>` |

If the tool is missing or not signed in, revu prints the command to run.

### Options

Run `revu --help` or `revu <command> --help` for the authoritative list; this is
the full surface.

Global (work anywhere):

| Flag | Description |
| --- | --- |
| `-h`, `--help` | Print help for revu or a subcommand |
| `-V`, `--version` | Print the version and exit |

`diff` and `ask` additionally accept:

| Flag | Description |
| --- | --- |
| `--staged` (alias `--cached`) | Review only staged changes |
| `--exclude-untracked` | Omit untracked files from the working-tree review |
| `--pr <N>` (alias `--mr`) | The same as `revu pr <N>` (no in-process network; needs `gh` or `glab`) |

Display flags — override the config file, and are accepted by `diff`, `pr`, `show`,
`stash show`, `difftool`, `pager`, and `patch`:

| Flag | Description |
| --- | --- |
| `--theme <THEME>` | Color theme (e.g. `auto`, `dracula`, `github-dark`) |
| `--mode <MODE>` | Layout: `auto` (width-responsive), `split`, `stack`/`unified`, or `vertical` (old above new) |
| `--line-numbers` / `--no-line-numbers` | Show / hide the line-number gutter |
| `--wrap` / `--no-wrap` | Wrap / truncate long lines |
| `--hunk-headers` / `--no-hunk-headers` | Show / hide `@@` hunk headers |
| `--live` / `--no-live` | Enable / disable automatic refresh for reloadable sources |
| `--comments <FILE>` | Save new comments to `<FILE>` on exit, replacing its contents (empty when there are none) |

Each display flag except `--comments` mirrors a key in `config.toml` (see [Configuration](#configuration));
the CLI flag wins when both are set.

## Keybindings

| Key | Action | Key | Action |
| --- | --- | --- | --- |
| `j` / `k`, arrows | scroll | `s` | toggle sidebar |
| `Space` / `PgUp` | page down / up | `Tab` / `[` `]` | next / prev file |
| `d` / `u` | half page down / up | `{` / `}` | prev / next hunk |
| `g` / `G` | top / bottom | `Left` / `Right` | scroll horizontally |
| `/`, then `n` / `N` | search; next / prev match | `m` | cycle layout (auto/split/stack/vertical) |
| `n` | line numbers | `t` | theme picker |
| `w` | line wrap | `e` | open file in `$EDITOR` |
| `H` | hunk headers | `r` | reload diff from source |
| `c` | collapse all context | `B` | blame gutter (unified layout) |
| `L` | toggle live refresh | `y` | copy all comments (OSC52) |
| `a` | comment on a line | `x` | delete the comment at the cursor |
| `v` | comment on a range of lines | `A` | comment on the whole change |
| `.` / `,` | next / previous comment | `F` | hide / show the agent's findings |
| `f` | have the finding at the cursor fixed | | |
| `S` | send comments (agent, GitHub, GitLab) | `R` | mark the file reviewed / not |
| `o` / `Enter` | toggle first fold on screen | `O` / `C` | expand / collapse all folds |
| mouse wheel | scroll | drag | select lines; release copies (OSC52) |
| click a file | jump to it | click a fold | toggle it |
| click a line | put the comment cursor on it | | |
| `?` | help | `Ctrl-Z` | suspend (resume with `fg`) |
| `q` / `Esc` / `Ctrl-C` | quit | | |

## Configuration

`~/.config/revu/config.toml` (global) and `.revu/config.toml` (per repo), merged
with CLI flags taking precedence:

```toml
theme = "auto"          # "auto", or any built-in / custom theme name
mode = "auto"           # "auto", "split", "stack" (default), "vertical"
line_numbers = true
wrap_lines = false
hunk_headers = true
transparent_background = false   # true: use the terminal's background, not the theme's
live = true              # automatic refresh for working-tree/staged diffs
live_interval_ms = 1000  # refresh interval; minimum 250 ms

[custom_theme]          # optional: override a base theme
base = "dracula"
add = "#9ece6a"
remove = "#f7768e"

[custom_theme.syntax]
keyword = "#bb9af7"
string = "#9ece6a"
```

Themes: `github-light`, `github-dark`, `catppuccin-mocha`, `dracula`, `nord`,
`tokyo-night`, `gruvbox-dark`, `gruvbox-light`, `solarized-dark`,
`solarized-light`, `monokai`, `one-dark`.

`transparent_background = true` drops the add/remove row tints so the terminal's
own background shows through (the `+`/`-` foreground colors and the change-bar
still mark changes). The `vcs` (string) key is accepted but **not yet applied**
— only `git` is supported today, so setting it has no effect yet.

## Status

The full review feature set is implemented and tested. revu is young; issues
and PRs welcome. See [CHANGELOG.md](CHANGELOG.md) for the release history and
[SECURITY.md](SECURITY.md) to report a vulnerability.

## Releasing

Pushing a `v*` tag triggers the release workflow, which:

1. runs every CI check on the tagged commit and stops there if one fails,
2. builds static binaries for all four targets,
3. signs a record of where they were built, and publishes the GitHub Release with
   all of them at once and this version's section of `CHANGELOG.md` as the notes, and
4. regenerates the Homebrew formula (from `packaging/homebrew/revu.rb`) with the
   new version + checksums and pushes it to the tap — so `brew upgrade` just
   works, no manual formula edits.

```sh
# bump version in Cargo.toml and date the changelog section first, then:
git tag -a vX.Y.Z -m "revu vX.Y.Z" && git push origin vX.Y.Z
```

**One-time setup for the auto-tap-update** (step 4): the release runs in this
repo and the default token can't write to the separate tap repo, so add a
cross-repo token once:

1. Create a fine-grained PAT with **Contents: read and write** scoped to
   `lgbarn/homebrew-tap`.
2. In this repo's settings, under **Environments**, open or create `homebrew` and
   let only tags that match `v*` deploy to it. No other branch or tag can then
   read its secrets.
3. Store the token in that environment, not as a repository secret:
   ```sh
   gh secret set HOMEBREW_TAP_TOKEN --env homebrew --repo lgbarn/revu
   ```

Without the secret the release still publishes binaries; only the tap update is
skipped (with a warning).

If a release fails halfway, re-run its failed jobs: nothing is public until every
binary is there. A published release is final, so a mistake in one needs a new
version. A weekly workflow checks the dependencies for new vulnerabilities and
opens an issue when it finds one.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your
option.
