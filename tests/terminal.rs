//! End-to-end tests: run the real `revu` binary in a pseudo-terminal, press
//! keys, and check what appears on the screen.
//!
//! The unit tests cover the pure logic (parsing, layout, scrolling math). These
//! cover the wiring they cannot reach: the CLI entry points, the event loop, and
//! handing the terminal back. Every wait polls for a condition with a generous
//! timeout, so nothing depends on how fast the machine is.
//!
//! Ctrl-Z is not covered: it needs a job-control shell. See CONTRIBUTING.md.
#![cfg(unix)]

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustix::process::{kill_process, kill_process_group, Pid, Signal};

const REVU: &str = env!("CARGO_BIN_EXE_revu");
const ROWS: u16 = 40;
const COLS: u16 = 140;

fn nonzero(cells: u16) -> std::num::NonZero<u16> {
    cells.try_into().expect("not zero")
}
const TIMEOUT: Duration = Duration::from_secs(20);

/// Runs its arguments, then reports how they left the terminal. The final `read`
/// keeps the terminal open until the test has looked at it.
const WRAPPER: &str = r#""$@"; echo "exit=$?"; stty -a; echo wrapper-done; read _"#;

/// A scratch directory with its own home, so the developer's git and revu
/// configuration cannot affect a test.
struct Sandbox {
    root: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("create sandbox");
        for dir in ["work", "home/revu", "bin"] {
            fs::create_dir_all(root.path().join(dir)).expect("create sandbox directory");
        }
        Self { root }
    }

    /// A repository whose working tree changes `alpha.txt` and `beta.txt`.
    ///
    /// `alpha.txt` gains a line near the top, so old and new line numbers differ
    /// by one below it, and changes again further down.
    fn with_changes() -> Self {
        let sandbox = Self::new();
        let lines =
            |name: &str| -> Vec<String> { (1..=60).map(|n| format!("{name} line {n}")).collect() };
        let (mut alpha, mut beta) = (lines("alpha"), lines("beta"));
        sandbox.git(&["init", "-q"]);
        sandbox.write("alpha.txt", &(alpha.join("\n") + "\n"));
        sandbox.write("beta.txt", &(beta.join("\n") + "\n"));
        sandbox.git(&["add", "."]);
        sandbox.git(&["commit", "-qm", "First commit"]);
        alpha[4] = "alpha needle one\nalpha needle extra".into();
        alpha[13] = "alpha needle two".into();
        beta[29] = "beta changed".into();
        sandbox.write("alpha.txt", &(alpha.join("\n") + "\n"));
        sandbox.write("beta.txt", &(beta.join("\n") + "\n"));
        sandbox
    }

    fn work(&self) -> PathBuf {
        self.root.path().join("work")
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.work().join(name), text).expect("write file");
    }

    /// Read a file by its path in the sandbox. Scripts leave their notes above
    /// `work`, where revu does not see them as untracked files.
    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.root.path().join(name)).expect("read file")
    }

    /// Put an executable shell script first on `PATH`.
    fn script(&self, name: &str, body: &str) {
        let path = self.root.path().join("bin").join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("make executable");
    }

    fn command(&self, program: &str) -> Command {
        let bin = self.root.path().join("bin");
        let path = std::env::var("PATH").expect("PATH is set");
        let mut command = Command::new(program);
        command
            .current_dir(self.work())
            .env_clear()
            .env("PATH", format!("{}:{path}", bin.display()))
            .env("HOME", self.root.path().join("home"))
            .env("XDG_CONFIG_HOME", self.root.path().join("home"))
            .env("TERM", "xterm-256color")
            // Answers "is the background dark?" without querying the terminal.
            .env("COLORFGBG", "15;0")
            // Stops `revu ask` from opening a real window on a Mac.
            .env("SSH_CONNECTION", "test")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        for role in ["AUTHOR", "COMMITTER"] {
            command
                .env(format!("GIT_{role}_NAME"), "Test")
                .env(format!("GIT_{role}_EMAIL"), "test@example.com");
        }
        // Lets `just coverage` count what these runs execute.
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        command
    }

    fn git(&self, args: &[&str]) {
        let output = self.command("git").args(args).output().expect("run git");
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    /// Run a command with no terminal at all.
    fn piped(&self, program: &str, args: &[&str], input: &str) -> Output {
        let mut child = self
            .command(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn command");
        let mut stdin = child.stdin.take().expect("child stdin");
        stdin.write_all(input.as_bytes()).expect("write stdin");
        drop(stdin);
        child.wait_with_output().expect("wait for command")
    }

    fn revu(&self, args: &[&str]) -> Terminal {
        let mut argv = vec![REVU];
        argv.extend(args);
        self.terminal(&argv)
    }

    /// Start `revu ask` the way an agent does: in the background, no terminal.
    fn ask(&self, args: &[&str]) -> Child {
        let mut command = self.command(REVU);
        command.arg("ask").args(args).stdin(Stdio::null());
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        command.spawn().expect("spawn revu ask")
    }

    /// Run a revu command that needs no terminal, and return what it prints.
    #[track_caller]
    fn agent(&self, args: &[&str]) -> String {
        printed(self.piped(REVU, args, ""))
    }

    /// Run a command in a new terminal.
    fn terminal(&self, argv: &[&str]) -> Terminal {
        let mut command = self.command("sh");
        command.args(["-c", WRAPPER, "sh"]).args(argv);
        Terminal::spawn(command)
    }
}

#[track_caller]
fn printed(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).expect("utf-8 output")
}

/// Everything the terminal has received, raw and as a screen.
struct Display {
    parser: vt100::Parser,
    raw: Vec<u8>,
}

struct Terminal {
    child: Child,
    keyboard: File,
    display: Arc<Mutex<Display>>,
    reader: Option<JoinHandle<()>>,
    closing: Arc<AtomicBool>,
    // Held so the terminal stays open while programs come and go.
    device: Option<OwnedFd>,
}

impl Terminal {
    fn spawn(mut command: Command) -> Self {
        use rustix::fs::{Mode, OFlags};
        use rustix::io::{fcntl_setfd, FdFlags};
        use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};

        let controller = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("open pty");
        fcntl_setfd(&controller, FdFlags::CLOEXEC).expect("set close-on-exec");
        grantpt(&controller).expect("grant pty");
        unlockpt(&controller).expect("unlock pty");
        let name = ptsname(&controller, Vec::new()).expect("name pty");
        let flags = OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC;
        let device = rustix::fs::open(name.as_c_str(), flags, Mode::empty()).expect("open device");
        let size = rustix::termios::Winsize {
            ws_row: ROWS,
            ws_col: COLS,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        rustix::termios::tcsetwinsize(&device, size).expect("size pty");

        let stdio = || Stdio::from(device.try_clone().expect("clone device"));
        command.stdin(stdio()).stdout(stdio()).stderr(stdio());
        // SAFETY: the closure runs between fork and exec and makes only two
        // system calls, both async-signal-safe. It gives the child its own
        // session with this terminal, so `/dev/tty` and Ctrl-C work as usual.
        unsafe {
            command.pre_exec(|| {
                rustix::process::setsid()?;
                rustix::process::ioctl_tiocsctty(rustix::stdio::stdin())?;
                Ok(())
            });
        }
        let child = command.spawn().expect("spawn in terminal");

        let keyboard = File::from(controller);
        let display = Arc::new(Mutex::new(Display {
            parser: vt100::Parser::new(nonzero(ROWS), nonzero(COLS), 0),
            raw: Vec::new(),
        }));
        let mut output = keyboard.try_clone().expect("clone pty");
        let sink = Arc::clone(&display);
        let closing = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&closing);
        let reader = std::thread::spawn(move || {
            use rustix::event::{poll, PollFd, PollFlags, Timespec};

            let tick = Timespec {
                tv_sec: 0,
                tv_nsec: 20_000_000,
            };
            let mut buffer = [0; 8192];
            while !stop.load(Ordering::Relaxed) {
                let mut fds = [PollFd::new(&output, PollFlags::IN)];
                if !matches!(poll(&mut fds, Some(&tick)), Ok(1..)) {
                    continue;
                }
                // Reading fails or ends once the last program closes the terminal.
                let Ok(count @ 1..) = output.read(&mut buffer) else {
                    break;
                };
                let mut display = sink.lock().expect("display lock");
                display.parser.process(&buffer[..count]);
                display.raw.extend_from_slice(&buffer[..count]);
            }
        });
        Self {
            child,
            keyboard,
            display,
            reader: Some(reader),
            closing,
            device: Some(device),
        }
    }

    /// Take the terminal away while programs run in it, as closing its window does.
    fn close(mut self) {
        self.closing.store(true, Ordering::Relaxed);
        let reader = self.reader.take().expect("still open");
        reader.join().expect("reader ends");
        self.device = None;
        let null = File::open("/dev/null").expect("open /dev/null");
        // The last handle on the terminal's side.
        drop(std::mem::replace(&mut self.keyboard, null));
        // Dropping `self` would kill the programs, which must end by themselves.
        let _ = self.child.wait();
        std::mem::forget(self);
    }

    fn press(&mut self, keys: &str) {
        self.keyboard.write_all(keys.as_bytes()).expect("send keys");
    }

    /// Send a mouse event (SGR encoding) at a zero-based cell.
    fn mouse(&mut self, button: u8, column: u16, row: u16, end: char) {
        self.press(&format!("\x1b[<{button};{};{}{end}", column + 1, row + 1));
    }

    /// Drag over three lines of the diff, which copies them.
    #[track_caller]
    fn copy_three_lines(&mut self) {
        self.mouse(0, 60, 3, 'M');
        self.mouse(32, 60, 5, 'M');
        self.mouse(0, 60, 5, 'm');
        self.wait_for("copied 3 lines to clipboard");
    }

    /// What the terminal was told to put on the clipboard, in base64.
    fn clipboard(&self) -> Vec<String> {
        let raw = self.raw();
        let sequences = raw.split("\x1b]52;").skip(1);
        let text = |sequence: &str| {
            let end = sequence.find(['\x07', '\x1b']).expect("an end");
            let (_, text) = sequence[..end].split_once(';').expect("a text");
            text.to_string()
        };
        sequences.map(text).collect()
    }

    fn screen(&self) -> String {
        self.display
            .lock()
            .expect("display lock")
            .parser
            .screen()
            .contents()
    }

    fn raw(&self) -> String {
        String::from_utf8_lossy(&self.display.lock().expect("display lock").raw).into_owned()
    }

    #[track_caller]
    fn wait_until(&self, what: &str, done: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + TIMEOUT;
        let mut before = String::new();
        loop {
            let screen = self.screen();
            // Twice the same, or it may be a frame that is only half drawn.
            if done(&screen) && screen == before {
                return screen;
            }
            before.clone_from(&screen);
            assert!(Instant::now() < deadline, "no {what} on screen:\n{screen}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[track_caller]
    fn wait_for(&self, text: &str) -> String {
        self.wait_until(&format!("{text:?}"), |screen| screen.contains(text))
    }

    #[track_caller]
    fn wait_gone(&self, text: &str) -> String {
        self.wait_until(&format!("screen without {text:?}"), |screen| {
            !screen.contains(text)
        })
    }

    /// Wait for the program to exit with `status`, and check it gave the
    /// terminal back: normal screen, no mouse reporting, line editing on.
    #[track_caller]
    fn expect_exit(&self, status: i32) -> String {
        let screen = self.wait_for("wrapper-done");
        assert!(screen.contains(&format!("exit={status}")), "{screen}");
        assert!(!screen.contains("-icanon"), "still in raw mode:\n{screen}");
        assert!(!screen.contains("-echo "), "echo is still off:\n{screen}");
        let display = self.display.lock().expect("display lock");
        let state = display.parser.screen();
        assert!(!state.alternate_screen(), "still on the alternate screen");
        assert!(!state.hide_cursor(), "cursor is still hidden");
        assert_eq!(
            state.mouse_protocol_mode(),
            vt100::MouseProtocolMode::None,
            "mouse reporting is still on"
        );
        screen
    }

    #[track_caller]
    fn quit(mut self) {
        self.press("q");
        self.expect_exit(0);
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // The child leads its own process group, so this takes revu with it.
        let _ = kill_process_group(Pid::from_child(&self.child), Signal::KILL);
        let _ = self.child.wait();
    }
}

#[test]
fn diff_opens_navigates_and_quits_cleanly() {
    let sandbox = Sandbox::with_changes();
    let mut revu = sandbox.revu(&["diff", "--mode", "stack"]);
    let screen = revu.wait_for("file 1/2");
    assert!(screen.contains("+alpha needle one"), "{screen}");
    assert!(screen.contains("+beta changed"), "{screen}");

    revu.press("\t");
    let screen = revu.wait_for("file 2/2");
    assert!(!screen.contains("alpha needle"), "{screen}");
    revu.press("g");
    revu.wait_for("file 1/2");

    revu.press("?");
    revu.wait_for("toggle line numbers");
    // In help, `q` closes the overlay and must not quit.
    revu.press("q");
    revu.wait_gone("toggle line numbers");
    revu.quit();
}

#[test]
fn search_counts_and_steps_through_matches() {
    let sandbox = Sandbox::with_changes();
    let mut revu = sandbox.revu(&["diff", "--mode", "stack"]);
    revu.wait_for("file 1/2");
    revu.press("/needle");
    revu.wait_for("/needle  3 matches");
    revu.press("\r");
    revu.wait_for("/needle  1/3");
    revu.press("n");
    revu.wait_for("/needle  2/3");
    revu.press("N");
    revu.wait_for("/needle  1/3");
    // The first Esc only clears the search.
    revu.press("\x1b");
    revu.wait_for("file 1/2");
    revu.quit();
}

#[test]
fn split_view_keeps_line_numbers_right_across_a_fold() {
    let sandbox = Sandbox::with_changes();
    let mut revu = sandbox.revu(&["diff", "--mode", "split"]);
    // One line was added above, so the new side runs one ahead of the old side.
    let numbered = |screen: &str, old: usize| {
        let text = format!("alpha line {old}");
        screen.lines().any(|row| {
            let cells: Vec<&str> = row.split('│').map(str::trim).collect();
            cells.contains(&format!("{old}  {text}").as_str())
                && cells.contains(&format!("{}  {text}", old + 1).as_str())
        })
    };
    let screen = revu.wait_for("[SPLIT");
    assert!(screen.contains("▼ 2 unchanged lines"), "{screen}");
    assert!(numbered(&screen, 11), "after a collapsed fold:\n{screen}");

    revu.press("O");
    let screen = revu.wait_gone("▼ 2 unchanged lines");
    for old in 9..=11 {
        assert!(
            numbered(&screen, old),
            "line {old} when expanded:\n{screen}"
        );
    }
    revu.press("C");
    revu.wait_for("▼ 2 unchanged lines");
    revu.quit();
}

#[test]
fn display_toggles_are_remembered_next_time() {
    let sandbox = Sandbox::with_changes();
    let mut revu = sandbox.revu(&["diff", "--mode", "stack"]);
    revu.wait_for("[LN HDR]");
    revu.press("nw");
    revu.wait_for("[WRAP HDR]");
    revu.quit();

    let revu = sandbox.revu(&["diff", "--mode", "stack"]);
    revu.wait_for("[WRAP HDR]");
    revu.quit();
}

#[test]
fn config_wins_over_the_remembered_view() {
    let sandbox = Sandbox::with_changes();
    let start = || sandbox.revu(&["diff", "--mode", "stack"]);
    let mut revu = start();
    revu.wait_for("[LN HDR]");
    revu.press("nw");
    revu.wait_for("[WRAP HDR]");
    revu.quit();

    // This repository sets line numbers, so they are on every time, also after `n`.
    let config = sandbox.work().join(".revu/config.toml");
    fs::create_dir(config.parent().unwrap()).expect("create directory");
    fs::write(&config, "line_numbers = true\n").expect("write config");
    let mut revu = start();
    revu.wait_for("[LN WRAP HDR]");
    revu.press("n");
    revu.wait_for("[WRAP HDR]");
    revu.quit();
    let revu = start();
    revu.wait_for("[LN WRAP HDR]");
    revu.quit();

    // Where nothing sets them, they are still off, as `n` left them at first.
    fs::remove_file(&config).expect("remove config");
    let revu = start();
    revu.wait_for("[WRAP HDR]");
    revu.quit();
}

#[test]
fn live_refresh_picks_up_an_edit() {
    let sandbox = Sandbox::with_changes();
    let config = sandbox.root.path().join("home/revu/config.toml");
    fs::write(config, "live_interval_ms = 250\n").expect("write config");
    let revu = sandbox.revu(&["diff", "--mode", "stack"]);
    revu.wait_for("beta changed");
    let beta = sandbox.read("work/beta.txt");
    sandbox.write("beta.txt", &beta.replace("beta changed", "beta rewritten"));
    revu.wait_for("beta rewritten");
    revu.quit();
}

#[test]
fn reload_key_rereads_the_source() {
    let sandbox = Sandbox::with_changes();
    let diff = sandbox.piped("git", &["diff"], "");
    let patch = String::from_utf8(diff.stdout).expect("utf-8 diff");
    sandbox.write("change.patch", &patch);
    // A patch file never refreshes by itself, so only `r` can change the view.
    let mut revu = sandbox.revu(&["patch", "change.patch", "--mode", "stack"]);
    revu.wait_for("beta changed");
    sandbox.write(
        "change.patch",
        &patch.replace("beta changed", "beta reloaded"),
    );
    revu.press("r");
    revu.wait_for("beta reloaded");

    fs::remove_file(sandbox.work().join("change.patch")).expect("remove patch");
    revu.press("r");
    let screen = revu.wait_for("reload failed");
    assert!(screen.contains("beta reloaded"), "view was lost:\n{screen}");
    revu.quit();
}

#[test]
fn editor_opens_the_file_on_screen_and_returns() {
    let sandbox = Sandbox::with_changes();
    sandbox.script("nvim", r#"printf '%s\n' "$@" > ../editor-args"#);
    let mut revu = sandbox.terminal(&["env", "VISUAL=nvim", REVU, "diff", "--mode", "stack"]);
    revu.wait_for("file 1/2");
    revu.press("]");
    revu.wait_for("file 2/2");
    revu.press("e");
    // The second switch to the alternate screen is revu coming back.
    revu.wait_until("return from the editor", |_| {
        revu.raw().matches("\x1b[?1049h").count() == 2
    });
    revu.wait_for("file 2/2");
    let raw = revu.raw();
    let before_return = &raw[..raw.rfind("\x1b[?1049h").expect("returned")];
    assert!(
        before_return.rfind("\x1b[?25h") > before_return.rfind("\x1b[?25l"),
        "the editor started with a hidden cursor"
    );

    let args = sandbox.read("editor-args");
    let args: Vec<&str> = args.lines().collect();
    assert_eq!(args[0], "+27", "first line of beta.txt on screen");
    assert!(args[1].ends_with("/work/beta.txt"), "{args:?}");
    assert_eq!(args.len(), 2, "{args:?}");
    revu.quit();
}

#[test]
fn mouse_selects_a_file_and_copies_dragged_lines() {
    let sandbox = Sandbox::with_changes();
    let mut revu = sandbox.revu(&["diff", "--mode", "stack"]);
    revu.wait_for("file 1/2");
    // Row 0 is the sidebar's border, so the second file is on row 2.
    revu.mouse(0, 3, 2, 'M');
    revu.mouse(0, 3, 2, 'm');
    revu.wait_for("file 2/2");
    assert!(revu.clipboard().is_empty(), "a click must not copy");

    revu.copy_three_lines();
    assert_eq!(revu.clipboard().len(), 1);
    revu.quit();
}

/// Only tmux knows what it passes on, so this runs the real one, if it is there.
#[test]
fn a_copy_inside_tmux_reaches_the_clipboard_once() {
    let sandbox = Sandbox::with_changes();
    if sandbox.command("tmux").arg("-V").output().is_err() {
        eprintln!("skipped: there is no tmux");
        return;
    }
    let revu = [REVU, "diff", "--mode", "stack"];
    let copy = |argv: &[&str]| {
        let mut terminal = sandbox.terminal(argv);
        terminal.wait_for("file 1/2");
        terminal.copy_three_lines();
        let copied = terminal.clipboard();
        terminal.quit();
        copied
    };
    let outside = copy(&revu);
    assert_eq!(outside.len(), 1);

    // By default, tmux ignores the sequence that works outside it.
    for setting in ["external", "on", "off"] {
        let start = "tmux -u -f /dev/null -S ../tmux new-session";
        let mut tmux: Vec<&str> = start.split(' ').collect();
        tmux.extend(revu);
        tmux.extend([";", "set-option", "-s", "set-clipboard", setting]);
        // Takes revu and the server with it when the test fails.
        tmux.extend([";", "set-option", "destroy-unattached", "on"]);
        assert_eq!(copy(&tmux), outside, "set-clipboard {setting}");
    }
}

/// The parts that need an old tmux or a popup, with a stand-in.
#[test]
fn a_copy_is_wrapped_for_a_tmux_that_does_not_take_it() {
    let sandbox = Sandbox::with_changes();
    let copy = |variables: &[&str]| {
        let mut argv = vec!["env"];
        argv.extend(variables);
        argv.extend([REVU, "diff", "--mode", "stack"]);
        let mut revu = sandbox.terminal(&argv);
        revu.wait_for("file 1/2");
        revu.copy_three_lines();
        let raw = revu.raw();
        revu.quit();
        raw
    };
    let wrapped = "\x1bPtmux;\x1b\x1b]52;c;";

    let script = r#"printf '%s\n' "$@" > ../arguments; cat > ../text"#;
    sandbox.script("tmux", script);
    let raw = copy(&["TMUX=x", "TMUX_PANE=%3"]);
    assert!(!raw.contains(wrapped), "tmux has it already");
    let text = sandbox.read("text");
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    assert_eq!(lines.len(), 3, "{text}");
    assert!(lines[0].ends_with("alpha line 2"), "{text}");
    assert!(lines[2].ends_with("alpha line 4"), "{text}");
    assert!(sandbox.read("arguments").contains("set-clipboard"));

    // A popup, where the setting does not tell whether tmux takes the sequence.
    copy(&["TMUX=x"]);
    let arguments = sandbox.read("arguments");
    assert!(arguments.ends_with("load-buffer -w -\n"), "{arguments}");
    assert!(!arguments.contains("set-clipboard"), "{arguments}");

    sandbox.script("tmux", "echo 'unknown option -- w' >&2; exit 1");
    let raw = copy(&["TMUX=x", "TMUX_PANE=%3"]);
    assert!(raw.contains(wrapped), "tmux did not get it");
}

#[test]
fn folds_answer_to_the_click_or_key_on_them() {
    let sandbox = Sandbox::with_changes();
    let mut lines: Vec<String> = (1..=120).map(|n| format!("long line {n}")).collect();
    sandbox.write("long.txt", &(lines.join("\n") + "\n"));
    sandbox.git(&["add", "long.txt"]);
    sandbox.git(&["commit", "-qm", "Add long.txt"]);
    lines[59] = "changed".into();
    sandbox.write("long.txt", &(lines.join("\n") + "\n"));

    let mut revu = sandbox.revu(&["diff", "HEAD", "--mode", "stack", "--", "long.txt"]);
    let screen = revu.wait_for("file 1/1");
    let bars: Vec<u16> = (0..ROWS)
        .zip(screen.lines())
        .filter(|(_, line)| line.contains("unchanged lines"))
        .map(|(row, _)| row)
        .collect();
    let [first, _last] = bars[..] else {
        panic!("not two folds: {screen}");
    };
    // With wrapping on, a click on the empty space below does nothing, and a
    // click on a fold opens it.
    revu.press("w");
    revu.mouse(0, 60, ROWS - 3, 'M');
    revu.mouse(0, 60, ROWS - 3, 'm');
    revu.mouse(0, 60, first, 'M');
    revu.mouse(0, 60, first, 'm');
    revu.wait_for("long line 20");
    // The fold on the last row, with no other on screen.
    revu.press("G");
    let screen = revu.wait_for("long line 63");
    assert!(screen.contains("unchanged lines"), "{screen}");
    assert!(!screen.contains("long line 64"), "{screen}");
    revu.press("o");
    revu.wait_for("long line 64");
    revu.quit();
}

#[test]
fn an_opened_fold_stays_open_across_live_refresh() {
    let sandbox = Sandbox::with_changes();
    let config = sandbox.root.path().join("home/revu/config.toml");
    fs::write(config, "live_interval_ms = 250\n").expect("write config");
    let mut revu = sandbox.revu(&["diff", "--mode", "stack", "--", "beta.txt"]);
    let screen = revu.wait_for("file 1/1");
    // Two folds, around the change on line 30. Open the second.
    let bars = (0..ROWS).zip(screen.lines());
    let last = bars
        .filter(|(_, line)| line.contains("unchanged lines"))
        .last();
    let (row, _) = last.expect("a fold");
    revu.mouse(0, 60, row, 'M');
    revu.mouse(0, 60, row, 'm');
    revu.wait_for("beta line 40");

    // A change above adds a fold there. It must not open instead.
    let beta = sandbox.read("work/beta.txt");
    sandbox.write("beta.txt", &beta.replace("beta line 10\n", "beta edited\n"));
    let screen = revu.wait_for("beta edited");
    assert!(screen.contains("beta line 40"), "{screen}");
    assert!(!screen.contains("beta line 20"), "{screen}");
    revu.quit();
}

#[test]
fn show_reviews_the_named_commit_or_head() {
    let sandbox = Sandbox::with_changes();
    sandbox.git(&["commit", "-qam", "Second commit"]);
    let revu = sandbox.revu(&["show"]);
    let screen = revu.wait_for("file 1/2");
    assert!(screen.contains("Second commit"), "{screen}");
    revu.quit();

    let revu = sandbox.revu(&["show", "HEAD~1"]);
    let screen = revu.wait_for("file 1/2");
    assert!(screen.contains("First commit"), "{screen}");
    revu.quit();
}

#[test]
fn stash_show_reviews_the_latest_stash() {
    let sandbox = Sandbox::with_changes();
    sandbox.git(&["stash"]);
    let revu = sandbox.revu(&["stash", "show"]);
    let screen = revu.wait_for("file 1/2");
    assert!(screen.contains("alpha needle one"), "{screen}");
    revu.quit();
}

#[test]
fn difftool_compares_two_files_outside_a_repository() {
    let sandbox = Sandbox::new();
    sandbox.write("left.txt", "same\nbefore\n");
    sandbox.write("right.txt", "same\nafter\n");
    let revu = sandbox.revu(&["difftool", "left.txt", "right.txt", "--mode", "stack"]);
    let screen = revu.wait_for("file 1/1");
    assert!(screen.contains("-before"), "{screen}");
    assert!(screen.contains("+after"), "{screen}");
    assert!(screen.contains("── right.txt"), "{screen}");
    revu.quit();
}

#[test]
fn a_file_in_two_folders_has_its_own_name() {
    let sandbox = Sandbox::new();
    for (folder, text) in [("v1", "before\n"), ("v2", "after\n")] {
        fs::create_dir(sandbox.work().join(folder)).expect("create folder");
        sandbox.write(&format!("{folder}/x.txt"), text);
    }
    let revu = sandbox.revu(&["diff", "v1", "v2"]);
    revu.wait_for("── v1/x.txt → v2/x.txt");
    revu.quit();
}

/// The diff arrives on stdin, so revu has to find the keyboard elsewhere. That
/// path differs on macOS, where it once failed outright.
#[test]
fn git_pager_reads_keys_from_the_terminal() {
    let sandbox = Sandbox::with_changes();
    let pager = format!("core.pager='{REVU}' pager --mode stack");
    let mut git = sandbox.terminal(&["git", "-c", &pager, "diff"]);
    git.wait_for("file 1/2");
    git.press("]");
    git.wait_for("file 2/2");
    git.quit();
}

#[test]
fn pager_hands_other_text_on() {
    let sandbox = Sandbox::with_changes();
    sandbox.script("fake-pager", "echo fake-pager-start; cat");
    let pipeline = r#"echo plain words | REVU_TEXT_PAGER=fake-pager "$0" pager"#;
    let revu = sandbox.terminal(&["sh", "-c", pipeline, REVU]);
    let screen = revu.expect_exit(0);
    assert!(screen.contains("fake-pager-start\nplain words"), "{screen}");

    // With its output redirected it must pass even a diff through untouched.
    let diff = sandbox.piped("git", &["diff", "--color=always"], "");
    let text = String::from_utf8(diff.stdout).expect("utf-8 diff");
    let output = sandbox.piped(REVU, &["pager"], &text);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), text);
}

#[test]
fn pr_diff_comes_from_the_gh_command() {
    let sandbox = Sandbox::with_changes();
    sandbox.script(
        "gh",
        r#"echo "$@" >> ../gh-args; [ "$2" = view ] || git diff"#,
    );
    let revu = sandbox.revu(&["diff", "--pr", "7"]);
    revu.wait_for("beta changed");
    let calls = sandbox.read("gh-args");
    assert!(calls.contains("pr diff 7\n"), "{calls}");
    revu.quit();

    sandbox.script("gh", "echo no such pull request >&2; exit 1");
    let revu = sandbox.revu(&["diff", "--pr", "7"]);
    let screen = revu.expect_exit(1);
    assert!(screen.contains("no such pull request"), "{screen}");
}

#[test]
fn interrupts_restore_the_terminal() {
    let sandbox = Sandbox::with_changes();
    let mut revu = sandbox.revu(&["diff"]);
    revu.wait_for("file 1/2");
    revu.press("\x03");
    revu.expect_exit(0);

    let record_pid = r#"echo $$ > ../pid; exec "$0" diff"#;
    let revu = sandbox.terminal(&["sh", "-c", record_pid, REVU]);
    revu.wait_for("file 1/2");
    let pid = sandbox.read("pid").trim().parse().expect("pid");
    let pid = Pid::from_raw(pid).expect("nonzero pid");
    kill_process(pid, Signal::TERM).expect("send SIGTERM");
    // 128 + 15: it still reports dying from the signal.
    revu.expect_exit(143);
}

#[test]
fn closing_the_terminal_ends_the_review() {
    let sandbox = Sandbox::with_changes();
    let record_pid = r#"echo $$ > ../pid; exec "$0" diff HEAD --mode stack"#;
    let mut revu = sandbox.terminal(&["sh", "-c", record_pid, REVU]);
    revu.wait_for("file 1/2");
    revu.press("aj\rhalf a thou");
    revu.wait_for("half a thou");
    revu.close();

    let pid = sandbox.read("pid").trim().parse().expect("pid");
    let pid = Pid::from_raw(pid).expect("nonzero pid");
    let deadline = Instant::now() + TIMEOUT;
    while rustix::process::test_kill_process(pid).is_ok() {
        if Instant::now() > deadline {
            let _ = kill_process(pid, Signal::KILL);
            panic!("revu still runs without its terminal");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let comments = sandbox.agent(&["comments"]);
    assert!(comments.contains("half a thou"), "{comments}");
}

#[test]
fn errors_are_reported_without_opening_the_ui() {
    let sandbox = Sandbox::new();
    let output = sandbox.piped(REVU, &["diff"], "");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.starts_with("revu: "), "{stderr}");
    assert!(stderr.contains("not a git repository"), "{stderr}");

    let sandbox = Sandbox::with_changes();
    let output = sandbox.piped(REVU, &["diff"], "");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("output is not a terminal"), "{stderr}");
    assert!(output.stdout.is_empty(), "{output:?}");
}

#[test]
fn comments_are_shown_copied_and_printed_on_quit() {
    let sandbox = Sandbox::with_changes();
    let mut revu = sandbox.revu(&["diff", "--mode", "stack"]);
    revu.wait_for("a comment");
    // The cursor starts on the first change, a removed line; the next is added.
    revu.press("a");
    revu.wait_for("removed line 5  j/k move");
    revu.press("j\r");
    revu.wait_for("Comment on line 5 ");
    // Keys that are commands elsewhere are just text here.
    revu.press("quit? no\r");
    let screen = revu.wait_for("┃ quit? no");
    let rows: Vec<&str> = screen.lines().collect();
    let commented = rows.iter().position(|row| row.contains("┃ quit? no"));
    let above = rows[commented.expect("comment row") - 1];
    assert!(above.contains("+alpha needle one"), "{screen}");

    // A second one, further down, then edit it.
    revu.press("jjarename\r");
    revu.wait_for("┃ rename");
    revu.press("a this\r");
    revu.wait_for("┃ rename this");
    revu.press("y");
    revu.wait_for("copied 2 comments to clipboard");
    assert_eq!(revu.clipboard().len(), 1);
    // Esc only puts the cursor away.
    revu.press("\x1b");
    revu.wait_for("2 comments  o fold");

    revu.press("q");
    let screen = revu.expect_exit(0);
    let expected = "alpha.txt:5\n> alpha needle one\nquit? no\n\n\
                    alpha.txt:7\n> alpha line 6\nrename this\n";
    assert!(screen.contains(expected), "{screen}");
}

#[test]
fn comments_are_saved_to_a_file() {
    let sandbox = Sandbox::with_changes();
    let args = ["diff", "--mode", "stack", "--comments", "../review.txt"];
    let mut revu = sandbox.revu(&args);
    revu.wait_for("file 1/2");
    revu.press("aakeep\r");
    revu.wait_for("┃ keep");
    revu.press("jadrop\r");
    revu.wait_for("┃ drop");
    revu.press("x");
    revu.wait_for("comment deleted");
    revu.wait_gone("┃ drop");
    // Ctrl-C in the middle of a comment must not lose it.
    revu.press("jahalf");
    revu.wait_for("half█");
    revu.press("\x03");
    let screen = revu.expect_exit(0);
    assert!(screen.contains("2 comments saved to ../review.txt"));
    assert_eq!(
        sandbox.read("review.txt"),
        "alpha.txt:5 (removed line)\n> alpha line 5\nkeep\n\n\
         alpha.txt:6\n> alpha needle extra\nhalf\n"
    );

    // No comments leave an empty file, not the last review's.
    let revu = sandbox.revu(&args);
    revu.wait_for("file 1/2");
    revu.quit();
    assert_eq!(sandbox.read("review.txt"), "");

    // When the file cannot be written, the comments are printed instead.
    let mut revu = sandbox.revu(&["diff", "--comments", "missing/review.txt"]);
    revu.wait_for("file 1/2");
    revu.press("aarescued\rq");
    let screen = revu.expect_exit(1);
    assert!(screen.contains("rescued"), "{screen}");
    assert!(screen.contains("cannot save comments to missing/review.txt"));
}

#[test]
fn a_comment_survives_live_refresh() {
    let sandbox = Sandbox::with_changes();
    let config = sandbox.root.path().join("home/revu/config.toml");
    fs::write(config, "live_interval_ms = 250\n").expect("write config");
    let mut revu = sandbox.revu(&["diff", "--mode", "stack"]);
    revu.wait_for("file 1/2");
    revu.press("ajafix");
    revu.wait_for("Comment on line 5 ");
    let alpha = sandbox.read("work/alpha.txt");
    let grown = format!("new top\n{alpha}");
    sandbox.write("alpha.txt", &grown);
    // Several refresh intervals: the view must hold still under the prompt.
    std::thread::sleep(Duration::from_millis(1000));
    assert!(!revu.screen().contains("new top"), "{}", revu.screen());
    revu.press(" me\r");
    revu.wait_for("┃ fix me");
    revu.wait_for("+new top");
    revu.wait_for(" line 6  Enter edit comment");

    sandbox.write("alpha.txt", &grown.replace("needle one", "fixed"));
    revu.wait_for("┃ outdated: fix me");
    revu.press("q");
    let screen = revu.expect_exit(0);
    let expected = "alpha.txt:6 (no longer in the diff)\n> alpha needle one\nfix me\n";
    assert!(screen.contains(expected), "{screen}");
}

#[test]
fn split_view_comments_on_either_side() {
    let sandbox = Sandbox::with_changes();
    let mut revu = sandbox.revu(&["diff", "--mode", "split"]);
    revu.wait_for("[SPLIT");
    revu.press("a");
    revu.wait_for("\n line 5  j/k move");
    revu.press("\x1b[D");
    revu.wait_for("removed line 5  j/k move");
    revu.press("aold side\r");
    revu.wait_for("┃ on the removed line: old side");

    // A click puts the cursor on the side it lands on.
    let screen = revu.screen();
    let row = screen.lines().position(|l| l.contains("+alpha needle two"));
    let row = row.expect("second change") as u16;
    // The new side is one line ahead of the old one.
    for (column, label) in [(130, "\n line 15  j/k"), (40, "removed line 14  j/k")] {
        revu.mouse(0, column, row, 'M');
        revu.mouse(0, column, row, 'm');
        revu.wait_for(label);
    }
    revu.quit();
}

#[test]
fn pasted_text_never_runs_as_commands() {
    let sandbox = Sandbox::with_changes();
    let mut revu = sandbox.revu(&["diff", "--mode", "stack"]);
    revu.wait_for("file 1/2");
    revu.press("\x1b[200~q\x1b[201~");
    revu.press("aa\x1b[200~first\nq\nlast\x1b[201~");
    let screen = revu.wait_for("last█");
    assert!(
        screen.contains("\n  first") && screen.contains("\n  q "),
        "{screen}"
    );
    revu.press("\r");
    let screen = revu.wait_for("┃ first");
    assert!(
        screen.contains("┃   q") && screen.contains("┃   last"),
        "{screen}"
    );
    revu.press("\x1b/\x1b[200~needle\x1b[201~");
    revu.wait_for("/needle  3 matches");
    revu.press("\r\x1b");
    revu.quit();
}

#[test]
fn an_agent_asks_gets_comments_and_replies() {
    let sandbox = Sandbox::with_changes();
    let mut revu = sandbox.revu(&["diff", "HEAD", "--mode", "stack"]);
    revu.wait_for("file 1/2");
    let ask = sandbox.ask(&[]);
    revu.wait_for("agent waiting: S sends");
    revu.press("aj\rrename this\r");
    revu.wait_for("┃ rename this");
    revu.press("Asplit it up\r");
    revu.wait_for("┃ split it up");
    revu.press("S");
    revu.wait_for("sent 2 comments to your agent");
    let output = printed(ask.wait_with_output().expect("wait for ask"));
    assert!(
        output.starts_with(
            "2 comments from the reviewer:\n\n\
             #2 The change as a whole\nsplit it up\n\n\
             #1 alpha.txt:5\n> alpha needle one\nrename this\n"
        ),
        "{output}"
    );
    assert!(output.contains("revu reply <number>"), "{output}");
    revu.wait_gone("agent waiting");

    // Answers appear while revu stays open, and a reply goes back.
    sandbox.agent(&["reply", "1", "Renamed", "it."]);
    revu.wait_for("┃ agent: Renamed it.");
    let ask = sandbox.ask(&[]);
    revu.wait_for("agent waiting");
    revu.wait_for("agent waiting: S sends  line 5  Enter reply");
    revu.press("\r");
    revu.wait_for("Reply on line 5");
    revu.press("not quite\r");
    revu.wait_for("┃ you: not quite");
    revu.press("q");
    let screen = revu.expect_exit(0);
    assert!(screen.contains("1 comment sent to your agent"), "{screen}");
    let output = printed(ask.wait_with_output().expect("wait for ask"));
    let thread = "rename this\nagent: Renamed it.\nreviewer: not quite\n";
    assert!(output.contains(thread), "{output}");
    assert!(!output.contains("split it up"), "sent twice: {output}");

    let error = sandbox.piped(REVU, &["reply", "9", "what"], "");
    assert!(!error.status.success(), "{error:?}");
}

#[test]
fn a_review_without_comments_ends_the_wait() {
    let sandbox = Sandbox::with_changes();
    let ask = sandbox.ask(&["--wait"]);
    let revu = sandbox.revu(&[]);
    revu.wait_for("agent waiting");
    revu.quit();
    let output = printed(ask.wait_with_output().expect("wait for ask"));
    assert_eq!(output, "The reviewer finished without comments.\n");
}

#[test]
fn comments_left_earlier_are_handed_over_at_once() {
    let sandbox = Sandbox::with_changes();
    let mut revu = sandbox.revu(&[]);
    revu.wait_for("file 1/2");
    revu.press("aafix\r");
    revu.wait_for("┃ fix");
    revu.press("q");
    let screen = revu.expect_exit(0);
    assert!(screen.contains("tell it: run `revu ask`"), "{screen}");
    // It is still there the next time, and is not printed again.
    let mut revu = sandbox.revu(&[]);
    revu.wait_for("┃ fix");
    revu.press("q");
    let screen = revu.expect_exit(0);
    assert!(!screen.contains("alpha.txt:5"), "{screen}");

    let output = sandbox.agent(&["ask"]);
    assert!(
        output.starts_with("1 comment from the reviewer"),
        "{output}"
    );

    // Once the change is committed, the comment has done its job.
    sandbox.git(&["commit", "-qam", "Second commit"]);
    sandbox.write("alpha.txt", "short\n");
    let revu = sandbox.revu(&[]);
    revu.wait_for("file 1/1");
    revu.quit();
    assert_eq!(sandbox.agent(&["comments"]), "There are no comments.\n");
}

#[test]
fn ask_opens_a_tmux_pane_or_says_what_to_do() {
    let sandbox = Sandbox::with_changes();
    let output = sandbox.piped(REVU, &["ask"], "");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("run `revu ask --wait`"), "{stderr}");

    let tmux = r#"case $1 in display-message) echo 200;; *) printf '%s\n' "$@" > ../tmux;; esac"#;
    sandbox.script("tmux", tmux);
    let mut command = sandbox.command(REVU);
    command
        .args(["ask"])
        .env("TMUX", "x")
        .env("TMUX_PANE", "%3");
    command.stdin(Stdio::null()).stdout(Stdio::piped());
    let ask = command.spawn().expect("spawn revu ask");
    let revu = sandbox.revu(&["diff", "HEAD"]);
    revu.wait_for("agent waiting");
    revu.quit();
    let output = printed(ask.wait_with_output().expect("wait for ask"));
    assert!(output.contains("without comments"), "{output}");
}

#[test]
fn notes_from_the_agent_are_shown_on_their_lines() {
    let sandbox = Sandbox::with_changes();
    sandbox.agent(&["note", "beta.txt:30", "Kept", "on", "purpose."]);
    let revu = sandbox.revu(&["diff", "HEAD", "--mode", "stack"]);
    let screen = revu.wait_for("┃ agent: Kept on purpose.");
    let rows: Vec<&str> = screen.lines().collect();
    let note = rows.iter().position(|row| row.contains("┃ agent:"));
    assert!(rows[note.expect("note") - 1].contains("+beta changed"));
    revu.quit();
    let output = sandbox.piped(REVU, &["note", "beta.txt:900", "x"], "");
    assert!(!output.status.success(), "{output:?}");
}

#[test]
fn plain_revu_picks_what_there_is_to_review() {
    let sandbox = Sandbox::with_changes();
    // Staged changes count: `git add` must not empty the review.
    sandbox.git(&["add", "alpha.txt"]);
    let revu = sandbox.revu(&[]);
    revu.wait_for("file 1/2");
    revu.quit();

    sandbox.git(&["branch", "-M", "main"]);
    sandbox.git(&["checkout", "-qb", "topic"]);
    sandbox.git(&["commit", "-qam", "Second commit"]);
    sandbox.write("gamma.txt", "gamma\n");
    sandbox.git(&["add", "."]);
    sandbox.git(&["commit", "-qm", "Third commit"]);
    let revu = sandbox.revu(&[]);
    let screen = revu.wait_for("file 1/3");
    assert!(!screen.contains("Third commit"), "{screen}");
    revu.quit();

    sandbox.git(&["branch", "-M", "main"]);
    let revu = sandbox.revu(&[]);
    revu.wait_for("Third commit");
    revu.quit();
}

#[test]
fn a_range_of_lines_takes_one_comment() {
    let sandbox = Sandbox::with_changes();
    let mut revu = sandbox.revu(&["diff", "--mode", "stack"]);
    revu.wait_for("file 1/2");
    revu.press("ajvj");
    revu.wait_for("lines to line 6  j/k extend");
    revu.press("\rboth\r");
    revu.wait_for("┃ both");
    revu.press("q");
    let screen = revu.expect_exit(0);
    let expected = "alpha.txt:5-6\n> +alpha needle one\n> +alpha needle extra\nboth\n";
    assert!(screen.contains(expected), "{screen}");
}

/// A terminal obeys a backspace, so a line could show other code than it holds.
#[test]
fn a_diff_cannot_disguise_its_code() {
    let sandbox = Sandbox::with_changes();
    let covered = format!("steal(key);{}check(key);", "\x08".repeat(11));
    let text = format!("{covered}\nx();\rCOVER\u{9b}2J\n");
    sandbox.write("a\x08me.txt", &text);
    sandbox.git(&["add", "."]);
    let revu = sandbox.revu(&["diff", "HEAD", "--mode", "stack", "--", "a\x08me.txt"]);
    let screen = revu.wait_for("steal(key);<U+0008>");
    assert!(screen.contains("x();<U+000D>COVER<U+009B>2J"), "{screen}");
    assert!(screen.contains("a<U+0008>me.txt"), "{screen}");
    revu.quit();
}

/// Neither can a long line keep code out of sight, in any layout.
#[test]
fn a_line_longer_than_the_window_is_marked_and_can_be_read() {
    let sandbox = Sandbox::with_changes();
    let line = format!("check(key);{}steal(key);", " ".repeat(130));
    let alpha = sandbox.read("work/alpha.txt");
    sandbox.write("alpha.txt", &format!("{line}\n{alpha}"));
    for mode in ["stack", "split", "vertical"] {
        let mut revu = sandbox.revu(&["diff", "--mode", mode, "--no-wrap", "--", "alpha.txt"]);
        let long_row = |screen: String, text| {
            let row = screen.lines().find(|row| row.contains(text));
            row.expect("long line").to_string()
        };
        let row = long_row(revu.wait_for("check(key);"), "check(key);");
        assert!(row.ends_with('›') && !row.contains("steal"), "{row}");

        revu.press(&"\x1b[C".repeat(15));
        let row = long_row(revu.wait_for("steal(key);"), "steal(key);");
        assert!(row.contains('‹') && !row.contains('›'), "{row}");
        revu.press(&"\x1b[D".repeat(15));
        revu.wait_for("check(key);");

        revu.press("/steal\r");
        revu.wait_for("steal(key);");
        revu.press("w");
        let screen = revu.wait_for("check(key);");
        assert!(screen.contains("steal(key);"), "{screen}");
        assert!(!screen.contains('›'), "{screen}");
        revu.quit();
    }
}

#[test]
fn reviewed_files_fold_until_they_change() {
    let sandbox = Sandbox::with_changes();
    let mut revu = sandbox.revu(&["diff", "HEAD", "--mode", "stack"]);
    revu.wait_for("file 1/2");
    revu.press("R");
    revu.wait_for("file 2/2  1 reviewed");
    revu.press("g");
    let screen = revu.wait_for("lines hidden (reviewed)");
    assert!(screen.contains("✓ alpha.txt"), "{screen}");
    assert!(!screen.contains("+alpha needle one"), "{screen}");
    revu.quit();

    let alpha = sandbox.read("work/alpha.txt");
    sandbox.write("alpha.txt", &alpha.replace("needle one", "needle new"));
    let revu = sandbox.revu(&["diff", "HEAD", "--mode", "stack"]);
    let screen = revu.wait_for("+alpha needle new");
    assert!(!screen.contains("reviewed"), "{screen}");
    revu.quit();
}

#[test]
fn a_pull_request_review_is_submitted_through_gh() {
    let sandbox = Sandbox::with_changes();
    let gh = r#"case "$1 $2" in
"pr view") echo "{\"number\": 7, \"headRefOid\": \"$(cat ../head)\"}";;
"pr diff") git diff;;
"api --method") echo "$@" > ../api; cat > ../review;;
esac"#;
    sandbox.script("gh", gh);
    let head = sandbox.root.path().join("head");
    fs::write(&head, "abc123").expect("write head");
    let mut revu = sandbox.revu(&["pr", "--mode", "stack"]);
    revu.wait_for("file 1/2");
    revu.press("aj\rwhy?\r");
    revu.wait_for("┃ why?");
    revu.press("S");
    revu.wait_for("To GitHub, and approve");

    // Code pushed after the diff was loaded must not be approved unseen.
    fs::write(&head, "def456").expect("write head");
    revu.press("j\r");
    revu.wait_for("has new commits");
    assert!(!sandbox.root.path().join("review").exists());
    revu.press("r");
    revu.wait_for("file 1/2");
    revu.press("Sjj\r");
    revu.wait_for("requested changes on PR 7 with 1 comment");
    let api = sandbox.read("api");
    assert!(
        api.contains("repos/{owner}/{repo}/pulls/7/reviews"),
        "{api}"
    );
    let review = sandbox.read("review");
    for part in [
        r#""event":"REQUEST_CHANGES""#,
        r#""commit_id":"def456""#,
        r#""line":5"#,
        r#""body":"why?""#,
    ] {
        assert!(review.contains(part), "no {part} in {review}");
    }
    assert!(
        !revu.screen().contains("┃ why?"),
        "submitted but still here"
    );
    revu.quit();
}

#[test]
fn setup_teaches_the_agents_that_are_installed() {
    let sandbox = Sandbox::new();
    let output = sandbox.piped(REVU, &["setup"], "");
    assert!(!output.status.success(), "{output:?}");
    fs::create_dir(sandbox.root.path().join("home/.claude")).expect("create directory");
    sandbox.agent(&["setup"]);
    let skill = sandbox.read("home/.claude/skills/revu/SKILL.md");
    assert!(
        skill.contains("allowed-tools: Bash(revu ask *) "),
        "{skill}"
    );
    // Nothing that opens a file of the agent's choice, or writes one.
    assert!(!skill.contains("Bash(revu *)"), "{skill}");
    assert!(!sandbox.root.path().join("home/.agents").exists());
}

#[test]
fn an_installed_skill_stays_current_unless_it_was_edited() {
    let sandbox = Sandbox::with_changes();
    let file = sandbox
        .root
        .path()
        .join("home/.claude/skills/revu/SKILL.md");
    sandbox.agent(&["comments"]);
    assert!(!file.exists(), "only `revu setup` installs it");
    fs::create_dir(sandbox.root.path().join("home/.claude")).expect("create directory");
    sandbox.agent(&["setup"]);
    let current = fs::read_to_string(&file).expect("read skill");

    // As an older version would have written it.
    let old = "---\nallowed-tools: Bash(revu *)\n---\nOld skill.\n";
    let sum = "54d7465fdfb8bf62702f0c5e114411a105fe5b2b";
    let (_, mark) = current.split_once("\n<!-- Written by").expect("mark");
    let (mark, _) = mark.split_once("<!-- revu ").expect("stamp");
    let installed = format!("{old}\n<!-- Written by{mark}<!-- revu 0.5.0 {sum} -->\n");
    fs::write(&file, &installed).expect("write skill");
    sandbox.agent(&["comments"]);
    assert_eq!(fs::read_to_string(&file).expect("read skill"), current);

    let edited = installed.replace("Old", "My");
    fs::write(&file, &edited).expect("write skill");
    sandbox.agent(&["comments"]);
    assert_eq!(fs::read_to_string(&file).expect("read skill"), edited);
}

#[test]
fn the_agent_reviews_first_and_the_user_decides() {
    let sandbox = Sandbox::with_changes();
    let changes = sandbox.agent(&["changes"]);
    assert!(changes.contains("     5 +alpha needle one\n"), "{changes}");
    assert!(changes.contains("   -30 -beta line 30\n"), "{changes}");

    // One bad place refuses the whole list.
    let list = "alpha.txt:5 Wrong needle.\nalpha.txt:900 Nowhere.\n";
    let output = sandbox.piped(REVU, &["note"], list);
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(sandbox.agent(&["comments"]), "There are no comments.\n");

    // A second review replaces the first one's findings.
    for last in ["Old remark.", "Lost line."] {
        let list = format!("alpha.txt:5 Wrong needle.\nalpha.txt:15 Fine?\nbeta.txt:-30 {last}\n");
        printed(sandbox.piped(REVU, &["note"], &list));
    }
    let mut revu = sandbox.revu(&["diff", "HEAD", "--mode", "stack"]);
    // It opens at the first finding, ready for an answer.
    let screen = revu.wait_for("line 5  f fix it");
    assert!(screen.contains("(3 left)"), "{screen}");
    revu.press("\x1b");
    let screen = revu.wait_for("3 findings (. next)");
    assert!(screen.contains("┃ agent: Wrong needle."), "{screen}");
    assert!(!screen.contains("Old remark."), "{screen}");

    // Hidden findings cannot be hit by accident.
    revu.press("F");
    revu.wait_for("findings are hidden");
    revu.wait_gone("┃ agent:");
    revu.press(".");
    revu.wait_for("no comments on the lines shown");
    revu.press("F");
    revu.wait_for("┃ agent: Wrong needle.");

    let ask = sandbox.ask(&[]);
    revu.wait_for("agent waiting");
    revu.press(".");
    revu.wait_for(" line 5  f fix it");
    revu.press("f");
    revu.wait_for("┃ you: Fix this.");
    revu.press(".");
    revu.wait_for(" line 15  f fix it");
    revu.press("x");
    revu.wait_gone("┃ agent: Fine?");
    revu.press(",");
    revu.wait_for(" line 5  Enter reply");
    revu.press(",");
    revu.wait_for("removed line 30  f fix it");
    revu.press("q");
    revu.expect_exit(0);
    let output = printed(ask.wait_with_output().expect("wait for ask"));
    assert!(
        output.starts_with("1 comment from the reviewer"),
        "{output}"
    );
    let thread = "agent: Wrong needle.\nreviewer: Fix this.\n";
    assert!(output.contains(thread), "{output}");
    assert!(!output.contains("Lost line."), "{output}");
}

/// A company's own GitLab: its address says nothing about what runs there.
fn with_company_gitlab() -> Sandbox {
    let sandbox = Sandbox::with_changes();
    let url = "git@git.example.com:team/app.git";
    sandbox.git(&["remote", "add", "origin", url]);
    let glab = r#"echo "$@" >> ../glab-args
case "$*" in
"api projects/:fullpath") echo "{}";;
"mr view "*) echo "{\"iid\": 7, \"project_id\": 3, \"diff_refs\": {\"base_sha\": \"b\", \"start_sha\": \"s\", \"head_sha\": \"$(cat ../head)\"}}";;
"mr diff "*) git diff;;
*GET*/draft_notes) echo "[]";;
*POST*/draft_notes*--input*) cat >> ../sent; echo >> ../sent
  case "$*" in *bulk_publish*) ;; *) echo '{"id": 5, "author_id": 9, "position": {"new_path": "x"}}';; esac;;
*GET*/reviewers) echo '[{"user": {"id": 9}, "state": "requested_changes"}]';;
*/approve*) cat >> ../sent; [ ! -e ../no-approval ] || { echo "401 Unauthorized" >&2; exit 1; };;
*) echo "unexpected: $*" >&2; exit 1;;
esac"#;
    sandbox.script("glab", glab);
    sandbox.script("gh", "echo no >&2; exit 1");
    fs::write(sandbox.root.path().join("head"), "abc123").expect("write head");
    sandbox
}

#[test]
fn the_same_commands_review_on_a_companys_gitlab() {
    let sandbox = with_company_gitlab();
    // Either word works on either host.
    for command in ["pr", "mr"] {
        let revu = sandbox.revu(&[command, "--mode", "stack"]);
        revu.wait_for("file 1/2");
        revu.quit();
    }
    let mut revu = sandbox.revu(&["pr", "--mode", "stack"]);
    revu.wait_for("file 1/2");
    revu.press("aj\rwhy?\r");
    revu.wait_for("┃ why?");
    revu.press("S");
    revu.wait_for("To GitLab, and request changes");

    fs::write(sandbox.root.path().join("head"), "def456").expect("write head");
    revu.press("\r");
    revu.wait_for("the merge request has new commits");
    assert!(!sandbox.root.path().join("sent").exists());
    revu.press("r");
    revu.wait_for("file 1/2");
    revu.press("Sjj\r");
    revu.wait_for("requested changes on MR 7 with 1 comment");
    let sent = sandbox.read("sent");
    for part in [
        r#""note":"why?""#,
        r#""new_line":5"#,
        r#""head_sha":"def456""#,
        r#""reviewer_state":"requested_changes""#,
    ] {
        assert!(sent.contains(part), "no {part} in {sent}");
    }
    let calls = sandbox.read("glab-args");
    let publish = "projects/3/merge_requests/7/draft_notes/bulk_publish";
    assert!(calls.contains(publish), "{calls}");

    // Comments that arrived are not kept, even if the approval was refused.
    fs::write(sandbox.root.path().join("no-approval"), "").expect("write marker");
    revu.press("aj\rfine\r");
    revu.wait_for("┃ fine");
    revu.press("Sj\r");
    revu.wait_for("submitted 1 comment to MR 7, but not approved");
    revu.wait_gone("┃ fine");
    revu.quit();
}

#[test]
fn an_unknown_host_says_how_to_sign_in() {
    let sandbox = with_company_gitlab();
    sandbox.script("glab", "echo no such host >&2; exit 1");
    let output = sandbox.piped(REVU, &["pr"], "");
    let error = String::from_utf8_lossy(&output.stderr).into_owned();
    let login = "glab auth login --hostname git.example.com";
    assert!(
        error.contains("cannot tell what runs at git.example.com"),
        "{error}"
    );
    assert!(error.contains(login), "{error}");

    // The repository's own files give it away.
    sandbox.write(".gitlab-ci.yml", "");
    let output = sandbox.piped(REVU, &["pr"], "");
    let error = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(error.contains("no such host"), "{error}");
    assert!(error.contains(&format!("run `{login}`")), "{error}");
    assert!(!error.contains("GitHub"), "{error}");
}

#[test]
fn a_pull_request_shows_its_description_checks_and_discussion() {
    let sandbox = Sandbox::with_changes();
    let threads = |body: &str| {
        format!(
            r#"{{"data": {{"repository": {{"pullRequest": {{"reviewThreads": {{"nodes": [
            {{"isResolved": false, "isOutdated": false, "path": "alpha.txt", "line": 5,
              "diffSide": "RIGHT", "comments": {{"nodes": [
                {{"author": {{"login": "dana"}}, "body": "{body}"}}]}}}}]}}}}}}}}}}"#
        )
    };
    let root = sandbox.root.path();
    // Two pages, as `gh api --paginate` prints them.
    let pages = threads("Is this \\u001b[31mright?") + &threads("Second page");
    fs::write(root.join("threads"), pages).expect("write threads");
    let about = r#"{"title": "Fix the letters", "state": "OPEN", "isDraft": false,
        "author": {"login": "eve"}, "headRefName": "letters", "baseRefName": "main",
        "body": "They were wrong.", "comments": [], "reviews": [
        {"author": {"login": "dana"}, "body": "", "state": "APPROVED",
         "authorAssociation": "OWNER"}]}"#;
    fs::write(root.join("about"), about).expect("write about");
    let gh = r#"case "$*" in
*statusCheckRollup*) echo '{"statusCheckRollup": [
  {"name": "mac", "status": "COMPLETED", "conclusion": "FAILURE"},
  {"context": "lint", "state": "SUCCESS"}]}';;
*headRefOid*) echo '{"headRefOid": "abc"}';;
"pr view"*) cat ../about;;
"pr diff"*) git diff;;
"api graphql"*) cat ../threads;;
esac"#;
    sandbox.script("gh", gh);
    let mut revu = sandbox.revu(&["pr", "7", "--mode", "stack"]);
    let screen = revu.wait_for("PR 7: Fix the letters");
    eprintln!("{screen}");
    for part in [
        "open, by @eve: letters into main",
        "Checks: 1 failed (mac), 1 passed",
        "│ They were wrong.",
        "┃ @dana approved",
    ] {
        assert!(screen.contains(part), "no {part:?} in\n{screen}");
    }
    revu.press(".");
    let screen = revu.wait_for("┃ @dana: Is this [31mright?");
    eprintln!("{screen}");
    assert!(screen.contains("┃ @dana: Second page"), "{screen}");
    assert!(screen.contains("line 5"), "{screen}");
    revu.quit();

    // What cannot be loaded does not stand in the way of the review.
    let gh = r#"case "$*" in
*headRefOid*) echo '{"headRefOid": "abc"}';;
"pr diff"*) git diff;;
*) echo "no access" >&2; exit 1;;
esac"#;
    sandbox.script("gh", gh);
    let revu = sandbox.revu(&["pr", "7"]);
    let screen = revu.wait_for("its description did not load");
    assert!(screen.contains("no access"), "{screen}");
    assert!(screen.contains("file 1/2"), "{screen}");
    revu.quit();
}

#[test]
fn unchanged_code_in_a_pull_request_loads_when_opened() {
    let sandbox = Sandbox::with_changes();
    let gh = r#"case "$*" in
*headRefOid*) echo '{"headRefOid": "abc123"}';;
"pr diff"*) git diff;;
"api --method"*) cat > ../review;;
*contents*) echo "$*" >> ../loads; f=${4##*/}; cat "${f%%\?*}";;
*) exit 1;;
esac"#;
    sandbox.script("gh", gh);
    let mut revu = sandbox.revu(&["pr", "7", "--mode", "stack"]);
    revu.wait_for("▼ 1 unchanged lines");
    revu.wait_for("▼ 2 unchanged lines");
    let screen = revu.wait_for("more unchanged lines");
    assert!(!screen.contains("alpha line 9"), "{screen}");
    // The first fold on the screen, above the first change.
    revu.press("o");
    revu.wait_for("▲ 1 unchanged lines");
    let loads = sandbox.read("loads");
    assert!(
        loads.contains("repos/{owner}/{repo}/contents/alpha.txt?ref=abc123"),
        "{loads}"
    );
    revu.press("/alpha line 1\r");
    let screen = revu.wait_for("   1   1  alpha line 1");
    // Only what was asked for is open, and the rest now counts its lines.
    assert!(screen.contains("▼ 2 unchanged lines"), "{screen}");
    assert!(screen.contains("▼ 43 unchanged lines"), "{screen}");
    // On to the next file, which is not loaded yet.
    revu.press("]");
    revu.wait_for("▼ 26 unchanged lines");
    revu.press("O");
    revu.wait_for("▲ 26 unchanged lines");
    revu.press("/beta line 50\r");
    revu.wait_for("beta line 51");

    // A comment there cannot hang on a line at GitHub, so it says where it is.
    revu.press("/alpha line 40\r");
    revu.wait_for("alpha line 40");
    let row = |screen: &str| {
        screen
            .lines()
            .position(|line| line.contains("alpha line 40"))
    };
    let at = row(&revu.screen()).expect("line 40 on screen") as u16;
    revu.mouse(0, 60, at, 'M');
    revu.mouse(0, 60, at, 'm');
    revu.wait_for("line 41");
    revu.press("\rFar away\r");
    revu.wait_for("┃ Far away");
    revu.quit();

    // It is still there the next time, though the diff does not have its line.
    let mut revu = sandbox.revu(&["pr", "7", "--mode", "stack"]);
    revu.wait_for("▲ 43 unchanged lines");
    revu.press(".");
    revu.wait_for("┃ Far away");
    revu.press("S\r");
    revu.wait_for("submitted 1 comment");
    let review = sandbox.read("review");
    assert!(review.contains(r#""comments":[]"#), "{review}");
    assert!(review.contains("alpha.txt:41"), "{review}");
    revu.quit();

    // Lines of another version are never shown.
    sandbox.script("gh", &gh.replace("cat \"${f", "sort -r \"${f"));
    let mut revu = sandbox.revu(&["pr", "7", "--mode", "stack"]);
    revu.wait_for("▼ 1 unchanged lines");
    revu.press("o");
    revu.wait_for("alpha.txt did not load: the file does not match the diff");
    revu.quit();
}

#[test]
fn requests_that_wait_for_a_review_are_listed_and_opened() {
    let sandbox = Sandbox::with_changes();
    let url = "git@git.example.com:team/app.git";
    sandbox.git(&["remote", "add", "origin", url]);
    sandbox.script("gh", "echo no >&2; exit 1");
    let glab = r#"echo "$GITLAB_REPO $@" >> ../glab-args
mr() { echo "{\"title\": \"$2\", \"draft\": false, \"author\": {\"username\": \"dana\"},
  \"web_url\": \"https://git.example.com/$1\", \"webUrl\": \"https://git.example.com/$1\",
  \"updatedAt\": \"2026-12-29T10:00:00Z\", \"reviewers\": {\"nodes\": []}}"; }
case "$*" in
"api projects/:fullpath") echo "{}";;
"mr view --output json") echo "no open merge request" >&2; exit 1;;
"api graphql"*) [ ! -e ../done ] || { echo '{"data": {"currentUser": {"username": "me"}}}'; exit; }
  echo '{"data": {"currentUser": {"username": "me", "reviewRequestedMergeRequests": {"nodes": ['
  mr ops/tf/-/merge_requests/9 "Resize the pool"; echo ']}}}}';;
"api projects/:fullpath/merge_requests"*) echo "["; mr team/app/-/merge_requests/7 "Pin the runner"; echo "]";;
"mr view "*) echo '{"iid": 9, "project_id": 3, "diff_refs": {"base_sha": "b", "start_sha": "s", "head_sha": "h"}}';;
"mr diff 7 "*) git diff alpha.txt;;
"mr diff 9 "*) git diff beta.txt;;
*) echo "unexpected: $*" >&2; exit 1;;
esac"#;
    sandbox.script("glab", glab);

    let mut revu = sandbox.revu(&["mr"]);
    let screen = revu.wait_for("Pin the runner");
    let waiting = screen.find("ops/tf!9 Resize the pool");
    assert!(waiting < screen.find("!7       Pin the runner"), "{screen}");
    assert!(waiting.is_some(), "{screen}");
    revu.press("\r");
    revu.wait_for("beta changed");
    let calls = sandbox.read("glab-args");
    let call = "https://git.example.com/ops/tf mr diff 9 ";
    assert!(calls.contains(call), "{calls}");
    // The file is in another repository, so there is nothing here to edit.
    revu.press("e");
    revu.wait_for("its files are in another repository");

    // Back to the list, which is up to date.
    fs::write(sandbox.root.path().join("done"), "").expect("write marker");
    revu.press("q");
    revu.wait_for("none");
    revu.press("\r");
    revu.wait_for("alpha needle one");
    assert!(sandbox.read("glab-args").contains("\n mr diff 7 "));
    revu.press("q");
    revu.wait_for("Pin the runner");

    revu.press("\x1b[200~hello\x1b[201~");
    revu.wait_for("`hello` is not a number or a link");
    revu.press("\x1b[200~https://git.example.com/team/app/-/merge_requests/9/diffs\x1b[201~");
    revu.wait_for("beta changed");
    revu.press("q");
    revu.wait_for("Pin the runner");
    revu.quit();

    let text = sandbox.agent(&["pr", "list"]);
    assert!(text.contains("  !7  Pin the runner  @dana\n"), "{text}");
}

#[test]
fn a_link_opens_from_any_directory() {
    let sandbox = Sandbox::with_changes();
    let gh = r#"echo "$GH_HOST $GH_REPO $GH_ENTERPRISE_TOKEN $@" >> ../gh-args
case "$1 $2" in
"pr diff") git -C ../work diff;;
"pr view") echo '{"headRefOid": "abc"}';;
esac"#;
    sandbox.script("gh", gh);
    let outside = sandbox.root.path().join("home");
    let mut command = sandbox.command("sh");
    let link = "https://git.example.com/acme/app/pull/12/files#diff-1";
    command.args(["-c", WRAPPER, "sh", REVU, link]);
    command
        .current_dir(outside)
        .env("GH_ENTERPRISE_TOKEN", "secret");
    let mut revu = Terminal::spawn(command);
    revu.wait_for("beta changed");
    revu.press("aj\rwhy?\r");
    revu.wait_for("┃ why?");
    let calls = sandbox.read("gh-args");
    let call = "git.example.com git.example.com/acme/app  pr diff 12\n";
    assert!(calls.contains(call), "{calls}");
    assert!(!calls.contains("secret"), "{calls}");
    revu.press("q");
    let screen = revu.expect_exit(0);
    assert!(screen.contains("why?"), "{screen}");
}

#[test]
fn an_edit_is_suggested_from_the_editor() {
    let sandbox = with_company_gitlab();
    // Stands in for an editor: changes a word, and notes what it was given.
    let editor = r#"cat "$1" >> ../edited; echo "$1" >> ../names
sed 's/needle/thread/' "$1" > ../new && cat ../new > "$1""#;
    sandbox.script("nvim", editor);
    let mut revu = sandbox.terminal(&["env", "EDITOR=nvim", REVU, "pr", "--mode", "stack"]);
    revu.wait_for("file 1/2");
    // Two added lines, below a removed one.
    revu.press("avjj");
    revu.wait_for("lines to line 6");
    revu.press("E");
    revu.wait_for("suggestion saved");
    let screen = revu.wait_for("┃ suggested edit:");
    assert!(screen.contains("┃ + alpha thread one"), "{screen}");
    assert!(screen.contains("┃ + alpha thread extra"), "{screen}");
    assert_eq!(
        sandbox.read("edited"),
        "alpha needle one\nalpha needle extra\n"
    );
    assert!(sandbox.read("names").ends_with("/suggestion.txt\n"));

    // Words go with it, on several lines. Another edit starts from this one.
    revu.press("\rUse one\nword.\r");
    let screen = revu.wait_for("┃ Use one");
    assert!(screen.contains("┃   word."), "{screen}");
    sandbox.script("nvim", r#"cat "$1" > ../edited; echo "alpha done" > "$1""#);
    revu.press("E");
    revu.wait_for("┃ + alpha done");
    assert_eq!(
        sandbox.read("edited"),
        "alpha thread one\nalpha thread extra\n"
    );

    revu.press("S\r");
    revu.wait_for("submitted 1 comment to MR 7");
    let sent = sandbox.read("sent");
    let note = r#""note":"Use one\nword.\n\n```suggestion:-1+0\nalpha done\n```""#;
    assert!(sent.contains(note), "{sent}");
    assert!(sent.contains(r#""new_line":6"#), "{sent}");

    // An editor that changes nothing leaves nothing behind.
    sandbox.script("nvim", "");
    revu.press("\x1b");
    revu.wait_gone("j/k move");
    revu.press("a");
    revu.wait_for("removed line 5");
    revu.press("E");
    revu.wait_for("removed lines cannot be edited");
    revu.press("jE");
    revu.wait_for("nothing changed");
    assert!(!revu.screen().contains('┃'));
    revu.quit();
}

#[test]
fn an_agent_gets_a_suggested_edit_as_code() {
    let sandbox = Sandbox::with_changes();
    sandbox.script("nvim", r#"echo "alpha done" > "$1""#);
    let mut revu = sandbox.terminal(&["env", "EDITOR=nvim", REVU]);
    revu.wait_for("file 1/2");
    revu.press("ajE");
    revu.wait_for("┃ + alpha done");
    revu.quit();
    let text = sandbox.agent(&["ask"]);
    let told = "#1 alpha.txt:5\n> alpha needle one\n\
                Replace this line with:\n```\nalpha done\n```\n";
    assert!(text.contains(told), "{text}");
}
