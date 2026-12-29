//! Opens a review in a new pane or window for a person, on behalf of an agent
//! whose own shell has no usable terminal.

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};

/// The ways to open a window, in the order they are tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opener {
    Tmux,
    Zellij,
    Kitty,
    WezTerm,
    ITerm,
    Ghostty,
    /// The Terminal app that every Mac has.
    MacTerminal,
}

/// Panes narrower than this are too cramped to review in.
const MIN_SPLIT_WIDTH: usize = 160;

/// Which openers fit, given the environment. Multiplexers come first: they run
/// inside a terminal whose own variables are set too.
fn openers(env: impl Fn(&str) -> Option<String>, is_mac: bool) -> Vec<Opener> {
    let has = |name: &str| env(name).is_some_and(|value| !value.is_empty());
    let mut found = Vec::new();
    if has("TMUX") {
        found.push(Opener::Tmux);
    }
    if has("ZELLIJ") {
        found.push(Opener::Zellij);
    }
    if has("KITTY_LISTEN_ON") {
        found.push(Opener::Kitty);
    }
    if has("WEZTERM_PANE") {
        found.push(Opener::WezTerm);
    }
    // Over SSH, a Mac would open the window on its own screen.
    if is_mac && !has("SSH_CONNECTION") {
        match env("TERM_PROGRAM").as_deref() {
            Some("iTerm.app") => found.push(Opener::ITerm),
            Some("ghostty") => found.push(Opener::Ghostty),
            _ => {}
        }
        found.push(Opener::MacTerminal);
    }
    found
}

/// Open `revu ARGS` in a new pane or window. `dir` is a private directory for the
/// script that a Mac terminal has to be given. False when nothing could.
pub fn open(dir: &Path, args: &[String]) -> Result<bool> {
    let revu = std::env::current_exe().context("cannot find the revu program")?;
    let cwd = std::env::current_dir().context("cannot find the current directory")?;
    let mut argv = vec![revu.into_os_string()];
    argv.extend(args.iter().map(OsString::from));
    let found = openers(|name| std::env::var(name).ok(), cfg!(target_os = "macos"));
    for opener in found {
        let mut command = command(opener, dir, &cwd, &argv)?;
        // Its output would mix with ours, which the agent reads.
        if command.output().is_ok_and(|output| output.status.success()) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn command(opener: Opener, dir: &Path, cwd: &Path, argv: &[OsString]) -> Result<Command> {
    let mut command;
    match opener {
        Opener::Tmux => {
            command = Command::new("tmux");
            let pane = std::env::var("TMUX_PANE").unwrap_or_default();
            if tmux_width(&pane) >= MIN_SPLIT_WIDTH {
                command.args(["split-window", "-h", "-l", "60%"]);
                if !pane.is_empty() {
                    command.args(["-t", &pane]);
                }
            } else {
                // Takes no pane as its target; tmux finds the session itself.
                command.args(["new-window", "-n", "revu"]);
            }
            // Not `-c cwd`: tmux expands formats in it, and `#(...)` in the name of
            // a directory would run as a command. Without it, tmux starts in the
            // directory that it was itself run from.
            command.current_dir(cwd).args(argv);
        }
        Opener::Zellij => {
            command = Command::new("zellij");
            command.args(["run", "--close-on-exit", "--name", "revu"]);
            command.args(["--direction", "right", "--cwd"]);
            command.arg(cwd).arg("--").args(argv);
        }
        Opener::Kitty => {
            command = Command::new("kitten");
            command.args(["@", "launch", "--location=vsplit", "--cwd"]);
            command.arg(cwd).args(argv);
        }
        Opener::WezTerm => {
            command = Command::new("wezterm");
            command.args(["cli", "split-pane", "--right", "--percent", "60", "--cwd"]);
            command.arg(cwd).arg("--").args(argv);
        }
        Opener::ITerm => {
            command = Command::new("osascript");
            let session = std::env::var("ITERM_SESSION_ID").unwrap_or_default();
            let session = session.rsplit(':').next().unwrap_or_default();
            command.args(["-e", ITERM_SCRIPT]);
            command.arg(quoted_script(dir, cwd, argv)?).arg(session);
        }
        Opener::Ghostty => {
            command = Command::new("osascript");
            command.args(["-e", GHOSTTY_SCRIPT]);
            command.arg(quoted_script(dir, cwd, argv)?);
            command.arg(own_terminal().unwrap_or_default());
        }
        Opener::MacTerminal => {
            command = Command::new("open");
            command.args(["-a", "Terminal"]);
            command.arg(write_script(dir, cwd, argv)?);
        }
    }
    Ok(command)
}

/// Split the session the agent runs in, or the current one if that is gone.
/// By id: macOS does not always know the app by the name "iTerm2".
const ITERM_SCRIPT: &str = r#"on run argv
    tell application id "com.googlecode.iterm2"
        set target to current session of current window
        repeat with w in windows
            repeat with t in tabs of w
                repeat with s in sessions of t
                    if (id of s) is (item 2 of argv) then set target to contents of s
                end repeat
            end repeat
        end repeat
        tell target to split vertically with default profile command (item 1 of argv)
    end tell
end run"#;

/// Split the terminal the agent runs in, whichever tab is in front by now. Only
/// Ghostty 1.4 tells which one that is; 1.3, which introduced scripting, splits the
/// focused one.
const GHOSTTY_SCRIPT: &str = r#"on run argv
    tell application "Ghostty"
        set cfg to new surface configuration
        set command of cfg to (item 1 of argv)
        set target to focused terminal of selected tab of front window
        try
            repeat with t in terminals
                if (tty of t) is (item 2 of argv) then
                    set target to contents of t
                    exit repeat
                end if
            end repeat
        end try
        split target direction right with configuration cfg
    end tell
end run"#;

/// The device of the terminal that the agent runs in, such as `/dev/ttys016`. The
/// agent runs revu without a terminal, so ask for that of its parents.
fn own_terminal() -> Option<String> {
    let mut pid = std::process::id();
    for _ in 0..32 {
        let mut command = Command::new("ps");
        command.args(["-o", "ppid=", "-o", "tty=", "-p", &pid.to_string()]);
        let output = command.output().ok()?;
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let (parent, tty) = text.trim().split_once(char::is_whitespace)?;
        // `?` or `??` when it has none.
        let tty = tty.trim();
        if !tty.is_empty() && !tty.starts_with(['?', '-']) {
            return Some(format!("/dev/{tty}"));
        }
        pid = parent.parse().ok().filter(|&parent| parent > 1)?;
    }
    None
}

fn tmux_width(pane: &str) -> usize {
    let mut command = Command::new("tmux");
    command.args(["display-message", "-p"]);
    if !pane.is_empty() {
        command.args(["-t", pane]);
    }
    let output = command.arg("#{window_width}").output();
    let width = output.map(|output| String::from_utf8_lossy(&output.stdout).into_owned());
    width.unwrap_or_default().trim().parse().unwrap_or(0)
}

/// Mac terminals take a command line or a file to open, not an argument vector.
/// The script holds the vector, so only its own path is ever quoted for them.
fn write_script(dir: &Path, cwd: &Path, argv: &[OsString]) -> Result<PathBuf> {
    let path = dir.join("open.command");
    let failed = || format!("cannot write {}", path.display());
    let mut script = b"#!/bin/sh\ncd ".to_vec();
    script.extend(shell_quoted(cwd.as_os_str()));
    script.extend(b" && exec");
    for arg in argv {
        script.push(b' ');
        script.extend(shell_quoted(arg));
    }
    script.push(b'\n');
    let mut temp = tempfile::NamedTempFile::new_in(dir).with_context(failed)?;
    temp.write_all(&script).with_context(failed)?;
    temp.persist(&path).with_context(failed)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).with_context(failed)?;
    }
    Ok(path)
}

fn quoted_script(dir: &Path, cwd: &Path, argv: &[OsString]) -> Result<OsString> {
    let path = write_script(dir, cwd, argv)?;
    let plain = |byte: &u8| byte.is_ascii_alphanumeric() || b"/._-".contains(byte);
    // Bare when it can be, as each terminal has its own idea of quoting.
    if path.as_os_str().as_encoded_bytes().iter().all(plain) {
        return Ok(path.into());
    }
    let quoted = String::from_utf8(shell_quoted(path.as_os_str()));
    Ok(quoted.context("the path is not UTF-8")?.into())
}

/// `text` as one word of a shell command.
fn shell_quoted(text: &std::ffi::OsStr) -> Vec<u8> {
    let mut quoted = vec![b'\''];
    for &byte in text.as_encoded_bytes() {
        if byte == b'\'' {
            quoted.extend(br"'\''");
        } else {
            quoted.push(byte);
        }
    }
    quoted.push(b'\'');
    quoted
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::thread::sleep;
    use std::time::Duration;

    use super::*;

    fn found(set: &[(&str, &str)], is_mac: bool) -> Vec<Opener> {
        let env = |name: &str| {
            let entry = set.iter().find(|(key, _)| *key == name);
            entry.map(|(_, value)| value.to_string())
        };
        openers(env, is_mac)
    }

    #[test]
    fn a_multiplexer_wins_over_the_terminal_around_it() {
        let env = [("TMUX", "/tmp/x,1,0"), ("TERM_PROGRAM", "iTerm.app")];
        assert_eq!(found(&env, false), [Opener::Tmux]);
        assert_eq!(
            found(&env, true),
            [Opener::Tmux, Opener::ITerm, Opener::MacTerminal]
        );
    }

    #[test]
    fn a_mac_without_a_known_terminal_still_opens_one_unless_remote() {
        assert_eq!(found(&[], true), [Opener::MacTerminal]);
        assert_eq!(found(&[("SSH_CONNECTION", "1 2 3 4")], true), []);
        assert_eq!(found(&[], false), []);
    }

    #[cfg(unix)]
    #[test]
    fn the_script_keeps_every_argument_whole() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("it's $HOME");
        fs::create_dir(&cwd).unwrap();
        let argv = ["printf", "%s|", "a b", "`id`", "it's"].map(OsString::from);
        let script = write_script(dir.path(), &cwd, &argv).unwrap();
        // If another test starts a process just now, that one has a copy of our open
        // files until its own program runs, and Linux starts no file that is open for
        // writing. So give it a moment.
        let run = |_| match Command::new(&script).output() {
            Err(error) if error.kind() == ErrorKind::ExecutableFileBusy => {
                sleep(Duration::from_millis(5));
                None
            }
            output => Some(output.unwrap()),
        };
        let output = (0..400).find_map(run).expect("the script stays busy");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "a b|`id`|it's|");
    }

    /// tmux runs `#(...)` in the options where it expands formats.
    #[test]
    fn tmux_never_gets_the_directory_as_an_argument() {
        let cwd = Path::new("/tmp/x#(touch pwned)");
        let argv = [OsString::from("/bin/revu"), OsString::from("diff")];
        let command = command(Opener::Tmux, Path::new("/tmp"), cwd, &argv).unwrap();
        assert!(command.get_args().all(|arg| arg != "-c" && arg != cwd));
        assert_eq!(command.get_current_dir(), Some(cwd));
    }
}
