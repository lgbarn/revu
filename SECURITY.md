# Security Policy

## Supported versions

revu is pre-1.0 and ships from a single line of development. Security fixes land on
the latest release; please upgrade to the most recent release before reporting.

| Version | Supported |
| ------- | --------- |
| latest release | yes |
| older releases | no, upgrade first |

[CHANGELOG.md](CHANGELOG.md) lists what was fixed, under **Security**.

## Reporting a vulnerability

Please report security issues **privately**, not in a public issue or pull
request: open a private report via GitHub's
[private vulnerability reporting](https://github.com/lgbarn/revu/security/advisories/new)
(the **Security** tab → **Report a vulnerability**).

Include the affected version (`revu --version`), your platform, and the smallest
set of steps that demonstrates the issue. Please give maintainers a reasonable
window to investigate and ship a fix before any public disclosure.

## Checking a download

From 0.6.0 on, GitHub keeps a signed record of the commit and the workflow that built
each binary, and a published release can no longer be changed.
[Prebuilt binaries](README.md#prebuilt-binaries) has the command that checks an
archive. Please report one that fails the check.

## Scope and threat model

revu is a local command-line tool. Its Rust code contains no network client and
collects **no telemetry**. For pull and merge requests, revu runs your own `gh` or
`glab`, which uses the network with the sign-in you gave it. revu has it fetch the
diff, its files, its description, checks, and discussion, and submit a review when you
choose to. Comments are saved in the git directory (`.git/revu/`) and are not
encrypted.

The security-relevant surfaces are:

- **Parsing untrusted diff/patch input** (`revu patch`, piped `pager` input, two
  arbitrary files). Parsing is pure and must never panic or execute input; a
  crash on malformed input is a valid report. So is a patch that `git apply` accepts,
  but that revu shows as something else, such as a change to another file.
- **Writing diff text to the terminal.** Exported comments quote paths and lines
  from the diff, with control characters removed. An escape sequence in a diff
  that reaches the terminal is a valid report.
- **Showing the whole change.** The author of a change must not be able to keep
  code out of the reviewer's sight, or make it look like other code, without revu
  saying so. For example, `.gitattributes` can make git call a source file binary,
  `.gitmodules` can make it ignore a submodule, and color codes in a file could make new
  code look like code that only moved. When revu is git's pager, it can only
  show what git prints.
- **Showing what others wrote on a pull request.** Titles, names, descriptions, comments,
  and names of checks get the same treatment, and each row starts with a mark, so that none of
  them can pass for revu's own rows or for your agent. They are not passed on to
  agents. Text that gets around this is a valid report.
- **Opening a link.** A link to a pull request can name any host. revu has `gh` or `glab`
  ask that host, with the sign-in you stored for it. A token in an environment variable,
  such as `GITLAB_TOKEN`, only goes to the host of the git remote or the tool's default
  host. A link that gets a token to another host, or adds arguments, is a valid report.
- **The skill for coding agents.** `revu setup` installs a file that explains revu to
  an agent and lets it run a few revu commands without asking. A newer revu replaces
  that file by itself, but not when you edited it, and never with one that allows
  more. An update that gets around this is a valid report.
- **Invoking external programs**: `git`, `gh`, `glab`, `$EDITOR`/`$VISUAL`,
  `$PAGER`/`$REVU_TEXT_PAGER`, and for `revu ask` the terminal that opens the review
  (`tmux`, `zellij`, `kitten`, `wezterm`, `osascript`, `open`) and `ps`, which tells
  which terminal the agent is in. revu builds these as argument vectors (never a shell
  string; Mac terminals get a script file with every argument quoted) and separates
  user-supplied paths with `--`. A path that escapes argument boundaries or reaches a
  shell is a valid report. To suggest an edit, the editor gets a private temporary file
  whose name keeps only a plain extension of the original. What you copy inside tmux
  goes to `tmux` on its standard input, not as an argument.
- **Reading repo-local configuration** (`.revu/config.toml`) from a possibly
  untrusted cloned repository. Config is data only; any path that turns config
  into code execution or a traversal write is a valid report. So is a setting there
  that hides part of a change without revu saying so. Colors in it are ignored.

Out of scope: vulnerabilities in `git` itself, in your terminal emulator, or in
a `$PAGER`/`$EDITOR` you configured.
