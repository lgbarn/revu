//! OSC 52 clipboard copy: a one-shot terminal escape that sets the system
//! clipboard, written directly to the terminal (not through ratatui's cell
//! buffer), so it works over SSH with no clipboard daemon. tmux drops it by
//! default, so there the text also goes through tmux's own command.
//!
//! Dependency-free: a tiny base64 encoder (OSC 52 payloads are base64) plus the
//! escape builders and the line-range text extraction, all unit-testable
//! without a terminal.

use std::io::Write;
use std::process::{Command, Stdio};

/// Copy `text` to the clipboard. Best-effort: a terminal does not tell whether it
/// took the text.
pub fn copy(text: &str) {
    // Written inside tmux too: its control mode, which iTerm uses, leaves this to the
    // terminal, and `TMUX` may come from a session that this terminal is not in.
    let mut sequence = osc52_copy(text);
    if is_set("TMUX") && !give_to_tmux(text) {
        sequence += &through_tmux(&sequence);
    }
    let mut out = std::io::stdout();
    let _ = out
        .write_all(sequence.as_bytes())
        .and_then(|()| out.flush());
}

fn is_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

/// Have tmux keep `text` as its newest buffer and pass it on to the clipboard. False
/// when it cannot: `load-buffer -w` came with tmux 3.2.
fn give_to_tmux(text: &str) -> bool {
    // With `set-clipboard on`, tmux does the same with the escape from a pane, and this
    // would leave a second buffer. Not so in a popup, which has no `TMUX_PANE`: before
    // tmux 3.7, the escape is lost there. `-F` compares without running a shell.
    let takes_escape = if is_set("TMUX_PANE") {
        "#{==:#{set-clipboard},on}"
    } else {
        "0"
    };
    let mut command = Command::new("tmux");
    command.args(["if-shell", "-F", takes_escape, "", "load-buffer -w -"]);
    command.stdin(Stdio::piped());
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        // Fails when tmux ends without reading it. Its status says whether that is fine.
        let _ = stdin.write_all(text.as_bytes());
    }
    child.wait().is_ok_and(|status| status.success())
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 (with `=` padding). Hand-rolled to avoid a dependency — OSC
/// 52 is the only base64 user in revu and the inputs are small selections.
fn base64(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64[((n >> 18) & 63) as usize] as char);
        out.push(B64[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            B64[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// The OSC 52 escape that copies `text` to the clipboard (`c` = clipboard
/// selection). Terminals without OSC 52 support ignore it harmlessly.
fn osc52_copy(text: &str) -> String {
    format!("\x1b]52;c;{}\x1b\\", base64(text.as_bytes()))
}

/// `sequence`, wrapped so that tmux passes it on to the terminal around it unread.
/// Since tmux 3.3 that needs its `allow-passthrough` option.
fn through_tmux(sequence: &str) -> String {
    format!("\x1bPtmux;{}\x1b\\", sequence.replace('\x1b', "\x1b\x1b"))
}

/// The plain text of the inclusive line range `[a, b]` (order-independent),
/// joined by newlines. Indices are clamped to `lines`; an empty slice yields an
/// empty string. Used for line-granularity drag selection.
pub fn selected_lines_text(lines: &[String], a: usize, b: usize) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    let hi = hi.min(lines.len() - 1);
    let lo = lo.min(hi);
    lines[lo..=hi].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn osc52_wraps_the_base64_payload() {
        assert_eq!(osc52_copy("foo"), "\x1b]52;c;Zm9v\x1b\\");
    }

    #[test]
    fn a_sequence_for_the_terminal_around_tmux_has_its_escapes_doubled() {
        assert_eq!(
            through_tmux(&osc52_copy("foo")),
            "\x1bPtmux;\x1b\x1b]52;c;Zm9v\x1b\x1b\\\x1b\\"
        );
    }

    #[test]
    fn selected_lines_join_and_clamp() {
        let ls: Vec<String> = ["a", "b", "c", "d"].iter().map(|s| s.to_string()).collect();
        // Single line.
        assert_eq!(selected_lines_text(&ls, 1, 1), "b");
        // Forward range.
        assert_eq!(selected_lines_text(&ls, 1, 2), "b\nc");
        // Reversed range gives the same result.
        assert_eq!(selected_lines_text(&ls, 2, 1), "b\nc");
        // End clamps to the last line.
        assert_eq!(selected_lines_text(&ls, 2, 99), "c\nd");
        // Empty input.
        assert_eq!(selected_lines_text(&[], 0, 0), "");
    }
}
