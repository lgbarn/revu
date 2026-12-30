# Contributing to revu

Thanks for your interest! revu is a single Rust binary with no runtime.
[AGENTS.md](AGENTS.md) has a map of the source code, for people as much as for
coding agents.

## Prerequisites

- `git` and [rustup](https://rustup.rs). `rust-toolchain.toml` names the stable
  toolchain, which rustup installs by itself.
- [`just`](https://github.com/casey/just) as the task runner (optional but
  recommended). Without it, run the commands that the `justfile` lists.
- `jq` for the crate-budget recipe.

## Run the checks locally

```sh
just check        # fmt-check + clippy + test + crate-budget
just fmt          # auto-format
just test         # tests only
just audit        # cargo-deny + cargo-audit (skips one that is not installed)
just coverage     # line-coverage summary (needs cargo-llvm-cov; informational)
```

CI (`.github/workflows/ci.yml`) runs what `just check` does, and three things more:

- the API docs, where a broken link is an error:
  `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps`
- `cargo deny check` and `cargo audit`, which `just audit` runs too
- the tests on macOS, where revu reads the keyboard through different code

`just coverage` is informational only (no threshold is enforced).

## Tests

- Each module keeps its unit tests in an inline `#[cfg(test)]` block.
- `src/snapshots/` holds how parts of the screen should look. When you change that on
  purpose, look at the difference that the failing test prints, then accept it with
  `INSTA_UPDATE=always cargo test` or, if you have `cargo-insta`, with
  `cargo insta review`.
- `tests/terminal.rs` runs the real binary in a pseudo-terminal: keys, mouse, live
  refresh, comments, git's pager, the agent commands, and pull and merge requests with
  stand-ins for `gh` and `glab`. One test copies inside a real tmux, and is skipped
  where there is none. Add a test there when you change a key, a mouse action, or a
  command.
- `tests/supply_chain.rs` fails when a network or telemetry crate enters the
  dependency tree.

### Verify by hand

The tests cannot reach everything. Try these yourself when you change them:

- **Ctrl-Z suspend / resume** (`suspend_and_resume` and the terminal setup in
  `app.rs`): inside `revu diff`, press `Ctrl-Z`. You should drop to the shell with a
  working, cooked-mode prompt (no stray escape sequences). Run `fg`, and revu should
  redraw cleanly in the alternate screen.
- **The window that `revu ask` opens** (`open_window.rs`): of all the terminals, only
  tmux is tested, with a stand-in. Run `revu ask` inside the one that you changed.
- **Submitting a review** (`S` in `revu pr`): submit one to a pull or merge request
  of your own.
- **Copying** (`osc.rs`): the tests only see what the terminal is told. Drag over some
  lines and paste them in another program, outside tmux and inside.

## Dependency policy

This project keeps a small, auditable dependency tree, enforced by a
transitive-crate budget in CI and by `cargo-deny`. New dependencies need a written
justification in the PR; see the existing rationale comments in `Cargo.toml`.

`.github/workflows/audit.yml` checks the dependencies again every week, because new
vulnerabilities also turn up in code that has not changed. It opens an issue when it
finds one.

## Submitting changes

1. Branch off `main`.
2. Make your change; add or update tests.
3. Keep the documentation in step:
   - `CHANGELOG.md`: what users will notice, under `Unreleased`. It becomes the
     release notes.
   - `README.md`: commands, flags, keys, and settings. Keys are also in the help that
     `?` shows (`HELP` in `src/app.rs`).
   - `src/skill.md`: the commands that coding agents run.
   - `AGENTS.md`: modules and checks.
4. Run `just check` until green.
5. Open a PR. Commit messages follow Conventional Commits (`feat:`, `fix:`, `chore:`,
   `docs:`, `ci:`).

[Releasing](README.md#releasing) is described in the README.
