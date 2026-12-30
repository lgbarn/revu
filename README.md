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

- **No npm, no runtime**: one binary per platform, nothing to install alongside
  it but the `git` you already have.
- **Memory safety, no C**: pure Rust throughout, including syntax highlighting
  (`syntect` on the `fancy-regex` engine, not oniguruma).
- **A small, auditable dependency tree**, enforced in CI with `cargo-deny`,
  `cargo-audit`, and a hard limit on the number of crates. New dependencies need
  a written justification.
- **No telemetry, ever**: revu makes no network calls itself, not even to check
  for updates. Only pull and merge requests go online, through the `gh` or `glab`
  that you are signed in with.
- **Nothing hidden**: characters that could disguise code are spelled out, such as
  `<U+202E>`, and a line that goes past the edge of the window is marked there. If a
  repository makes git treat source code as binary or ignore a submodule, revu shows
  the change anyway, or warns you where it cannot.

## Features

- **Review anything**: the working tree, staged changes, a branch or revision
  range, a commit, a stash, a merge, a patch file, or two arbitrary files. `show`
  and `stash show` put the hash, author, date, and message above the diff.
- **Drop-in git pager**: with `revu pager` as git's `core.pager`, `git diff`,
  `git show`, and `git log -p` open in revu. Everything else goes to your
  plain-text pager.
- **Side-by-side, unified, or top/bottom**: `split`, `stack`, `vertical` (old
  block above new), or `auto`, which picks by the width of the terminal. `m`
  switches between them.
- **Syntax highlighting** for the languages `bat` supports, plus **intra-line
  word-diff** emphasis and **moved-line** coloring (git's `--color-moved`).
- **File sidebar** with git status letters and add/remove counts; move with the
  keyboard or click a file.
- **Folding**: long unchanged stretches start folded, and so do lockfiles,
  minified bundles, source maps, and common generated code. `o` or a click opens
  a fold.
- **Live refresh**: a review of uncommitted changes follows your edits by itself.
- **Fast on large diffs**: only the files on screen are highlighted, and live
  refresh runs in the background.
- **Works with coding agents**: your agent opens the review, waits for your
  comments, acts on them, and answers next to them
  (see [Reviewing with a coding agent](#reviewing-with-a-coding-agent)).
- **Comments and suggested edits** on a line, a range, or the whole change, kept between
  sessions
  (see [Comments](#comments)).
- **Reviewed marks**: `R` folds a file away until it changes again.
- **Pull and merge requests**, on GitHub and GitLab with the same commands:
  `revu pr` lists what waits for your review, shows the description, the checks, and the discussion with the diff,
  and `S` submits your comments, an approval, or a request for changes
  (see [Pull and merge requests](#pull-and-merge-requests)).
- **Search, blame, and reload**: in-diff search (`/`), an optional `git blame`
  gutter (`B`, unified layout), and reload-from-source (`r`).
- **12 built-in themes**, custom colors, and automatic light/dark detection, with
  a theme picker (`t`).
- **Configurable** for all repositories and for one
  (see [Configuration](#configuration)).
- **Good terminal citizen**: clean `Ctrl-Z` suspend/resume, `Ctrl-C` exit, and
  open-in-`$EDITOR` at the line you are reading.

## Install

revu runs on Linux and macOS, on x86_64 and ARM. It needs `git`. Pull and merge
requests also need [`gh`](https://cli.github.com) or
[`glab`](https://docs.gitlab.com/cli/).

### Homebrew

```sh
brew install lgbarn/tap/revu
```

### Prebuilt binaries

Download the archive for your platform from the
[latest release](https://github.com/lgbarn/revu/releases/latest), unpack it, and
put `revu` on your `PATH`. The Linux binaries are static (musl), so they run on any
distribution. The macOS ones are not notarized by Apple, so macOS may refuse to run
one that you downloaded with a browser; Homebrew avoids that.

From 0.6.0 on, each archive comes with a signed record of the commit and the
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
revu pr                       # this branch's pull or merge request, else the list
revu pr list                  # the ones that wait for your review
revu pr 123                   # number 123 (`revu mr` does the same)
revu https://...              # the one with this link, from any directory
revu show                     # review HEAD
revu show <commit>            # review a specific commit
revu stash show               # review the latest stash
revu patch changes.patch      # review a patch file
git diff | revu patch -       # review a piped diff
```

A patch shows the files that `git apply` would change. If it has other names for a file
too, the title has them all, such as `docs/a.md → src/main.rs`, and the last one counts.
Lines that are not part of any file show as text.

An argument that is both a path and a revision is read as the path; write
`refs/heads/<name>` for the branch. Arguments after `--` are always paths.

A review of uncommitted changes refreshes by itself while files change. So does one
of two files, once you press `L` or pass `--live`. For everything else, `r` loads
the diff again.

A submodule is one entry, with its old and new commit, and so is a new folder that is a
git repository of its own. To see their files, run revu inside them. `.gitmodules` can
tell git to ignore changes to a submodule, but revu shows them, unless your own
`diff.ignoreSubmodules` says otherwise.

### Use as git's pager

```sh
git config --global core.pager "revu pager"
# now `git diff`, `git show`, `git log -p` all open in revu
```

Output that is not a diff, such as `git log --oneline`, goes to `$REVU_TEXT_PAGER`,
else `$PAGER`, else `less -R`. If a command still opens in another pager, your git
config has a `pager.diff`, `pager.show`, or `pager.log` for it, which wins over
`core.pager`.

Here revu shows what git prints. That has no untracked files, and no submodules that
`.gitmodules` tells git to ignore. `revu diff` has both.

### Use with `git difftool`

```sh
git config --global diff.tool revu
git config --global difftool.revu.cmd 'revu difftool "$LOCAL" "$REMOTE" "$MERGED"'
git config --global difftool.prompt false   # optional: do not ask before each file
```

`git difftool` opens the changed files one after the other. To see them all in one
review, use `revu diff`, which takes the same revisions and paths.

### Reviewing with a coding agent

Run `revu setup` once. It installs a skill for Claude Code, Codex, and other
agents that read `~/.agents/skills`. After an upgrade, revu updates that skill by
itself the next time it runs, unless you edited it or the new one needs more
permissions. Then, in a new agent session:

1. Type `/revu` (Codex: `$revu`), or ask to review the changes. revu opens next to
   the agent, in a pane of tmux, Zellij, kitty (with remote control on), or
   WezTerm, and on a Mac also of iTerm2 or Ghostty 1.3+, else in a Terminal window.
   Anywhere else, the agent asks you to run `revu` in another terminal.
2. Comment on lines and press `S`, or `q` to send and quit. The agent gets your
   comments at once; there is nothing to copy.
3. The agent makes the changes. If revu is still open, the diff updates and the
   agent's answers appear under your comments. Reply with `Enter`, or press `q`.

**Let the agent look first.** Type `/revu check`, and the agent reviews the changes
itself before it opens revu, at the first of its findings. Each is on the line it is
about, and `.` goes to the next one. Press `f` to have it fixed, `x` to dismiss it,
or `Enter` to answer in your own words, then `S`. The agent changes only what you
answered. `F` hides the findings. It never does this unless you ask.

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
| `revu note <PATH>:<LINE> <TEXT>` | leave a note on a changed line (`<PATH>:-<LINE>` for a removed one) |
| `revu note < FILE` | leave a review: one `PATH:LINE TEXT` per line |
| `revu comments` | print every comment and answer |

`DIFF` is what `revu diff` takes, such as `main...HEAD` or `--pr 12`; for `revu note`,
write `--diff main...HEAD` or `--pr 12`. Without it, they use the review that is open,
else what plain `revu` would show. The text can also come from stdin.

There is no server: both sides read and write `.git/revu/reviews.json`. An agent in a
sandbox has to run revu outside of it, to write there and to open a window.

### Comments

Press `a` to put a cursor on the first change in view (or click a line), move it
with `j` / `k`, and press `Enter` to write a comment. It appears below its line.
`v` starts a range of lines instead, and `A` comments on the change as a whole.
`Enter` on a commented line edits the comment, or replies once an agent has read
it. `x` deletes it with its replies, and `Esc` puts the cursor away. In the split
layout, `Left` / `Right` choose the old or new side. `Ctrl-J` starts a new line in a
comment.

**To suggest an edit**, press `E` on a line, or on a range from `v`. The lines open in
your editor: change them, save, and close it. The edit shows below the lines, and
`Enter` adds words to it. On GitHub and GitLab the author gets a suggestion to apply
with a click; an agent gets the new code. An empty file means: delete the lines. Removed
lines cannot be edited, nor can lines with hidden characters.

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

If the branch has none, `revu pr` shows a list instead, and `revu pr list` always does:
first what waits for your review in any repository, then what else is open in this one.
On GitLab, the first part also has what others assigned to you, and leaves out what you
have reviewed. Press `Enter` or click to open one, and `q` to come back to the list.

A link opens too, whichever page of the request it leads to: paste it into the list, or
run `revu <link>`. That needs no clone. In another repository's request, `e` and blame
have no files to work with.

Above the diff are the title, the checks (failed ones by name), the description, and
the comments on the whole request. Other people's comments on a line are below that
line, each with its author, such as `@dana`; resolved ones take one row. `.` and `,`
go to those too. They are not passed on to your agent.

As in a local diff, `o`, `O`, or a click opens the unchanged code between the
changes. revu then loads that file from your clone, or from the host if you have not
fetched the commit. Files over 1 MB are not loaded. GitHub accepts comments only on
lines of its own diff, so one on a line further away is submitted in the text of the
review, with its place.

revu looks at the git remote to know the host, also when your company runs its own.
It works through that host's command line tool, where you sign in once:

| Host | Tool | Sign in |
| --- | --- | --- |
| GitHub | [`gh`](https://cli.github.com) | `gh auth login` |
| GitLab 16.4 or newer | [`glab`](https://docs.gitlab.com/cli/) | `glab auth login --hostname <your GitLab>` |

If the tool is missing or not signed in, revu prints the command to run.

### Options

`revu --help` and `revu <command> --help` list every command and flag. `-V` or
`--version` prints the version.

What to compare, for `diff`, `ask`, and `changes`:

| Flag | Description |
| --- | --- |
| `--staged` (alias `--cached`) | Only staged changes |
| `--exclude-untracked` | Leave out untracked files |
| `--pr <N or link>` (alias `--mr`) | The same as `revu pr <N or link>` |

How to show it, for `diff`, `pr`, `show`, `stash show`, `difftool`, `pager`, and
`patch`:

| Flag | Description |
| --- | --- |
| `--theme <THEME>` | Color theme: `auto` or a [built-in one](#themes) |
| `--mode <MODE>` | Layout: `auto` (split in a wide terminal, else stack), `split`, `stack` (or `unified`), or `vertical` (old above new) |
| `--line-numbers` / `--no-line-numbers` | Show / hide the line-number gutter |
| `--wrap` / `--no-wrap` | Wrap long lines / cut them at the edge, marked with `›` |
| `--hunk-headers` / `--no-hunk-headers` | Show / hide `@@` hunk headers; without them, `⋮` marks where lines are left out |
| `--live` / `--no-live` | Refresh the diff by itself / only with `r` |
| `--comments <FILE>` | Save new comments to `<FILE>` on exit, replacing its contents (empty when there are none) |

Each of these except `--comments` has a key in [`config.toml`](#configuration), and
the flag wins. Plain `revu` and `revu ask` take none of them and use your
configuration.

## Keybindings

`?` shows this list in revu.

**Move**

| Key | Action |
| --- | --- |
| `j` / `k`, `Down` / `Up`, mouse wheel | scroll |
| `Space` or `PgDn` / `PgUp` | page down / up |
| `d` / `u` | half a page down / up |
| `g` or `Home` / `G` or `End` | top / bottom |
| `Left` / `Right` | scroll sideways to the rest of lines that are cut at `‹` or `›` |
| `Tab` or `]` / `Shift-Tab` or `[` | next / previous file |
| `}` / `{` | next / previous hunk |
| `/`, then `n` / `N` | search, then next / previous match; `Esc` ends the search |
| click a file | jump to it |

**View**

| Key | Action |
| --- | --- |
| `m` | switch the layout: auto, split, stack, vertical |
| `o` or `Enter`, or click a fold | open or close the first fold on screen, or the clicked one |
| `O` / `C` | open / close all folds |
| `c` | hide or show all unchanged lines |
| `s` | sidebar |
| `n` | line numbers |
| `w` | wrap long lines |
| `H` | hunk headers |
| `B` | blame gutter (unified layout, without wrapping) |
| `t` | theme picker: `j` / `k` to move, `Enter` to apply, `Esc` to cancel |
| `L` | live refresh |
| `r` | load the diff again |

**Comment and review**

| Key | Action |
| --- | --- |
| `a`, or click a line | put the cursor on a line; then `j` / `k` move it |
| `v` | the same, for a range of lines |
| `E` | suggest an edit of the line or the range, in your editor |
| `Enter` | at the cursor: write, edit, or reply |
| `x` | at the cursor: delete the comment, or dismiss the agent's finding |
| `f` | at the cursor: have the agent's finding fixed |
| `Left` / `Right` | at the cursor: old / new side in the split layout |
| `Esc` | put the cursor away |
| `A` | comment on the whole change |
| `.` / `,` | next / previous comment |
| `F` | hide or show the agent's findings |
| `R` | mark the file reviewed and go to the next one, or take the mark back |
| `S` | send the comments to the agent, GitHub, or GitLab |
| `y` | copy all comments |

While you write, `Enter` saves, `Ctrl-J` starts a new line, `Esc` cancels, `Ctrl-W`
deletes a word, and `Ctrl-U` deletes everything.

**Other**

| Key | Action |
| --- | --- |
| `e` | open the file in your editor, at this line |
| drag | select lines; releasing copies them (without wrapping) |
| `?` | help |
| `Ctrl-Z` | suspend (resume with `fg`) |
| `q`, `Esc`, or `Ctrl-C` | quit |

Copying uses OSC 52, so it also works over SSH, in terminals that support it. It works
inside tmux too: revu hands the text to tmux, which puts it on the clipboard and keeps
it as its newest buffer.

revu cannot do that when it runs on a server that you reached over SSH from inside tmux.
That tmux drops OSC 52 unless you put `set -s set-clipboard on` in `~/.tmux.conf` on your
own computer. Every program in it can then set the clipboard, and also read what was last
copied in tmux. In tmux 3.7 or newer, `set -s get-clipboard off` stops the reading.

## Configuration

revu reads `~/.config/revu/config.toml`, then `.revu/config.toml` at the root of the
repository, which wins where both set a key. Flags win over both. Colors are the
exception: `theme`, `transparent_background`, and `[custom_theme]` only count in your
own file, because a repository could make code invisible with them.

Every key is optional; these are the defaults:

```toml
theme = "auto"                  # a built-in theme, or "auto": light or dark like your terminal
mode = "stack"                  # "split", "vertical", or "auto": split if the diff has 120 columns
line_numbers = true
wrap_lines = false
hunk_headers = true
transparent_background = false  # true: no color behind added and removed lines
live = true                     # refresh reviews of uncommitted changes by themselves
live_interval_ms = 1000         # how often to look for changes, from 250 to 60000
```

`vcs` is accepted too, but does nothing yet: git is the only system revu supports.

### What revu remembers

When you quit, revu saves four settings of the view in `state.json`, next to your
`config.toml`: line numbers, wrapping, hunk headers, and whether unchanged lines are
hidden (`c`). The next review starts with them, also when they came from a flag such
as `--wrap`.

**`config.toml` wins**, yours and the repository's. When one of them sets
`line_numbers`, `wrap_lines`, or `hunk_headers`, every review starts that way, and a key
or a flag changes it for one review only. Leave a setting out to have revu remember it.

To forget the saved view, delete the file:

```sh
rm ~/.config/revu/state.json
```

The layout, the theme, and live refresh are not saved: they start as configured each
time.

### Themes

`github-light`, `github-dark`, `catppuccin-mocha`, `dracula`, `nord`, `tokyo-night`,
`gruvbox-dark`, `gruvbox-light`, `solarized-dark`, `solarized-light`, `monokai`, and
`one-dark`. With `auto`, revu uses `github-dark` or `github-light`.

To change some colors of a theme, add a `[custom_theme]`:

```toml
[custom_theme]
base = "dracula"        # the theme to start from; without it, the one `theme` names
added = "#9ece6a"
removed = "#f7768e"

[custom_theme.syntax]
keyword = "#bb9af7"
string = "#9ece6a"
```

Colors are written as `#rrggbb`. These can be set in `[custom_theme]`:

| Key | Color of |
| --- | --- |
| `added`, `removed` | the `+` and `-` signs and the bar beside changed lines |
| `added_bg`, `removed_bg` | the background of changed lines |
| `added_emph_bg`, `removed_emph_bg` | the background of the words that changed |
| `moved_added`, `moved_removed` | the signs of moved lines; the first also colors your agent's comments |
| `file_header`, `hunk_header` | file names and your comments; `@@` lines |
| `gutter` | line numbers, folds, and other secondary text |
| `context` | the description of a pull request |
| `status_fg`, `status_bg` | the status bar |

`[custom_theme.syntax]` takes `keyword`, `string`, `comment`, `function`, `number`,
`type`, `constant`, `variable`, `operator`, `punctuation`, `tag`, and `attribute`, or
any TextMate scope, such as `"storage.type"` for the `fn` and `let` of Rust.

`--theme` replaces `base`.

### Environment variables

| Variable | Used for |
| --- | --- |
| `VISUAL`, else `EDITOR` | the editor that `e` and `E` open; `vi` if neither is set |
| `REVU_TEXT_PAGER`, else `PAGER` | output without a diff in `revu pager`; `less -R` if neither is set |
| `COLORFGBG` | whether `auto` picks a light or dark theme; if not set, revu asks the terminal |
| `XDG_CONFIG_HOME` | the directory that holds `revu/config.toml`, instead of `~/.config` |
| `CLAUDE_CONFIG_DIR` | where `revu setup` finds Claude Code, instead of `~/.claude` |

`e` opens the file at the line you are reading in vi, Vim, Neovim, Nano, Emacs,
Kakoune, Micro, Helix, Sublime Text, Zed, VS Code, VSCodium, Cursor, and Windsurf.
Other editors open it without going to the line.

## Status

The full review feature set is implemented and tested. revu is young; issues
and PRs welcome. See [CHANGELOG.md](CHANGELOG.md) for the release history,
[CONTRIBUTING.md](CONTRIBUTING.md) to work on revu, and [SECURITY.md](SECURITY.md) to
report a vulnerability.

## Releasing

1. Set the new version in `Cargo.toml`, `Cargo.lock`, and
   `packaging/homebrew/revu.rb`. In `CHANGELOG.md`, move what is under `Unreleased`
   to a section with the version and the date, and update the links at the end of the
   file. That section becomes the release notes.
2. Merge that, and tag the merged commit:

   ```sh
   git tag -a vX.Y.Z -m "revu vX.Y.Z" && git push origin vX.Y.Z
   ```

The tag starts the release workflow, which:

1. runs every CI check on the tagged commit and stops there if one fails,
2. builds static binaries for all four targets,
3. signs a record of where they were built, and publishes the GitHub Release with
   all of them at once, and
4. fills in the Homebrew formula (from `packaging/homebrew/revu.rb`) with the new
   version and checksums and pushes it to the
   [tap](https://github.com/lgbarn/homebrew-tap), so `brew upgrade` just works.

If a release fails halfway, re-run its failed jobs: nothing is public until every
binary is there. A published release is final, so a mistake in one needs a new
version.

A weekly workflow checks the dependencies for new vulnerabilities and opens an issue
when it finds one.

### Maintaining the tap

The release workflow runs in this repository, and its own token cannot write to the
tap's. So step 4 needs another token, set up once:

1. Create a fine-grained personal access token with **Contents: read and write**, for
   `lgbarn/homebrew-tap` only.
2. In this repository's settings, under **Environments**, open or create `homebrew`
   and let only tags that match `v*` deploy to it. No other branch or tag can then
   read its secrets.
3. Store the token in that environment, not as a repository secret:

   ```sh
   gh secret set HOMEBREW_TAP_TOKEN --env homebrew --repo lgbarn/revu
   ```

Without the secret, a release skips the tap with a warning and still publishes the
binaries. With an expired token, the tap job fails. Repeat steps 1 and 3, then re-run
that job, unless a newer version is out: it would put the tap back to the old one.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your
option.
