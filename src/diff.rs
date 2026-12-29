//! A pure unified-diff parser. No I/O: text in, [`DiffModel`] out, so it can be
//! tested exhaustively without git or a terminal.

/// The role a single rendered line plays in a hunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Add,
    Remove,
}

/// One line within a hunk, with its leading `+`/`-`/space stripped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    pub content: String,
    /// Byte ranges into `content` that changed relative to the paired line, for
    /// intra-line word-level emphasis. Empty unless filled by
    /// [`crate::worddiff::compute_word_emphasis`]. Carried on the model so a
    /// future split layout can emphasize the same segments.
    pub emphasis: Vec<(usize, usize)>,
    /// Whether git's `--color-moved` classified this added/removed line as part
    /// of a moved block (vs a genuine add/remove). Set only by
    /// [`parse_unified_diff_colored`]; always `false` from the plain parser.
    pub moved: bool,
    /// The source line was immediately followed by the unified-diff
    /// `\\ No newline at end of file` marker. The marker is metadata: it does
    /// not consume an old/new line number or participate in word pairing.
    pub no_newline: bool,
}

/// A single `@@ ... @@` hunk and its lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    pub header: String,
    pub lines: Vec<DiffLine>,
}

/// What happened to a file as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FileStatus {
    #[default]
    Modified,
    Added,
    Deleted,
    Renamed,
    Copied,
}

impl FileStatus {
    /// The one-letter code git's own `--name-status` uses.
    pub fn letter(self) -> char {
        match self {
            FileStatus::Modified => 'M',
            FileStatus::Added => 'A',
            FileStatus::Deleted => 'D',
            FileStatus::Renamed => 'R',
            FileStatus::Copied => 'C',
        }
    }
}

/// File-level facts from git's extended headers. A pure rename or a mode change
/// has no hunks, so without these it would render as an unexplained empty file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileMeta {
    pub status: FileStatus,
    /// The path before a rename or copy.
    pub old_path: Option<String>,
    pub old_mode: Option<String>,
    pub new_mode: Option<String>,
}

/// All changes to one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    /// Native path bytes kept separate from the lossy display string.
    pub path_bytes: Vec<u8>,
    pub binary: bool,
    pub meta: FileMeta,
    pub hunks: Vec<Hunk>,
    /// Commit metadata that precedes this file in a multi-commit patch. The
    /// first commit stays in [`DiffModel::preamble`] for compatibility.
    pub preamble: Vec<String>,
    /// The reviewer marked this diff of the file as reviewed. Not part of the
    /// diff text: [`crate::comments::Comments::flag_reviewed`] sets it.
    pub reviewed: bool,
}

#[derive(Debug, Clone)]
struct ParsedPath {
    display: String,
    bytes: Vec<u8>,
}

/// The parsed diff: an ordered list of changed files.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiffModel {
    pub files: Vec<FileDiff>,
    /// Leading lines before the first `diff --git` — the commit hash, author,
    /// date, and message that `git show` prints ahead of its diff. Empty for a
    /// plain working-tree diff (which starts at `diff --git`). SGR already
    /// stripped; rendered as a header above the diff.
    pub preamble: Vec<String>,
}

/// Parse unified diff text (as produced by `git diff`) into a [`DiffModel`].
///
/// Header lines that precede the first `@@` (`index`, `--- a/...`, `+++ b/...`,
/// `new file mode`, etc.) are consumed for the file path and otherwise ignored.
// The live paths all go through `parse_unified_diff_colored` (ANSI-safe on
// plain input too), leaving this plain parser used only by tests in this binary
// crate as the reference for plain-input behavior — hence the `allow`.
#[allow(dead_code)]
pub fn parse_unified_diff(text: &str) -> DiffModel {
    // Plain input carries no move information, so every line is `moved = false`.
    build_model(text.lines().map(|line| (line.to_string(), false)))
}

/// Like [`parse_unified_diff`], but ANSI-aware: it strips SGR escape sequences
/// from each line to recover clean content/kind, AND inspects the SGR colors to
/// detect git's `--color-moved` classification, setting [`DiffLine::moved`].
///
/// On plain (zero-ANSI) input this behaves exactly like [`parse_unified_diff`]
/// (all `moved = false`), so it is safe to route arbitrary pager/patch stdin
/// through it. See [`codes_indicate_move`] for the move-color heuristic.
pub fn parse_unified_diff_colored(text: &str) -> DiffModel {
    build_model(text.lines().map(|raw| {
        let (clean, codes) = strip_sgr(raw);
        (clean, codes_indicate_move(&codes))
    }))
}

/// Shared parser core. Each input item is a `(clean_line, moved)` pair: the
/// line with any ANSI already stripped, and whether its color marked it moved.
/// `moved` is only honored on added/removed lines (context/headers are never
/// moved). Keeping one core means the plain and colored parsers cannot drift.
fn build_model<I: Iterator<Item = (String, bool)>>(lines: I) -> DiffModel {
    let mut files: Vec<FileDiff> = Vec::new();
    let mut cur_file: Option<FileDiff> = None;
    let mut cur_hunk: Option<Hunk> = None;
    let mut hunk_remaining: Option<(usize, usize)> = None;
    // Prefix columns per content line: 1 normally, one per parent in the
    // combined diff (`@@@ ... @@@`) git prints for merges and conflicts.
    let mut prefix_cols = 1usize;
    // Metadata lines preceding the first file (the `git show` commit header).
    let mut preamble: Vec<String> = Vec::new();
    // Metadata preceding a later file in a multi-commit patch.
    let mut pending_preamble: Vec<String> = Vec::new();
    // Old-side path held between a generic `---` / `+++` header pair.
    let mut pending_old_path: Option<ParsedPath> = None;

    for (line, moved) in lines {
        // The no-newline marker belongs to the preceding source line even when
        // that line completed the hunk's declared old/new counts.
        if line == "\\ No newline at end of file" {
            if let Some(previous) = cur_hunk.as_mut().and_then(|h| h.lines.last_mut()) {
                previous.no_newline = true;
            }
            continue;
        }

        // Count-aware hunk termination lets a header-only generic patch start
        // its next file without mistaking `--- path` for removed content.
        if hunk_remaining == Some((0, 0)) {
            flush_hunk(&mut cur_file, &mut cur_hunk);
            hunk_remaining = None;
        }

        // Combined hunks have no simple line count, so they end at the first line
        // that cannot be content (every content line starts with ' ', '+', '-').
        if prefix_cols > 1 && cur_hunk.is_some() && !line.starts_with([' ', '+', '-', '@']) {
            flush_hunk(&mut cur_file, &mut cur_hunk);
        }

        let combined = line
            .strip_prefix("diff --cc ")
            .or_else(|| line.strip_prefix("diff --combined "));
        if let Some(rest) = line.strip_prefix("diff --git ").or(combined) {
            flush_hunk(&mut cur_file, &mut cur_hunk);
            hunk_remaining = None;
            if let Some(f) = cur_file.take() {
                files.push(f);
            }
            // A combined header names one path, with no `a/`/`b/` prefixes.
            let path = match combined {
                Some(rest) => parse_path_token(rest, false)
                    .unwrap_or_else(|| parsed_path(rest.as_bytes().to_vec(), false)),
                None => parse_diff_git_path(rest),
            };
            cur_file = Some(FileDiff {
                path: path.display,
                path_bytes: path.bytes,
                binary: false,
                meta: FileMeta::default(),
                hunks: Vec::new(),
                preamble: take_trimmed(&mut pending_preamble),
                reviewed: false,
            });
            pending_old_path = None;
        } else if cur_hunk.is_none()
            && line.starts_with("commit ")
            && (cur_file.is_some() || !files.is_empty())
        {
            if let Some(f) = cur_file.take() {
                files.push(f);
            }
            // Keep an earlier commit that had no diff (a merge in `git log -p`):
            // its header is still waiting here, already ending in a blank line.
            pending_preamble.push(line);
            pending_old_path = None;
        } else if line.starts_with("Binary files ") {
            if let Some(f) = cur_file.as_mut() {
                f.binary = true;
            }
        } else if line.starts_with("@@") {
            flush_hunk(&mut cur_file, &mut cur_hunk);
            hunk_remaining = parse_hunk_counts(&line);
            prefix_cols = line.bytes().take_while(|b| *b == b'@').count().max(2) - 1;
            cur_hunk = Some(Hunk {
                header: line.clone(),
                lines: Vec::new(),
            });
        } else if cur_hunk.is_none() && line.starts_with("--- ") {
            // A generic patch has no `diff --git` delimiter. If the current
            // file already owns hunks, this header starts the next file.
            if cur_file.as_ref().is_some_and(|f| !f.hunks.is_empty()) {
                files.push(cur_file.take().expect("checked above"));
            }
            let git_header = cur_file.is_some();
            pending_old_path = parse_path_token(&line[4..], git_header);
            match (cur_file.as_mut(), pending_old_path.as_ref()) {
                (Some(f), Some(path)) => set_file_path(f, path.clone()),
                (Some(f), None) => f.meta.status = FileStatus::Added,
                (None, _) => {}
            }
        } else if cur_hunk.is_none() && line.starts_with("+++ ") {
            let git_header = cur_file.is_some();
            let new_path = parse_path_token(&line[4..], git_header);
            if cur_file.is_none() {
                let status = match (&pending_old_path, &new_path) {
                    (None, _) => FileStatus::Added,
                    (_, None) => FileStatus::Deleted,
                    _ => FileStatus::Modified,
                };
                let path = new_path.clone().or_else(|| pending_old_path.clone());
                if let Some(path) = path {
                    cur_file = Some(FileDiff {
                        path: path.display,
                        path_bytes: path.bytes,
                        binary: false,
                        meta: FileMeta {
                            status,
                            ..FileMeta::default()
                        },
                        hunks: Vec::new(),
                        preamble: take_trimmed(&mut pending_preamble),
                        reviewed: false,
                    });
                }
            } else if let Some(f) = cur_file.as_mut() {
                match new_path {
                    Some(path) => set_file_path(f, path),
                    None => f.meta.status = FileStatus::Deleted,
                }
            }
            pending_old_path = None;
        } else if cur_hunk.is_none()
            && (line.starts_with("rename to ") || line.starts_with("copy to "))
        {
            let rest = line
                .strip_prefix("rename to ")
                .or_else(|| line.strip_prefix("copy to "))
                .expect("prefix checked");
            if let (Some(f), Some(path)) = (cur_file.as_mut(), parse_path_token(rest, false)) {
                set_file_path(f, path);
            }
        } else if cur_hunk.is_none() && cur_file.is_some() {
            if let Some(f) = cur_file.as_mut() {
                parse_extended_header(&line, &mut f.meta);
            }
        } else if let Some(hunk) = cur_hunk.as_mut() {
            // Inside a hunk, classify by the first character. The `---`/`+++`
            // file headers never reach here because they appear before the
            // first `@@`, when `cur_hunk` is still `None`.
            let (kind, content) = match line.chars().next() {
                _ if prefix_cols > 1 => split_combined_line(&line, prefix_cols),
                Some('+') => (LineKind::Add, line[1..].to_string()),
                Some('-') => (LineKind::Remove, line[1..].to_string()),
                Some(' ') => (LineKind::Context, line[1..].to_string()),
                // e.g. "\ No newline at end of file" — keep as context.
                _ => (LineKind::Context, line.clone()),
            };
            let moved = moved && matches!(kind, LineKind::Add | LineKind::Remove);
            hunk.lines.push(DiffLine {
                kind,
                content,
                emphasis: Vec::new(),
                moved,
                no_newline: false,
            });
            if let Some((old, new)) = hunk_remaining.as_mut() {
                match hunk.lines.last().expect("just pushed").kind {
                    LineKind::Context => {
                        *old = old.saturating_sub(1);
                        *new = new.saturating_sub(1);
                    }
                    LineKind::Remove => *old = old.saturating_sub(1),
                    LineKind::Add => *new = new.saturating_sub(1),
                }
            }
        } else if files.is_empty() && cur_file.is_none() {
            // Before the first file: leading metadata (the `git show` commit
            // header). Anything here is preamble, not diff content.
            preamble.push(line);
        } else if cur_file.is_none() {
            pending_preamble.push(line);
        }
    }

    flush_hunk(&mut cur_file, &mut cur_hunk);
    if let Some(f) = cur_file.take() {
        files.push(f);
    }
    // Drop the blank line(s) git puts between the message and the first diff.
    while preamble.last().is_some_and(|l| l.trim().is_empty()) {
        preamble.pop();
    }
    DiffModel { files, preamble }
}

/// Record a git extended header line (`new file mode`, `rename from`, ...).
/// Lines with no file-level meaning for a reader (`index`, `similarity`) are
/// ignored.
fn parse_extended_header(line: &str, meta: &mut FileMeta) {
    if line.starts_with("new file mode ") {
        meta.status = FileStatus::Added;
    } else if line.starts_with("deleted file mode ") {
        meta.status = FileStatus::Deleted;
    } else if let Some(mode) = line.strip_prefix("old mode ") {
        meta.old_mode = Some(mode.to_string());
    } else if let Some(mode) = line.strip_prefix("new mode ") {
        meta.new_mode = Some(mode.to_string());
    } else if let Some(path) = line.strip_prefix("rename from ") {
        meta.status = FileStatus::Renamed;
        meta.old_path = parse_path_token(path, false).map(|p| p.display);
    } else if let Some(path) = line.strip_prefix("copy from ") {
        meta.status = FileStatus::Copied;
        meta.old_path = parse_path_token(path, false).map(|p| p.display);
    }
}

/// Split a combined-diff content line into its kind and text. Each of the
/// leading `cols` columns compares the result with one parent; a line missing
/// from the result has a `-`, and a line new to any parent has a `+`.
fn split_combined_line(line: &str, cols: usize) -> (LineKind, String) {
    let markers = line
        .bytes()
        .take(cols)
        .take_while(|b| matches!(b, b' ' | b'+' | b'-'))
        .count();
    let (prefix, content) = line.split_at(markers);
    let kind = if prefix.contains('-') {
        LineKind::Remove
    } else if prefix.contains('+') {
        LineKind::Add
    } else {
        LineKind::Context
    };
    (kind, content.to_string())
}

fn take_trimmed(lines: &mut Vec<String>) -> Vec<String> {
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    std::mem::take(lines)
}

fn parse_hunk_counts(header: &str) -> Option<(usize, usize)> {
    let mut parts = header.split_whitespace();
    parts.next().filter(|part| *part == "@@")?;
    let old = parse_range_count(parts.next()?, '-')?;
    let new = parse_range_count(parts.next()?, '+')?;
    Some((old, new))
}

fn parse_range_count(range: &str, prefix: char) -> Option<usize> {
    let range = range.strip_prefix(prefix)?;
    match range.split_once(',') {
        Some((_, count)) => count.parse().ok(),
        None => Some(1),
    }
}

/// Strip ANSI SGR (`ESC [ ... m`) escape sequences from `line`, returning the
/// clean text and the numeric SGR parameters encountered (e.g. `[1, 36]` for
/// bold cyan). Non-SGR CSI sequences and lone escapes are dropped without
/// contributing codes. A small hand-rolled scanner — no regex crate needed.
///
/// ponytail: only CSI (`ESC [`) sequences are handled; other escape forms
/// (OSC, etc.) do not appear in `git diff` color output, so they are out of
/// scope. Final bytes other than `m` are treated as non-SGR and ignored.
pub(crate) fn strip_sgr(line: &str) -> (String, Vec<u16>) {
    let mut clean = String::with_capacity(line.len());
    let mut codes: Vec<u16> = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            clean.push(c);
            continue;
        }
        // ESC: only a following `[` (CSI) is a recognized sequence.
        if chars.peek() != Some(&'[') {
            continue;
        }
        chars.next(); // consume '['
        let mut params = String::new();
        let mut final_byte = None;
        // CSI parameter/intermediate bytes run until a final byte (`@`..=`~`).
        while let Some(&nc) = chars.peek() {
            chars.next();
            if ('@'..='~').contains(&nc) {
                final_byte = Some(nc);
                break;
            }
            params.push(nc);
        }
        if final_byte == Some('m') {
            for p in params.split(';') {
                if let Ok(n) = p.parse::<u16>() {
                    codes.push(n);
                }
            }
        } else if final_byte.is_none() {
            // Malformed/unterminated CSI: discard ESC + `[` but preserve the
            // printable tail rather than silently swallowing user content.
            clean.push_str(&params);
        }
    }
    (clean, codes)
}

/// Decide whether an added/removed line's SGR colors mark it as part of a git
/// `--color-moved` block. Normal changed lines are colored green (32) / red
/// (31); git's move palette uses other hues — magenta/cyan for the main moved
/// blocks and blue/yellow for the zebra alternates (plus their bright 9x
/// variants). So a foreground among {33,34,35,36,93,94,95,96} flags a move.
///
/// Heuristic and git-version dependent (git owns the move classification; revu
/// only reads the resulting color). Documented + isolated here on purpose.
fn codes_indicate_move(codes: &[u16]) -> bool {
    let mut i = 0;
    while i < codes.len() {
        match codes[i] {
            // Extended foreground forms: their palette index / RGB channels
            // are data, not standalone SGR colors.
            38 | 48 | 58 if codes.get(i + 1) == Some(&5) => i += 3,
            38 | 48 | 58 if codes.get(i + 1) == Some(&2) => i += 5,
            33 | 34 | 35 | 36 | 93 | 94 | 95 | 96 => return true,
            _ => i += 1,
        }
    }
    false
}

/// Whether `c` is invisible and can make text read differently from what it is:
/// direction controls ("Trojan Source"), zero-width characters, and tags, which
/// people cannot see but a coding agent reads. Joiners are left alone because
/// emoji and several scripts need them.
fn is_deceptive(c: char) -> bool {
    matches!(c,
        '\u{61c}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}'
        | '\u{2060}' | '\u{2066}'..='\u{2069}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}')
}

/// Spell out deceptive characters as `<U+202E>`, so that neither a reviewer nor
/// an agent misses them. Run it before anything computes positions in a line.
pub fn reveal_invisible(model: &mut DiffModel) {
    let reveal = |text: &mut String| {
        if !text.contains(is_deceptive) {
            return;
        }
        let mut shown = String::with_capacity(text.len() + 8);
        for c in text.chars() {
            if is_deceptive(c) {
                shown.push_str(&format!("<U+{:04X}>", c as u32));
            } else {
                shown.push(c);
            }
        }
        *text = shown;
    };
    model.preamble.iter_mut().for_each(reveal);
    for file in &mut model.files {
        file.preamble.iter_mut().for_each(reveal);
        let lines = file.hunks.iter_mut().flat_map(|hunk| &mut hunk.lines);
        lines.for_each(|line| reveal(&mut line.content));
    }
}

fn flush_hunk(file: &mut Option<FileDiff>, hunk: &mut Option<Hunk>) {
    if let (Some(f), Some(h)) = (file.as_mut(), hunk.take()) {
        f.hunks.push(h);
    }
}

/// Extract the new-side path from the remainder of a `diff --git a/x b/x` line.
/// This line is ambiguous for paths with spaces (no delimiter between the two
/// sides), so it is only an initial guess: [`build_model`] overrides it with the
/// unambiguous single-path `--- a/x` / `+++ b/x` header lines whenever they are
/// present (every file with content changes has them). Handles git's C-quoting
/// for the quoted form `diff --git "a/p" "b/p"`.
fn parse_diff_git_path(rest: &str) -> ParsedPath {
    if let Some(inner) = rest.strip_prefix('"') {
        // Quoted form: the new side is the second quoted token. Find the close
        // of the first quote (respecting `\"`), then parse the second quote.
        if let Some(second) = rest[1..].find("\"b/").map(|i| &rest[1 + i..]) {
            if let Some(path) = parse_path_token(second, true) {
                return path;
            }
        }
        // Single quoted token fallback (e.g. malformed/rename): decode it.
        let inner = inner.strip_suffix('"').unwrap_or(inner);
        return parsed_path(strip_ab_prefix_bytes(unquote_c_path_bytes(inner)), false);
    }
    match rest.split(' ').next_back() {
        Some(b) => parsed_path(b.as_bytes().to_vec(), true),
        None => parsed_path(rest.as_bytes().to_vec(), false),
    }
}

/// Extract a clean file path from a `--- ` / `+++ ` header remainder (the text
/// after the 4-char prefix). Handles git's C-quoting (paths with spaces, quotes,
/// or non-ASCII bytes) and strips the `a/`/`b/` prefix. Returns `None` for
/// `/dev/null` (the add/delete side, which carries no real path).
fn parse_path_token(rest: &str, strip_git_prefix: bool) -> Option<ParsedPath> {
    // git diff emits no trailing timestamp, but `diff -u` appends `\t<time>`;
    // drop it defensively. A literal tab cannot appear unquoted in a real path.
    let rest = rest.split('\t').next().unwrap_or(rest);
    let bytes = if let Some(inner) = rest.strip_prefix('"') {
        unquote_c_path_bytes(inner.strip_suffix('"').unwrap_or(inner))
    } else {
        rest.as_bytes().to_vec()
    };
    if bytes == b"/dev/null" {
        return None;
    }
    Some(parsed_path(bytes, strip_git_prefix))
}

fn parsed_path(bytes: Vec<u8>, strip_git_prefix: bool) -> ParsedPath {
    let bytes = if strip_git_prefix {
        strip_ab_prefix_bytes(bytes)
    } else {
        bytes
    };
    ParsedPath {
        display: String::from_utf8_lossy(&bytes).into_owned(),
        bytes,
    }
}

fn strip_ab_prefix_bytes(mut bytes: Vec<u8>) -> Vec<u8> {
    if bytes.starts_with(b"a/") || bytes.starts_with(b"b/") {
        bytes.drain(..2);
    }
    bytes
}

fn set_file_path(file: &mut FileDiff, path: ParsedPath) {
    file.path = path.display;
    file.path_bytes = path.bytes;
}

/// Decode a git C-quoted path body (the text inside the surrounding quotes).
/// git escapes `"`, `\`, the control chars (`\a \b \t \n \v \f \r`), and — when
/// `core.quotepath` is on — high-bit bytes as `\ooo` octal. Bytes are rebuilt
/// and lossily re-UTF-8'd, so multi-byte chars emitted as octal round-trip.
fn unquote_c_path_bytes(body: &str) -> Vec<u8> {
    let bytes = body.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        i += 1; // consume the backslash
        let Some(&c) = bytes.get(i) else { break };
        match c {
            b'a' => out.push(0x07),
            b'b' => out.push(0x08),
            b't' => out.push(b'\t'),
            b'n' => out.push(b'\n'),
            b'v' => out.push(0x0b),
            b'f' => out.push(0x0c),
            b'r' => out.push(b'\r'),
            b'0'..=b'7' => {
                // Up to three octal digits encode one byte.
                let mut val = (c - b'0') as u32;
                let mut k = 1;
                while k < 3 && matches!(bytes.get(i + 1), Some(b'0'..=b'7')) {
                    i += 1;
                    val = val * 8 + (bytes[i] - b'0') as u32;
                    k += 1;
                }
                out.push(val as u8);
            }
            other => out.push(other), // `\"`, `\\`, and any literal escape
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deceptive_characters_are_spelled_out_and_emoji_survive() {
        let family = "\u{1f468}\u{200d}\u{1f469}";
        let mut model = parse_unified_diff(&format!(
            "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -0,0 +1 @@\n+a\u{202e}b\u{200b}c\u{e0069} {family}\n"
        ));
        reveal_invisible(&mut model);
        assert_eq!(
            model.files[0].hunks[0].lines[0].content,
            format!("a<U+202E>b<U+200B>c<U+E0069> {family}")
        );
    }

    #[test]
    fn parses_multiple_files_and_hunks() {
        let text = "\
diff --git a/a.txt b/a.txt
index 1111111..2222222 100644
--- a/a.txt
+++ b/a.txt
@@ -1,2 +1,2 @@
 keep
-old
+new
@@ -10 +10,2 @@
 ctx
+added
diff --git a/b.txt b/b.txt
index 3333333..4444444 100644
--- a/b.txt
+++ b/b.txt
@@ -1 +1 @@
-removed
+inserted
";
        let model = parse_unified_diff(text);
        assert_eq!(model.files.len(), 2);

        let a = &model.files[0];
        assert_eq!(a.path, "a.txt");
        assert_eq!(a.hunks.len(), 2);
        let h0 = &a.hunks[0];
        assert_eq!(h0.lines.len(), 3);
        assert_eq!(h0.lines[0].kind, LineKind::Context);
        assert_eq!(h0.lines[1].kind, LineKind::Remove);
        assert_eq!(h0.lines[1].content, "old");
        assert_eq!(h0.lines[2].kind, LineKind::Add);
        assert_eq!(h0.lines[2].content, "new");
        assert_eq!(a.hunks[1].lines.len(), 2);

        let b = &model.files[1];
        assert_eq!(b.path, "b.txt");
        assert_eq!(b.hunks[0].lines.len(), 2);
        assert_eq!(b.hunks[0].lines[0].kind, LineKind::Remove);
        assert_eq!(b.hunks[0].lines[1].kind, LineKind::Add);
    }

    #[test]
    fn empty_input_yields_no_files() {
        assert!(parse_unified_diff("").files.is_empty());
    }

    #[test]
    fn detects_binary_files() {
        let text = "\
diff --git a/img.png b/img.png
index 1111111..2222222 100644
Binary files a/img.png and b/img.png differ
";
        let model = parse_unified_diff(text);
        assert_eq!(model.files.len(), 1);
        assert_eq!(model.files[0].path, "img.png");
        assert!(model.files[0].binary);
        assert!(model.files[0].hunks.is_empty());
    }

    #[test]
    fn spaced_and_quoted_paths_resolved_from_header_lines() {
        // git leaves spaces unquoted on the `diff --git` line (ambiguous), but
        // the single-path `+++` header is unambiguous, so the path is exact.
        let spaced = "\
diff --git a/dir/my file.txt b/dir/my file.txt
--- a/dir/my file.txt
+++ b/dir/my file.txt
@@ -1 +1 @@
-a
+b
";
        assert_eq!(parse_unified_diff(spaced).files[0].path, "dir/my file.txt");

        // C-quoted header (special char) is decoded, including octal bytes.
        let quoted = "\
diff --git \"a/caf\\303\\251 \\\"x\\\".txt\" \"b/caf\\303\\251 \\\"x\\\".txt\"
--- \"a/caf\\303\\251 \\\"x\\\".txt\"
+++ \"b/caf\\303\\251 \\\"x\\\".txt\"
@@ -1 +1 @@
-a
+b
";
        assert_eq!(parse_unified_diff(quoted).files[0].path, "café \"x\".txt");

        // Deleted side: `+++ /dev/null` must fall back to the `---` path.
        let deleted = "\
diff --git a/gone file b/gone file
--- a/gone file
+++ /dev/null
@@ -1 +0,0 @@
-a
";
        assert_eq!(parse_unified_diff(deleted).files[0].path, "gone file");

        let non_utf8 = "diff --git \"a/bad\\377\" \"b/bad\\377\"\n--- \"a/bad\\377\"\n+++ \"b/bad\\377\"\n@@ -1 +1 @@\n-a\n+b\n";
        let file = &parse_unified_diff(non_utf8).files[0];
        assert_eq!(file.path_bytes, b"bad\xff");
    }

    #[test]
    fn git_show_commit_metadata_captured_as_preamble() {
        // `git show` prints the commit header before the diff; revu keeps it as
        // the model preamble (trailing blank lines trimmed) and still parses the
        // diff. A plain working-tree diff has no preamble.
        let show = "\
commit 8eb5964fe0952bfbff6556739249b2fa73f45bd0
Author: A B <a@b.com>
Date:   Sat Jun 27 15:33:42 2026 -0400

    chore: release v0.2.0

diff --git a/x b/x
--- a/x
+++ b/x
@@ -1 +1 @@
-a
+b
";
        let model = parse_unified_diff(show);
        assert_eq!(model.files.len(), 1);
        assert_eq!(model.files[0].path, "x");
        assert_eq!(
            model.preamble.first().unwrap(),
            &show.lines().next().unwrap()
        );
        assert!(model.preamble.iter().any(|l| l.contains("chore: release")));
        // No dangling blank line between message and diff.
        assert!(!model.preamble.last().unwrap().trim().is_empty());

        // Plain diff: nothing before `diff --git`, so no preamble.
        let plain = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n";
        assert!(parse_unified_diff(plain).preamble.is_empty());
    }

    #[test]
    fn parses_generic_unified_patch_with_timestamps() {
        let text = "--- old/file.txt\t2026-01-01 00:00:00\n+++ new/file.txt\t2026-01-02 00:00:00\n@@ -1 +1 @@\n-old\n+new\n";
        let model = parse_unified_diff(text);
        assert_eq!(model.files.len(), 1);
        assert_eq!(model.files[0].path, "new/file.txt");
        assert_eq!(model.files[0].hunks[0].lines.len(), 2);
    }

    #[test]
    fn parses_multiple_generic_patch_files() {
        let text = "--- old-a\n+++ new-a\n@@ -1 +1 @@\n-a\n+b\n--- old-b\n+++ new-b\n@@ -1 +1 @@\n-c\n+d\n";
        let model = parse_unified_diff(text);
        assert_eq!(model.files.len(), 2);
        assert_eq!(model.files[0].path, "new-a");
        assert_eq!(model.files[1].path, "new-b");
    }

    #[test]
    fn git_log_p_separates_commit_metadata_from_hunks() {
        let text = "commit first\nAuthor: One\n\ndiff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-a\n+b\n\ncommit second\nAuthor: Two\n\ndiff --git a/b b/b\n--- a/b\n+++ b/b\n@@ -1 +1 @@\n-c\n+d\n";
        let model = parse_unified_diff(text);
        assert_eq!(model.files.len(), 2);
        assert_eq!(model.files[0].hunks[0].lines.len(), 2);
        assert_eq!(
            model.files[1].preamble.first().map(String::as_str),
            Some("commit second")
        );
        assert!(model.files[0].hunks[0]
            .lines
            .iter()
            .all(|line| !line.content.starts_with("commit ")));
    }

    #[test]
    fn no_newline_marker_attaches_to_preceding_line() {
        let text = "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-old\n\\ No newline at end of file\n+new\n\\ No newline at end of file\n";
        let model = parse_unified_diff(text);
        let lines = &model.files[0].hunks[0].lines;
        assert_eq!(lines.len(), 2);
        assert!(lines[0].no_newline);
        assert!(lines[1].no_newline);
    }

    #[test]
    fn pure_rename_with_spaces_uses_rename_to_path() {
        let text = "diff --git a/old name.txt b/new name.txt\nsimilarity index 100%\nrename from old name.txt\nrename to new name.txt\n";
        assert_eq!(parse_unified_diff(text).files[0].path, "new name.txt");
    }

    #[test]
    fn file_header_markers_are_not_mistaken_for_changes() {
        // The `--- a/x` / `+++ b/x` lines must not be parsed as remove/add lines.
        let text = "\
diff --git a/x b/x
--- a/x
+++ b/x
@@ -1 +1 @@
-a
+b
";
        let model = parse_unified_diff(text);
        assert_eq!(model.files[0].hunks[0].lines.len(), 2);
    }

    #[test]
    fn strip_sgr_removes_escapes_and_collects_codes() {
        let (clean, codes) = strip_sgr("\x1b[1;36m+moved\x1b[m");
        assert_eq!(clean, "+moved");
        assert_eq!(codes, vec![1, 36]);
        // Plain text yields itself and no codes.
        let (clean, codes) = strip_sgr("+normal");
        assert_eq!(clean, "+normal");
        assert!(codes.is_empty());

        let (clean, codes) = strip_sgr("before\x1b[1~after");
        assert_eq!(clean, "beforeafter");
        assert!(codes.is_empty());

        let (clean, _) = strip_sgr("before\x1b[31");
        assert_eq!(clean, "before31");
    }

    #[test]
    fn colored_parser_on_plain_input_matches_plain_parser() {
        // The colored parser must be a drop-in for plain (zero-ANSI) text: same
        // content, kinds, and all `moved = false`.
        let plain = parse_unified_diff(SAMPLE_PLAIN);
        let colored = parse_unified_diff_colored(SAMPLE_PLAIN);
        assert_eq!(plain, colored);
        for file in &colored.files {
            for hunk in &file.hunks {
                for dl in &hunk.lines {
                    assert!(!dl.moved, "plain input must never be moved: {dl:?}");
                }
            }
        }
    }

    const SAMPLE_PLAIN: &str = "\
diff --git a/a.txt b/a.txt
index 1111111..2222222 100644
--- a/a.txt
+++ b/a.txt
@@ -1,2 +1,2 @@
 keep
-old
+new
";

    #[test]
    fn colored_parser_detects_moved_lines() {
        // Hand-crafted colored diff: a normal change (green/red) plus a moved
        // block (cyan new-moved / magenta old-moved, git's zebra palette).
        let colored = concat!(
            "\x1b[1mdiff --git a/a.txt b/a.txt\x1b[m\n",
            "\x1b[36m@@ -1,4 +1,4 @@\x1b[m\n",
            "\x1b[32m+added normally\x1b[m\n",
            "\x1b[31m-removed normally\x1b[m\n",
            "\x1b[1;36m+moved in here\x1b[m\n",
            "\x1b[1;35m-moved out there\x1b[m\n",
        );
        let model = parse_unified_diff_colored(colored);
        let lines = &model.files[0].hunks[0].lines;
        assert_eq!(lines.len(), 4);

        assert_eq!(lines[0].kind, LineKind::Add);
        assert_eq!(lines[0].content, "added normally");
        assert!(!lines[0].moved, "green add must not be moved");

        assert_eq!(lines[1].kind, LineKind::Remove);
        assert!(!lines[1].moved, "red remove must not be moved");

        assert_eq!(lines[2].kind, LineKind::Add);
        assert_eq!(lines[2].content, "moved in here");
        assert!(lines[2].moved, "cyan add must be moved");

        assert_eq!(lines[3].kind, LineKind::Remove);
        assert_eq!(lines[3].content, "moved out there");
        assert!(lines[3].moved, "magenta remove must be moved");
    }

    #[test]
    fn rgb_component_does_not_mark_line_moved() {
        let colored = concat!(
            "diff --git a/a b/a\n",
            "@@ -0,0 +1 @@\n",
            "\x1b[38;2;34;200;10m+ordinary add\x1b[m\n",
        );
        let model = parse_unified_diff_colored(colored);
        assert!(!model.files[0].hunks[0].lines[0].moved);

        for sgr in ["48;2;34;200;10", "48;5;34", "58;2;35;20;10"] {
            let colored =
                format!("diff --git a/a b/a\n@@ -0,0 +1 @@\n\x1b[{sgr}m+ordinary add\x1b[m\n");
            let model = parse_unified_diff_colored(&colored);
            assert!(!model.files[0].hunks[0].lines[0].moved, "SGR {sgr}");
        }
    }

    #[test]
    fn extended_headers_describe_renames_modes_and_file_creation() {
        let model = parse_unified_diff(
            "diff --git a/keep.txt b/renamed.txt\nsimilarity index 100%\nrename from keep.txt\nrename to renamed.txt\n\
             diff --git a/run.sh b/run.sh\nold mode 100644\nnew mode 100755\n\
             diff --git a/new.ts b/new.ts\nnew file mode 100644\n--- /dev/null\n+++ b/new.ts\n@@ -0,0 +1 @@\n+x\n\
             diff --git a/del b/del\ndeleted file mode 100644\n--- a/del\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n",
        );
        let metas: Vec<_> = model
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.meta.clone()))
            .collect();
        let status = |status| FileMeta {
            status,
            ..FileMeta::default()
        };
        assert_eq!(
            metas,
            vec![
                (
                    "renamed.txt",
                    FileMeta {
                        old_path: Some("keep.txt".into()),
                        ..status(FileStatus::Renamed)
                    }
                ),
                (
                    "run.sh",
                    FileMeta {
                        old_mode: Some("100644".into()),
                        new_mode: Some("100755".into()),
                        ..status(FileStatus::Modified)
                    }
                ),
                ("new.ts", status(FileStatus::Added)),
                ("del", status(FileStatus::Deleted)),
            ]
        );
    }

    #[test]
    fn combined_merge_diff_strips_one_column_per_parent() {
        // A conflict as `git diff` prints it, followed by an ordinary file.
        let model = parse_unified_diff(
            "diff --cc f.txt\nindex dc5f618,3aa1d73..0000000\n--- a/f.txt\n+++ b/f.txt\n\
             @@@ -1,2 -1,2 +1,4 @@@ ctx\n  same\n++<<<<<<< HEAD\n +ours\n- gone\n\
             diff --git a/g b/g\n--- a/g\n+++ b/g\n@@ -1 +1 @@\n-a\n+ b\n",
        );
        let lines = |file: usize| -> Vec<(LineKind, &str)> {
            model.files[file].hunks[0]
                .lines
                .iter()
                .map(|l| (l.kind.clone(), l.content.as_str()))
                .collect()
        };
        assert_eq!(model.files[0].path, "f.txt");
        assert_eq!(model.preamble, Vec::<String>::new());
        assert_eq!(
            lines(0),
            vec![
                (LineKind::Context, "same"),
                (LineKind::Add, "<<<<<<< HEAD"),
                (LineKind::Add, "ours"),
                (LineKind::Remove, "gone"),
            ]
        );
        // The column count resets for the next file.
        assert_eq!(model.files[1].path, "g");
        assert_eq!(
            lines(1),
            vec![(LineKind::Remove, "a"), (LineKind::Add, " b")]
        );
    }

    #[test]
    fn log_keeps_the_header_of_a_commit_without_a_diff() {
        let file = |p: &str| {
            format!("diff --git a/{p} b/{p}\n--- a/{p}\n+++ b/{p}\n@@ -1 +1 @@\n-a\n+b\n")
        };
        let text = format!(
            "commit 111\n\n    one\n\n{}\ncommit 222\nMerge: 1 2\n\n    merge\n\ncommit 333\n\n    three\n\n{}",
            file("x"),
            file("y")
        );
        let model = parse_unified_diff(&text);
        assert_eq!(model.preamble[0], "commit 111");
        assert_eq!(
            model.files[1].preamble,
            [
                "commit 222",
                "Merge: 1 2",
                "",
                "    merge",
                "",
                "commit 333",
                "",
                "    three"
            ]
        );
    }
}
