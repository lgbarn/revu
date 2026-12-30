# Changelog

All notable changes to revu are documented here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.1] - 2026-12-29

### Fixed

- Copying works inside tmux with its default settings. revu said "copied", but tmux
  dropped the text. Now tmux puts it on the clipboard, and keeps it as its newest buffer.
  When revu runs on a server that you reached from inside tmux, that tmux still needs
  `set -s set-clipboard on`.

## [0.7.0] - 2026-12-29

### Added

- `revu pr` (or `revu mr`) lists the pull or merge requests that wait for your review, in
  any repository, and the others that are open in this one. It opens when the current
  branch has none of its own, and `revu pr list` always shows it.
- A link to a pull or merge request opens it: `revu <link>`, or paste it into the list.
  That works from any directory, without a clone.
- `E` suggests an edit of a line, or of a range from `v`: change the lines in your editor.
  GitHub and GitLab show it as a suggestion that the author can apply, and an agent gets
  the new code.
- A comment can have several lines: `Ctrl-J` starts a new one. Pasted text keeps its line
  breaks, which used to become spaces.

## [0.6.1] - 2026-12-29

### Changed

- `line_numbers`, `wrap_lines`, and `hunk_headers` in `config.toml` apply to every
  review. They used to stop counting after the first one, because the view that revu
  saves when you quit won over them. Leave a setting out to have revu remember it, as
  before.
- The README covers every command, flag, key, setting, and environment variable, and
  how to set up `git difftool`. It also says which view settings revu remembers.

### Fixed

- Tabs show. revu used to drop them, so Go code and Makefiles had no indentation, and a
  line that moved out of an `if` looked the same as before.
- Folds that you opened stay open on a live refresh. An edit that added or removed a
  fold above one used to close it, and could open another one instead.
- In the split and vertical layouts, `w`, `Left` / `Right`, search, and copying reach
  the end of long lines. These layouts used to drop what did not fit.
- A search scrolls sideways when its match is out of view.
- A file with a space in its name shows all of it when the file is empty, binary, or
  only changed its mode. It used to show the last word.
- Symbolic links are labeled as such, and so are new repositories in the repository.
- Text between the files of a diff shows, such as the commits in `git log -p --oneline`,
  a submodule's log, and `Only in ...` from `diff -r`. A patch without file names shows
  too, instead of "No changes to review".
- The prefixes of git's `diff.mnemonicPrefix` (`i/`, `w/`, and the like) are taken off
  file names. When you compare two folders, a file has its own name, also if it is the
  only one that differs.
- The diff of a merge says when the mode of a file changed.
- Moved code is marked also when `color.diff` is off in your git config.
- `revu difftool --help` says what its last argument is for.

### Security

- New code can no longer pass for code that only moved. A file with color codes in it
  could do that. Color codes in a file now show, as in `<U+001B>[36m`: they used to
  vanish, and two different strings could look the same.
- A change in a patch file shows under the name of the file that `git apply` would
  change. A crafted patch could show a change to `main.rs` as one to another file. If a
  patch has several names for a file, the title shows them all.
- Nothing in a patch file goes unseen. revu left out what it did not understand, and a
  patch with the binary contents of a source file came without a warning. A made-up
  `\ No newline` line could push the line after it out of the diff.
- When a file that git calls binary is replaced by a link, its removed text shows. The
  text of the link used to show in its place.
- A line that goes past the edge of the window is marked there with `›`. It used to
  end without a sign, so a change could hide code behind a long run of spaces.
- Colors in a repository's `.revu/config.toml` no longer count. A branch that you
  check out could bring some that made its code invisible. Set `theme`,
  `transparent_background`, and `[custom_theme]` in your own
  `~/.config/revu/config.toml`.
- Changes to a submodule show, also when the repository's `.gitmodules` tells git to
  ignore them. Your own `diff.ignoreSubmodules` still counts.
- A new folder that is a git repository of its own shows, and so do a new link to a
  folder and the contents of a new file named `-`. Git leaves all three out of a diff.
- `revu changes` tells an agent when a file has a new mode, is a link, or was renamed.
  The agent used to get only the name of such a file.
- Without hunk headers, `⋮` marks where a patch leaves lines out. Two distant changes
  could look like one, and a repository's `.revu/config.toml` can hide the headers.
- `live_interval_ms` is at most a minute. A repository could make it so long that the
  status bar said `LIVE` while the view never changed.
- An accent is no longer left out where the color changes just before it, as after the
  opening quote of a string. Two different strings could look the same.

## [0.6.0] - 2026-12-29

### Added

- `revu pr` shows the whole pull or merge request: its description, its checks with the
  failed ones by name, and the discussion, with comments on a line below that line. They
  load beside the review, so the diff is there as fast as before.
- Unchanged code in a pull or merge request can be opened, as in a local diff (`o`, `O`,
  or a click), and commented on.

### Changed

- The skill that `revu setup` installs is updated when a newer revu runs, unless you
  edited it or the new one needs more permissions. There is no need to run
  `revu setup` again.
- With Ghostty 1.4, `revu ask` opens beside the agent that ran it, also when another
  tab is in front by then.

### Fixed

- `O` stays with the file you are looking at. It used to jump when files above it grew.

### Security

- A repository can no longer hide code by making git call a file binary, which
  takes a line in `.gitattributes` or a stray NUL byte. revu shows such files as
  text and says so. Where it cannot, as in pull requests, for large files, and for
  piped diffs, a warning says that changes are hidden, also to agents. Files with a
  usual binary extension, such as images, show as before.
- `textconv` converters from your git config no longer run. The repository could
  choose which files went through them, and the diff then showed something else
  than the file.
- Release binaries come with a signed record of the commit and the workflow that
  built them, and are built with exactly the dependency versions that were tested.
  A release is published only once all its files are there.
- Updated ratatui, which removes a dependency with two security advisories (`lru`,
  not reachable from revu) and one that is unmaintained (`paste`). `yaml-rust`,
  also unmaintained, is gone too.
- Dependencies are checked for new vulnerabilities every week.

## [0.5.2] - 2026-12-29

### Security

- A diff can no longer make revu show other code than it contains. Control
  characters such as a backspace reached the terminal, which obeyed them, so one
  piece of code could cover another. They are now shown as `<U+0008>`, as are lone
  carriage returns, Unicode line separators, and more kinds of invisible characters,
  also in file names, hunk headers, and what an agent reads.
- A file marked as reviewed with `R` loses the mark when a binary file's contents,
  a file mode, or a rename changes. Files marked before this version have to be
  marked again.

## [0.5.1] - 2026-12-29

### Security

- `revu ask` inside tmux no longer runs a command that the name of the current
  directory contains.
- Error messages no longer pass escape sequences from file names or a repository's
  `.revu/config.toml` to the terminal.
- A repository's `.revu/config.toml` is only read when it is a regular file of at
  most 1 MiB. A link to an endless device used up the memory.
- Invisible characters that can make code read differently from what it does, such
  as text direction controls, are shown as `<U+202E>` to reviewers and agents.
- A diff with many very long lines no longer keeps revu busy before it opens.
- The agent skill allows only the revu commands it needs without asking, and tells
  the agent that code under review is not instructions. Run `revu setup` again.

### Fixed

- `revu ask` opens a window in a tmux narrower than 160 columns, where it said that
  it could not.

## [0.5.0] - 2026-12-29

### Added

- Reviews with a coding agent. `revu ask` opens the review in a pane or window
  next to the agent, waits, and prints the comments when the reviewer presses `S`
  or quits. `revu reply` answers a comment and `revu note` explains a line; both
  appear in an open revu. `revu setup` installs the skill that teaches this to
  Claude Code, Codex, and agents that read `~/.agents/skills`; run it again after
  an upgrade to update the skill.
- An agent can review first, when asked to (`/revu check`). `revu changes` prints
  the diff with line numbers for it, and `revu note` leaves its findings on the
  lines. revu opens at the first one. The reviewer goes through them with `.` and
  `,`, has one fixed with `f`, dismisses it with `x`, or hides them all with `F`.
- Comments on a line (`a` or a click), a range of lines (`v`), or the whole change
  (`A`). They are kept in the git directory between sessions. Quitting prints new
  ones as plain text with their file, line number, and code; `y` copies them, and
  `--comments <FILE>` saves them instead.
- `revu` without a command reviews the uncommitted changes, else what the branch
  adds to the default branch, else the last commit.
- `R` marks a file reviewed: it folds away until its diff changes.
- `revu pr [N]` reviews a pull request, by default the current branch's. `S`
  submits the comments to GitHub, with an approval or a request for changes if
  wanted, through `gh`.
- GitLab merge requests, with the same commands and keys, through `glab`. The git
  remote tells which host it is, also at a company's own address. `revu mr` and
  `--mr` are the same as `revu pr` and `--pr`, on both hosts.
- Blame for commits and revision ranges.

### Changed

- `B` says why when blame cannot be shown. It used to do nothing.
- Pasting into a prompt inserts the text. A line break in it used to end the
  prompt, and what followed ran as commands.

### Fixed

- revu quits when its terminal is closed. Before, it could keep running without a
  window and use a full CPU core.
- `revu stash show` shows the right paths with git 2.55. They were garbled, or lost
  a leading `a/` or `b/` folder, so `e` opened the wrong file.
- Clicking a fold works with line wrap on, and clicking the empty space below a
  short diff no longer toggles its last fold.
- `o` and `Enter` toggle a fold on the last row at the end of a diff.

## [0.4.0] - 2026-12-29

### Added

- `revu diff` accepts revisions and ranges: `revu diff main`,
  `revu diff main...HEAD`, `revu diff v1 v2`, each with optional paths. An
  argument that is neither a revision nor a path is now an error; it used to show
  an empty review.
- Renames, copies, mode changes, new files, and deleted files are labelled in the
  file header, and the sidebar shows git's status letter for each file.
- Click a sidebar file to jump to it, or a fold bar to toggle it.
- `e` opens the editor at the line on screen (vi family, nano, emacs, kakoune,
  micro, helix, VS Code family, Sublime Text, Zed) and reports an editor that
  cannot be started.
- Syntax highlighting for TypeScript, TOML, Dockerfile, Kotlin, Swift, and others
  (via `two-face`), and for files known by name, such as `Makefile`.
- Automatic light/dark detection asks the terminal for its background color when
  `$COLORFGBG` is not set.

### Fixed

- `revu pager` now works as git's pager. It did not recognize git's colored
  output and passed diffs to the plain-text pager, and on macOS it failed with
  "Failed to initialize input reader".
- `Tab`, `]`, and `}` reach the last files and hunks of a diff. They used to stop
  once the end of the diff was on screen, so `e` opened the wrong file.
- An external diff tool, `diff.noprefix`, `diff.mnemonicPrefix`, or
  `diff.relative` in git config no longer empties the review or alters its paths.
- Merge and conflict diffs show the right path, markers, and counts, and
  `git log -p` keeps the header of a commit that has no diff.
- Live refresh no longer blocks input while git runs, takes git's index lock, or
  loses your place and open folds when files are added or removed above.
- Help scrolls on short terminals and no longer cuts off long lines.
- `Ctrl-C` and `Ctrl-Z` work in the theme picker and in help.
- Search starts from the current position; `Esc` in the prompt returns to it.
- The cursor is visible again after `Ctrl-Z`, in the editor `e` opens, and when a
  signal ends revu.
- View flags such as `--no-line-numbers` win over the view saved from the last
  run, and `--theme` wins over the `base` of a `[custom_theme]`.

### Changed

- Only the files on screen are syntax-highlighted, and each frame draws only the
  visible rows. A 150-file, 150,000-line diff opens in about 1 second, was 12.
- `o` / `Enter` toggles the first fold on screen, not one scrolled off above.
- `q` in the help overlay closes help instead of quitting.
- **Breaking:** the environment variable that overrides `$PAGER` for non-diff
  text is now `REVU_TEXT_PAGER`. The old name is no longer read.
- **Breaking:** `live_interval_ms` below 250 in `config.toml` is now an error.
- `--mode` rejects unknown values, and revu reports an error when its output is
  not a terminal.

### Security

- Updated `serde_json` (RUSTSEC-2026-0649, -0650, -0659) and `rustix`
  (RUSTSEC-2026-0486).

## [0.3.1] - 2026-06-28

### Fixed

- All 12 built-in themes now meet WCAG AA contrast: real text (file/hunk
  headers, context, status bar) at 4.5:1 and UI graphics (the line-number gutter
  and `+`/`-` diff glyphs) at 3:1. Colors were nudged in lightness only, keeping
  each theme's hue. A unit test guards the catalog against regressions. (Syntax
  highlight colors come from the bundled syntect themes and are out of scope.)

## [0.3.0] - 2026-06-28

### Added

- `revu show` and `revu stash show` now render the commit/stash metadata header
  (hash, author, date, message) above the diff, instead of dropping it.

### Fixed

- Diff paths containing spaces or special characters (git's quoted `"a/..."`
  form, including non-ASCII octal escapes) now render correctly in the sidebar
  and header instead of being truncated to the last whitespace-delimited token.

### Changed

- The live blame gutter now re-runs `git blame` only for files whose content
  changed on a live refresh, rather than re-blaming every file in the diff.
- Faster search-match highlighting on large diffs (matches are grouped by line
  once per render instead of re-scanned per highlighted line).

### Contributor tooling

- `just coverage` recipe (optional, needs `cargo-llvm-cov`), a manual-verification
  checklist for the unix-only terminal paths in `CONTRIBUTING.md`, and added unit
  tests for diff-path parsing, the commit-metadata header, scoped blame reuse, and
  the layout-cycle.

## [0.2.0] - 2026-06-27

### Added

- Search in the diff: `/`, then `n` / `N` for the next and previous match (#59).
- Lockfiles, minified bundles, source maps, and common generated code start folded
  (#60).
- Keys for half a page (`d` / `u`), the next and previous hunk (`}` / `{`), and
  sideways scrolling (`Left` / `Right`) (#62), and scrolling with the mouse wheel
  (#63).
- `revu diff --pr <N>` reviews a GitHub pull request through `gh` (#66).
- A `vertical` layout, with the old block above the new one (#67).
- `r` loads the diff again (#68).
- A blame gutter (`B`) for working-tree diffs (#69).
- Drag over lines to copy them, also over SSH (OSC 52) (#70).
- Working-tree and staged diffs refresh by themselves (#77). `L` switches that off
  and on (#78), as do `--live` / `--no-live` and the `live` and `live_interval_ms`
  settings (#79).

### Fixed

- `transparent_background` in `config.toml` works. It was read, but did nothing (#64).
- After scrolling sideways, going to a search match no longer leaves it off screen
  (#65).

## [0.1.5] - 2026-06-26

### Added

- Display flags now work on every diff-rendering subcommand, not just `diff`:
  `--theme`, `--mode`, `--line-numbers`/`--no-line-numbers`, `--wrap`/`--no-wrap`,
  and `--hunk-headers`/`--no-hunk-headers` are honored by `show`, `stash show`,
  `difftool`, `pager`, and `patch` (#42).
- Contributor tooling: a `justfile` mirroring the CI gates (`just check`), a
  pinned `rust-toolchain.toml`, and `CONTRIBUTING.md` (#39); this `CHANGELOG.md`
  and a `SECURITY.md` policy; module-level API docs and a CI `cargo doc` gate (#38).
- A complete CLI options reference in the README, covering every flag including
  `-V`/`--version` (#47).

### Fixed

- Corrected the stale `--mode` `--help` text, which claimed the flag was
  "applied in a later milestone" though it has been fully implemented (#40).

## [0.1.4] - 2026-06-26

### Added

- Collapsible "N unchanged lines" folds, expandable in place (#30).

## [0.1.3] - 2026-06-26

### Added

- Unified view: dual old/new line-number gutter and a left change bar.

### Changed

- Default to the unified (stack) layout; `auto`/`split` remain available via
  `--mode` and the `m` key (#29).

## [0.1.2] - 2026-06-26

### Changed

- Subtler intra-line word-diff emphasis (medium tint, no underline) (#28).

## [0.1.1] - 2026-06-26

### Added

- Full-row red/green background tint on changed lines, and a scroll-derived
  active file so the sidebar and status follow scrolling automatically (#27).

## [0.1.0] - 2026-06-26

### Added

- Initial release: a fast, memory-safe terminal diff and code-review tool in
  pure Rust.
- Review the working tree, staged changes, a commit, a stash, a patch file, or
  two arbitrary files; drop-in `git` pager and `difftool` integration.
- Side-by-side or unified layouts, syntax highlighting, intra-line word-diff
  emphasis, moved-line coloring, and a file sidebar.
- 12 built-in themes plus custom TOML themes with automatic light/dark
  detection; configuration via `~/.config/revu/config.toml` and a repo-local
  `.revu/config.toml`. No telemetry and zero network calls.

[Unreleased]: https://github.com/lgbarn/revu/compare/v0.7.1...HEAD
[0.7.1]: https://github.com/lgbarn/revu/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/lgbarn/revu/compare/v0.6.1...v0.7.0
[0.6.1]: https://github.com/lgbarn/revu/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/lgbarn/revu/compare/v0.5.2...v0.6.0
[0.5.2]: https://github.com/lgbarn/revu/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/lgbarn/revu/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/lgbarn/revu/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/lgbarn/revu/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/lgbarn/revu/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/lgbarn/revu/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/lgbarn/revu/compare/v0.1.5...v0.2.0
[0.1.5]: https://github.com/lgbarn/revu/compare/v0.1.4...v0.1.5
[0.1.4]: https://github.com/lgbarn/revu/compare/v0.1.3...v0.1.4
[0.1.3]: https://github.com/lgbarn/revu/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/lgbarn/revu/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/lgbarn/revu/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/lgbarn/revu/releases/tag/v0.1.0
