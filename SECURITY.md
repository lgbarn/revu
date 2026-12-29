# Security Policy

## Supported versions

revu is pre-1.0 and ships from a single line of development. Security fixes land
on the latest release; please upgrade to the most recent
release before reporting.

| Version | Supported |
| ------- | --------- |
| latest release | yes |
| older releases | no — upgrade first |

## Reporting a vulnerability

Please report security issues **privately**, not in a public issue or pull
request.

- Preferred: open a private report via GitHub's
  [private vulnerability reporting](https://github.com/lgbarn/revu/security/advisories/new)
  (the **Security** tab → **Report a vulnerability**).

Include the affected version (`revu --version`), your platform, and the smallest
set of steps that demonstrates the issue. Please give maintainers a reasonable
window to investigate and ship a fix before any public disclosure.

## Scope and threat model

revu is a local command-line tool. Its Rust code contains no network client and
collects **no telemetry**. The optional pull request flow delegates fetching a
diff, its files, its description, checks, and discussion, and submitting a review when the user chooses to, to the user-installed `gh`
or `glab` CLI, which may use the network under the user's existing authentication.
Comments are saved in the git directory (`.git/revu/`) and are not encrypted.
The security-relevant surfaces are:

- **Parsing untrusted diff/patch input** (`revu patch`, piped `pager` input, two
  arbitrary files). Parsing is pure and must never panic or execute input; a
  crash on malformed input is a valid report.
- **Writing diff text to the terminal.** Exported comments quote paths and lines
  from the diff, with control characters removed. An escape sequence in a diff
  that reaches the terminal is a valid report.
- **Showing what others wrote on a pull request.** Descriptions, comments, and names
  of checks get the same treatment, and each row starts with a mark, so that none of
  them can pass for revu's own rows or for your agent. They are not passed on to
  agents. Text that gets around this is a valid report.
- **Showing the whole change.** The author of a change must not be able to keep
  code out of the reviewer's sight, or make it look like other code, without revu
  saying so. For example, `.gitattributes` can make git call a source file binary.
- **Invoking external programs** — `git`, `gh`, `glab`, `$EDITOR`/`$VISUAL`,
  `$PAGER`/`$REVU_TEXT_PAGER`, and for `revu ask` the terminal that opens the
  review (`tmux`, `zellij`, `kitten`, `wezterm`, `osascript`, `open`). revu builds these as argument vectors (never a
  shell string; Mac terminals get a script file with every argument quoted) and separates user-supplied paths with `--`. A path that escapes
  argument boundaries or reaches a shell is a valid report.
- **Reading repo-local configuration** (`.revu/config.toml`) from a possibly
  untrusted cloned repository. Config is data only; any path that turns config
  into code execution or a traversal write is a valid report.

Out of scope: vulnerabilities in `git` itself, in your terminal emulator, or in
a `$PAGER`/`$EDITOR` you configured.
