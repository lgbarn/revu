//! A pure unified-diff parser. No I/O: text in, [`DiffModel`] out, so it can be
//! tested exhaustively without git or a terminal.

use std::iter::Peekable;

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
    /// [`crate::worddiff::compute_word_emphasis`]. Carried on the model so that
    /// every layout emphasizes the same segments.
    pub emphasis: Vec<(usize, usize)>,
    /// Whether git's `--color-moved` classified this added/removed line as part
    /// of a moved block (vs a genuine add/remove). Set only by
    /// [`parse_unified_diff_colored`]; always `false` from the plain parser.
    pub moved: bool,
    /// The source line was immediately followed by the unified-diff
    /// `\\ No newline at end of file` marker. The marker is metadata: it does
    /// not consume an old/new line number or participate in word pairing.
    pub no_newline: bool,
    /// Not in the diff, but loaded around it by [`crate::expand`].
    pub loaded: bool,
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

/// What a path is, which git tells with its mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FileKind {
    #[default]
    File,
    SymbolicLink,
    /// A git repository of its own, such as a submodule. The diff names its commits
    /// at most.
    Repository,
}

impl FileKind {
    fn from_mode(mode: &str) -> Self {
        match mode {
            "120000" => Self::SymbolicLink,
            "160000" => Self::Repository,
            _ => Self::File,
        }
    }
}

/// File-level facts from git's extended headers. A pure rename or a mode change
/// has no hunks, so without these it would render as an unexplained empty file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileMeta {
    pub status: FileStatus,
    pub kind: FileKind,
    /// The path before a rename or copy, or other names that a patch has for the file.
    pub old_path: Option<String>,
    pub old_mode: Option<String>,
    pub new_mode: Option<String>,
    /// Git's ids of the old and new contents, which are all that tells one version
    /// of a binary file from another.
    pub index: Option<String>,
}

/// All changes to one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    /// Native path bytes kept separate from the lossy display string.
    pub path_bytes: Vec<u8>,
    /// Git calls the file binary. It has hunks all the same if it proved to be text
    /// (see `vcs/uncover.rs`).
    pub binary: bool,
    pub meta: FileMeta,
    pub hunks: Vec<Hunk>,
    /// Commit metadata that precedes this file in a multi-commit patch. The
    /// first commit stays in [`DiffModel::preamble`] for compatibility.
    pub preamble: Vec<String>,
    /// The reviewer marked this diff of the file as reviewed. Not part of the
    /// diff text: [`crate::comments::Comments::flag_reviewed`] sets it.
    pub reviewed: bool,
    /// The file has unchanged lines that the diff does not show, and that
    /// [`crate::expand`] can load.
    pub left_out: bool,
}

impl FileDiff {
    fn new(path: ParsedPath, preamble: Vec<String>) -> Self {
        Self {
            path: path.display,
            path_bytes: path.bytes,
            binary: false,
            meta: FileMeta::default(),
            hunks: Vec::new(),
            preamble,
            reviewed: false,
            left_out: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedPath {
    display: String,
    bytes: Vec<u8>,
}

impl ParsedPath {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            display: String::from_utf8_lossy(&bytes).into_owned(),
            bytes,
        }
    }

    /// Read a name as git writes it: in quotes if it has special characters.
    fn read(text: &str) -> Self {
        Self::new(match text.strip_prefix('"') {
            Some(body) => unquote_c_path_bytes(body).0,
            None => text.as_bytes().to_vec(),
        })
    }

    /// The name without `prefix`, if it starts with that.
    fn without(&self, prefix: &[u8]) -> Option<Self> {
        let rest = self.bytes.strip_prefix(prefix)?;
        (!rest.is_empty()).then(|| Self::new(rest.to_vec()))
    }

    /// The first folder with its slash. Nothing if there is none.
    fn first_folder(&self) -> &[u8] {
        let slash = self.bytes.iter().position(|b| *b == b'/');
        &self.bytes[..slash.map_or(0, |slash| slash + 1)]
    }

    /// The name below its first folder.
    fn below(&self) -> Self {
        self.without(self.first_folder())
            .unwrap_or_else(|| self.clone())
    }
}

/// The names in the header of a file, from the lines above its first hunk.
#[derive(Default)]
struct Header {
    /// The name in `diff --git a/x b/x`. `None` if the two sides differ, because then
    /// other lines tell the names.
    first: Option<ParsedPath>,
    /// The two sides of that line, as they stand there.
    sides: Option<[ParsedPath; 2]>,
    /// What stands for the old and the new version in front of the names after `---`
    /// and `+++`: `a/` and `b/`, or nothing with `diff.noprefix`. `None` if the first
    /// line does not tell.
    prefixes: Option<[Vec<u8>; 2]>,
    /// The names of the old and the new version, from the other lines.
    names: [Option<ParsedPath>; 2],
    /// Names in those lines that git would not go by.
    odd: Vec<ParsedPath>,
    /// This is the combined diff of a merge.
    merged: bool,
}

impl Header {
    /// Start the file that `line` announces, if it is a line of git that does so.
    /// `prefixed` is false once git takes nothing off the names (see [`build_model`]).
    fn start(line: &str, prefixed: bool) -> Option<(Self, ParsedPath)> {
        let nothing = [Vec::new(), Vec::new()];
        let mut header = Self {
            prefixes: (!prefixed).then_some(nothing.clone()),
            ..Self::default()
        };
        let merged = line
            .strip_prefix("diff --cc ")
            .or_else(|| line.strip_prefix("diff --combined "));
        if let Some(name) = merged {
            let name = ParsedPath::read(name);
            header.first = Some(name.clone());
            header.merged = true;
            return Some((header, name));
        }
        let names = line.strip_prefix("diff --git ")?;
        let Some(sides) = split_names(names) else {
            return Some((header, ParsedPath::new(names.as_bytes().to_vec())));
        };
        let [old, new] = &sides;
        let mut name = new.clone();
        if old == new {
            header.prefixes = Some(nothing);
            header.first = Some(name.clone());
        } else if prefixed && old.below() == new.below() {
            header.prefixes = Some(sides.each_ref().map(|name| name.first_folder().to_vec()));
            name = new.below();
            header.first = Some(name.clone());
        } else if prefixed {
            name = without_letter(new);
        }
        header.sides = Some(sides);
        Some((header, name))
    }

    /// Record what a line below the first one says about `file`, and tell whether it is
    /// one that belongs there.
    fn read(&mut self, line: &str, file: &mut FileDiff) -> bool {
        let meta = &mut file.meta;
        let after = |starts: [&str; 2]| starts.iter().find_map(|start| line.strip_prefix(start));
        if let Some(name) = line.strip_prefix("--- ") {
            self.read_name(0, name, file);
        } else if let Some(name) = line.strip_prefix("+++ ") {
            self.read_name(1, name, file);
        } else if let Some(name) = after(["rename from ", "copy from "]) {
            let renamed = line.starts_with("rename");
            meta.status = [FileStatus::Copied, FileStatus::Renamed][usize::from(renamed)];
            self.name_file(0, ParsedPath::read(name), file);
        } else if let Some(name) = after(["rename to ", "copy to "]) {
            self.name_file(1, ParsedPath::read(name), file);
        } else if let Some(mode) = after(["new file mode ", "deleted file mode "]) {
            let version = usize::from(line.starts_with("new"));
            meta.status = [FileStatus::Deleted, FileStatus::Added][version];
            meta.kind = FileKind::from_mode(mode);
            // Git goes by the first line then.
            if let Some(name) = self.first.clone() {
                self.name_file(version, name, file);
            }
        } else if let Some(ids) = line.strip_prefix("index ") {
            meta.index = Some(ids.to_string());
            // The mode is here if it stays the same.
            if let Some((_, mode)) = ids.split_once(' ') {
                meta.kind = FileKind::from_mode(mode);
            }
        } else if let Some(mode) = line.strip_prefix("old mode ") {
            meta.old_mode = Some(mode.to_string());
        } else if let Some(mode) = line.strip_prefix("new mode ") {
            meta.new_mode = Some(mode.to_string());
        } else if let Some((old, new)) = line
            .strip_prefix("mode ")
            .and_then(|modes| modes.split_once("..").filter(|_| self.merged))
        {
            // The old one lists the mode in each parent.
            meta.old_mode = Some(old.to_string());
            meta.new_mode = Some(new.to_string());
        } else if line.starts_with(BINARY_FILES) || line == BINARY_PATCH {
            file.binary = true;
        } else {
            let others = ["similarity index ", "dissimilarity index "];
            return others.iter().any(|start| line.starts_with(start));
        }
        true
    }

    /// Read the name after `---`, for the old `version` of the file, or the one after
    /// `+++`, for the new one.
    fn read_name(&mut self, version: usize, name: &str, file: &mut FileDiff) {
        // GNU diff puts the time after a tab.
        let raw = ParsedPath::read(name.split(['\t', '\r']).next().unwrap_or(name));
        if raw.bytes == b"/dev/null" {
            file.meta.status = [FileStatus::Added, FileStatus::Deleted][version];
            return;
        }
        // `rename to` and the like have the name without a prefix.
        let is_known = |name: &ParsedPath| self.names[version].as_ref() == Some(name);
        if is_known(&raw) || (self.prefixes.is_none() && is_known(&raw.below())) {
            return;
        }
        let name = match &self.prefixes {
            Some(prefixes) => match raw.without(&prefixes[version]) {
                Some(name) => name,
                None => {
                    // `git apply` takes off the first folder, whatever it is, and
                    // ignores a name without one.
                    self.odd.push(raw.clone());
                    let below = raw.below();
                    if below == raw {
                        self.name(file);
                        return;
                    }
                    below
                }
            },
            None => without_letter(&raw),
        };
        self.name_file(version, name, file);
    }

    /// Take `name` for the old `version` of the file (0) or for the new one (1).
    fn name_file(&mut self, version: usize, name: ParsedPath, file: &mut FileDiff) {
        self.odd.extend(self.names[version].replace(name));
        self.name(file);
    }

    /// Name `file` by the lines so far. They count for more than the first one. If not
    /// all of them agree, the reader learns of each name, because it depends on the
    /// program and its options which file it changes.
    fn name(&self, file: &mut FileDiff) {
        let [old, new] = &self.names;
        if let Some(name) = new.as_ref().or(old.as_ref()) {
            set_file_path(file, name.clone());
        }
        // `diff --git src/x lib/x` is a file that moved, if the lines below say so. A
        // space in a name can make it unclear where the second one starts.
        let line = |from: &ParsedPath, to: &ParsedPath| [&from.bytes[..], b" ", &to.bytes].concat();
        let moved = match (&self.sides, old, new) {
            (Some([from, to]), Some(old), Some(new)) => line(from, to) == line(old, new),
            _ => false,
        };
        let first = self.first.iter().filter(|_| !moved);
        let mut others: Vec<&str> = Vec::new();
        for other in self.odd.iter().chain(old).chain(first) {
            if other.bytes != file.path_bytes && !others.contains(&other.display.as_str()) {
                others.push(&other.display);
            }
        }
        file.meta.old_path = (!others.is_empty()).then(|| others.join(" → "));
    }
}

/// `name` without `a/`, `b/`, or one of the other letters that git has for a version.
fn without_letter(name: &ParsedPath) -> ParsedPath {
    if name.first_folder().len() == 2 {
        name.below()
    } else {
        name.clone()
    }
}

/// Split the two names in a `diff --git` line. Git does not quote a name for a space,
/// so if there are several, only the same name on both sides tells which one it is.
fn split_names(names: &str) -> Option<[ParsedPath; 2]> {
    let at = if let Some(body) = names.strip_prefix('"') {
        names.len() - unquote_c_path_bytes(body).1.len()
    } else if names.ends_with('"') {
        names.find(" \"")?
    } else {
        let only = || names.find(' ').filter(|at| !names[at + 1..].contains(' '));
        same_names(names).or_else(only)?
    };
    let new = names.get(at..)?.strip_prefix(' ')?;
    Some([&names[..at], new].map(ParsedPath::read))
}

/// Where the space between two names is that are the same below their first folders.
fn same_names(names: &str) -> Option<usize> {
    let is_middle = |at: usize| names.as_bytes().get(at) == Some(&b' ');
    let Some(first) = names.find('/') else {
        let middle = names.len() / 2;
        let same = is_middle(middle) && names[..middle] == names[middle + 1..];
        return same.then_some(middle);
    };
    let mut before = first;
    for (slash, _) in names.match_indices('/').skip(1) {
        let new = &names[slash + 1..];
        let at = first + 1 + new.len();
        // No slash may come between, or that one would end the first folder.
        if before < at && at < slash && is_middle(at) && names[first + 1..at] == *new {
            return Some(at);
        }
        before = slash;
    }
    None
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
    /// Lines after the last file that are not part of a diff.
    pub epilogue: Vec<String>,
}

/// Starts the line that git prints in place of the changes to a binary file.
pub const BINARY_FILES: &str = "Binary files ";

/// What git prints instead in a patch that can be applied.
const BINARY_PATCH: &str = "GIT binary patch";

/// Starts a line that revu marked in a diff from git: one that git recognized as moved
/// (see [`without_git_colors`]), or a `Binary files` line with the text of the file
/// below it (see `vcs/uncover.rs`). Git itself starts no line like this.
pub const MARK: char = '\u{1}';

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

/// Like [`parse_unified_diff`], but it takes out colors, and reads from them which
/// lines git's `--color-moved` recognized as moved. See [`codes_indicate_move`].
///
/// A file can contain color codes too, and its author may want them to go unnoticed.
/// They stay in a diff that has no colors of its own, and [`reveal_invisible`] shows
/// them. When another program colored the diff, nobody can tell whose codes they are.
pub fn parse_unified_diff_colored(text: &str) -> DiffModel {
    // Text from a file always comes after a sign, so it cannot start a line.
    let colored = text.lines().any(|line| line.starts_with("\x1b["));
    build_model(text.lines().map(|line| {
        if let Some(marked) = line.strip_prefix(MARK) {
            return (marked.to_string(), true);
        }
        if !colored {
            return (line.to_string(), false);
        }
        let (clean, codes) = strip_sgr(line);
        let moved = clean.starts_with(['+', '-']) && codes_indicate_move(&codes);
        (clean, moved)
    }))
}

/// A diff without the colors that git puts around each line, given what `patch_args`
/// in `vcs/git.rs` asks for. Only [`MARK`] is left of them. Color codes inside a line
/// stay, because they are part of the file.
pub fn without_git_colors(diff: &str) -> String {
    let mut plain = String::with_capacity(diff.len());
    for line in diff.split_inclusive('\n') {
        let text = line.strip_suffix('\n').unwrap_or(line);
        let text = text.strip_suffix('\r').unwrap_or(text);
        let ending = &line[text.len()..];
        let (mut rest, mut codes) = (text, Vec::new());
        while let Some((parameters, after)) = split_sgr(rest) {
            codes.extend(parameters);
            rest = after;
        }
        if codes_indicate_move(&codes) && rest.starts_with(['+', '-']) {
            plain.push(MARK);
        }
        // Nothing colors the `---` and `+++` of a header, so without a color in front,
        // these are not lines of a file but its name, where a tab can follow the last code.
        let is_changed = rest.starts_with(['+', '-']) && !codes.is_empty();
        if is_changed || rest.starts_with([' ', '\\']) {
            plain.push_str(rest.strip_suffix("\x1b[m").unwrap_or(rest));
        } else {
            plain.push_str(&strip_sgr(rest).0);
        }
        plain.push_str(ending);
    }
    plain
}

/// Shared parser core. Each input item is a `(clean_line, marked)` pair: the
/// line with any ANSI already stripped, and whether its color or a [`MARK`] says that
/// it was moved. On a `Binary files` line, a mark says that the text of the file
/// follows. Keeping one core means the plain and colored parsers cannot drift.
///
/// A patch can come from anyone, and its reviewer must see what `git apply` would
/// make of it, under the name of the file that it would change. So this takes a line
/// for what git takes it for, and keeps one that means nothing to git as text.
fn build_model<I: Iterator<Item = (String, bool)> + Clone>(lines: I) -> DiffModel {
    let mut lines = lines.peekable();
    let mut files: Vec<FileDiff> = Vec::new();
    let mut cur_file: Option<FileDiff> = None;
    let mut cur_hunk: Option<Hunk> = None;
    // How many lines the current hunk still lacks (see `parse_hunk_counts`).
    let mut missing: Vec<usize> = Vec::new();
    // Set while a line may describe the file. Below its header, a line such as
    // `rename to` is only text, and must not give the changes another name.
    let mut header: Option<Header> = None;
    // Whether the current file is in the combined diff of a merge.
    let mut merged = false;
    // The name in the last `diff --git` line, or in the first of several with nothing
    // that describes the file below them.
    let mut first_name: Option<ParsedPath> = None;
    // Whether names in a git header have a prefix that `git apply` takes off (`-p1`).
    let mut prefixed = true;
    // The lines since the last file that are not part of a diff: a commit header, a
    // submodule, `Only in b: new.js`.
    let mut text: Vec<String> = Vec::new();

    while let Some((line, marked)) = lines.next() {
        // The no-newline marker belongs to the preceding source line even when
        // that line completed the hunk's declared old/new counts. Some programs
        // translate it, so like git, go by its first two characters. Taken for a
        // line of the file, it would push the last one out of the hunk.
        if let Some(hunk) = cur_hunk.as_mut().filter(|_| line.starts_with("\\ ")) {
            if let Some(previous) = hunk.lines.last_mut() {
                previous.no_newline = true;
            }
            continue;
        }

        // Count-aware hunk termination lets a header-only generic patch start
        // its next file without mistaking `--- path` for removed content. In the
        // combined diff of a merge, git can count wrong (with `-U0`), so there a hunk
        // ends at the first line without a sign.
        let is_complete = match missing.len() {
            0..=2 => missing.iter().all(|count| *count == 0),
            _ => !line.starts_with([' ', '+', '-']),
        };
        if is_complete {
            flush_hunk(&mut cur_file, &mut cur_hunk, &mut text);
        }

        if let Some((found, name)) = Header::start(&line, prefixed) {
            flush_hunk(&mut cur_file, &mut cur_hunk, &mut text);
            files.extend(cur_file.take());
            merged = found.merged;
            if !merged {
                first_name = first_name.or_else(|| found.first.clone());
            }
            header = Some(found);
            cur_file = Some(FileDiff::new(name, take_trimmed(&mut text)));
        } else if let Some(counts) =
            parse_hunk_counts(&line).filter(|counts| merged || counts.len() == 2)
        {
            flush_hunk(&mut cur_file, &mut cur_hunk, &mut text);
            missing = counts;
            cur_hunk = Some(Hunk {
                header: line,
                lines: Vec::new(),
            });
            header = None;
        } else if line.starts_with("--- ")
            // Lines of a file can look like this too, but then two of them complete the
            // hunk. Git does not know the header of a merge.
            && (cur_hunk.is_none() || missing != [1, 1])
            && (header.is_none() || merged)
            && next_starts_with(&lines, &["+++ ", "@@ -"])
        {
            // A generic patch has no `diff --git` line, so its next file starts here.
            flush_hunk(&mut cur_file, &mut cur_hunk, &mut text);
            files.extend(cur_file.take());
            let (next, _) = lines.next().expect("checked above");
            let unnamed = ParsedPath::new(b"/dev/null".to_vec());
            let mut file = FileDiff::new(unnamed, take_trimmed(&mut text));
            // If it has a name without a folder, git takes nothing off the names in the
            // rest of the text either (`-p0`).
            prefixed &= next
                .split('\t')
                .next()
                .is_some_and(|name| name.contains('/'));
            name_generic_file(&mut file, &line[4..], &next[4..], prefixed);
            cur_file = Some(file);
            header = None;
            merged = false;
            first_name = None;
        } else if let Some(hunk) = cur_hunk.as_mut() {
            let (kind, content) = split_signs(&line, &mut missing);
            let moved = marked && kind != LineKind::Context;
            hunk.lines.push(DiffLine {
                kind,
                content,
                emphasis: Vec::new(),
                moved,
                no_newline: false,
                loaded: false,
            });
        } else if let Some(file) = cur_file.as_mut().and_then(|file| {
            let belongs = header.as_mut()?.read(&line, file);
            belongs.then_some(file)
        }) {
            if line == BINARY_PATCH || line.starts_with(BINARY_FILES) && !marked {
                // Nothing else belongs to this file.
                header = None;
                files.extend(cur_file.take());
                if line == BINARY_PATCH {
                    skip_encoded(&mut lines);
                }
            } else if !merged && !line.starts_with(BINARY_FILES) {
                // After a `diff --git` line with nothing below it, git stays with its
                // name, unless the next header has names in other lines.
                let unnamed = |header: &Header| header.names == [None, None];
                let borrows = header.as_ref().is_some_and(unnamed);
                let name = first_name.take().filter(|_| borrows);
                if let Some(name) = name.filter(|name| name.bytes != file.path_bytes) {
                    file.meta.old_path.get_or_insert_with(|| file.path.clone());
                    set_file_path(file, name);
                }
            }
        } else {
            header = None;
            if !line.trim().is_empty() || !text.is_empty() {
                files.extend(cur_file.take());
                text.push(line);
            }
        }
    }

    flush_hunk(&mut cur_file, &mut cur_hunk, &mut text);
    files.extend(cur_file.take());
    // The text above the first file is about the whole diff.
    let preamble = match files.first_mut() {
        Some(first) => std::mem::take(&mut first.preamble),
        None => take_trimmed(&mut text),
    };
    DiffModel {
        files,
        preamble,
        epilogue: take_trimmed(&mut text),
    }
}

/// Name a file of a generic patch, which has only the lines with `---` and `+++`. In
/// front, both have what stands for the version: `a/`, or one of two folders that were
/// compared. If the rest differs, the reader learns of both names.
fn name_generic_file(file: &mut FileDiff, old: &str, new: &str, prefixed: bool) {
    let mut header = Header {
        prefixes: Some([Vec::new(), Vec::new()]),
        ..Header::default()
    };
    header.read_name(0, old, file);
    header.read_name(1, new, file);
    let is_quoted = new.starts_with('"');
    let [Some(old), Some(new)] = &header.names else {
        return;
    };
    if old.below() == new.below() {
        file.meta.old_path = None;
        return;
    }
    // Git takes the old name if the new one only has something added, as in `x.new`, but
    // not if that one is in quotes.
    let is_longer = match (prefixed, old.first_folder()) {
        (true, b"") => false,
        (true, _) => new.below().bytes.starts_with(&old.below().bytes),
        (false, _) => new.bytes.starts_with(&old.bytes),
    };
    if is_longer && !is_quoted {
        header.names.reverse();
        header.name(file);
    }
}

/// Skip what follows [`BINARY_PATCH`]: the new contents and the old ones, each up to an
/// empty line. They are in base 85, which has no spaces.
fn skip_encoded(lines: &mut Peekable<impl Iterator<Item = (String, bool)>>) {
    for _ in 0..2 {
        let is_size = |line: &str| line.starts_with("literal ") || line.starts_with("delta ");
        if lines.next_if(|(line, _)| is_size(line)).is_some() {
            let is_data = |line: &str| !line.is_empty() && !line.contains(' ');
            while lines.next_if(|(line, _)| is_data(line)).is_some() {}
            lines.next_if(|(line, _)| line.is_empty());
        }
    }
}

/// Whether each of the next lines starts with its part of `starts`.
fn next_starts_with(
    lines: &(impl Iterator<Item = (String, bool)> + Clone),
    starts: &[&str],
) -> bool {
    let mut next = lines.clone();
    let mut line_starts_with =
        |start: &&str| next.next().is_some_and(|(line, _)| line.starts_with(start));
    starts.iter().all(&mut line_starts_with)
}

/// Split a line of a hunk into its kind and text, and take it off what is `missing`.
/// It has a sign for each old version: `-` if only that one has the line, and `+` if
/// that one lacks it.
fn split_signs(line: &str, missing: &mut [usize]) -> (LineKind, String) {
    let signs = line
        .bytes()
        .take(missing.len() - 1)
        .take_while(|b| matches!(b, b' ' | b'+' | b'-'))
        .count();
    let (signs, content) = line.split_at(signs);
    let kind = if signs.contains('-') {
        LineKind::Remove
    } else if signs.contains('+') {
        LineKind::Add
    } else {
        LineKind::Context
    };
    for (version, count) in missing.iter_mut().enumerate() {
        // The new version is the last one, and has no sign.
        let sign = signs.as_bytes().get(version).unwrap_or(&b' ');
        let has_line = match kind {
            LineKind::Remove => *sign == b'-',
            LineKind::Add | LineKind::Context => *sign != b'+',
        };
        *count = count.saturating_sub(usize::from(has_line));
    }
    (kind, content.to_string())
}

fn take_trimmed(lines: &mut Vec<String>) -> Vec<String> {
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    std::mem::take(lines)
}

/// How many lines of each version a hunk has: `@@ -1,2 +1,3 @@` has 2 and 3. The
/// combined diff of a merge has an old version per parent: `@@@ -1,2 -1,2 +1,4 @@@`.
/// `None` for any line that git would not take for the header of a hunk.
fn parse_hunk_counts(header: &str) -> Option<Vec<usize>> {
    let versions = header.bytes().take_while(|b| *b == b'@').count();
    if versions < 2 {
        return None;
    }
    let (marks, rest) = header.split_at(versions);
    let (ranges, _) = rest.strip_prefix(' ')?.split_once(&format!(" {marks}"))?;
    let count = |(version, range): (usize, &str)| {
        let sign = if version + 1 == versions { '+' } else { '-' };
        let range = range.strip_prefix(sign)?;
        let (start, count) = range.split_once(',').unwrap_or((range, "1"));
        let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        (digits(start) && digits(count)).then(|| count.parse().ok())?
    };
    let counts: Vec<usize> = ranges
        .split(' ')
        .enumerate()
        .map(count)
        .collect::<Option<_>>()?;
    (counts.len() == versions).then_some(counts)
}

/// What happened to the file as a whole, e.g. `(renamed, mode 100644 → 100755)`.
/// `None` for an ordinary edit.
pub fn file_note(file: &FileDiff) -> Option<String> {
    let mut notes: Vec<String> = Vec::new();
    match file.meta.status {
        // The path that a link leads to would pass for the text of a file.
        FileStatus::Modified if file.meta.kind == FileKind::SymbolicLink => {
            notes.push("symbolic link".to_string());
        }
        FileStatus::Modified => {}
        FileStatus::Added => notes.push(
            match file.meta.kind {
                FileKind::File => "new file",
                FileKind::SymbolicLink => "new symbolic link",
                FileKind::Repository => "new repository",
            }
            .to_string(),
        ),
        FileStatus::Deleted => notes.push("deleted".to_string()),
        FileStatus::Renamed => notes.push("renamed".to_string()),
        FileStatus::Copied => notes.push("copied".to_string()),
    }
    if let (Some(old), Some(new)) = (&file.meta.old_mode, &file.meta.new_mode) {
        notes.push(format!("mode {old} → {new}"));
    }
    (!notes.is_empty()).then(|| format!("({})", notes.join(", ")))
}

/// What to tell the reviewer when the diff does not have a file's contents. The
/// author of a change can make git call a file binary, to hide code from the diff.
pub fn contents_note(file: &FileDiff) -> Option<&'static str> {
    const USUAL: &[&str] = &[
        "7z", "a", "avi", "avif", "bin", "bmp", "br", "bz2", "class", "db", "dll", "doc", "docx",
        "dylib", "eot", "exe", "flac", "gif", "gz", "heic", "icns", "ico", "jar", "jpeg", "jpg",
        "keystore", "lib", "mo", "mov", "mp3", "mp4", "o", "ogg", "otf", "parquet", "pdf", "png",
        "ppt", "pptx", "psd", "pyc", "so", "sqlite", "sqlite3", "tar", "tgz", "tif", "tiff", "ttf",
        "wasm", "wav", "webm", "webp", "woff", "woff2", "xls", "xlsx", "xz", "zip", "zst",
    ];
    if file.meta.kind == FileKind::Repository {
        return Some("(a git repository of its own: its files are not shown here)");
    }
    if !file.binary {
        return None;
    }
    if !file.hunks.is_empty() {
        return Some("(git calls this file binary, but it is text, so here it is)");
    }
    let name = file.path.rsplit('/').next().unwrap_or_default();
    let extension = name.rsplit_once('.').map(|(_, ext)| ext.to_lowercase());
    if extension.is_some_and(|ext| USUAL.contains(&ext.as_str())) {
        return Some("(binary file differs)");
    }
    Some("(WARNING: changes hidden, because git calls this file binary; look at the file itself)")
}

/// Strip ANSI SGR (`ESC [ ... m`) color sequences from `line`, returning the
/// clean text and the numeric SGR parameters before it (e.g. `[1, 36]` for bold
/// cyan). `ESC [ ... K`, which some tools print after a color, goes too.
///
/// Any other escape sequence stays: it is not coloring but part of the text, and
/// dropping it could hide something. [`reveal_invisible`] makes it harmless.
pub(crate) fn strip_sgr(line: &str) -> (String, Vec<u16>) {
    let mut clean = String::with_capacity(line.len());
    let mut codes: Vec<u16> = Vec::new();
    let mut rest = line;
    while let Some(at) = rest.find("\x1b[") {
        let (before, sequence) = rest.split_at(at);
        clean.push_str(before);
        if let Some((parameters, after)) = split_sgr(sequence) {
            // Further on they can come from a file, and must not make code look moved.
            if clean.is_empty() {
                codes.extend(parameters);
            }
            rest = after;
        } else {
            clean.push_str("\x1b[");
            rest = &sequence[2..];
        }
    }
    clean.push_str(rest);
    (clean, codes)
}

/// Split a color sequence off the start of `text`: its parameters, and what follows.
fn split_sgr(text: &str) -> Option<(Vec<u16>, &str)> {
    let body = text.strip_prefix("\x1b[")?;
    let end = body.find(|c: char| !(c.is_ascii_digit() || matches!(c, ';' | ':')))?;
    let (parameters, rest) = body.split_at(end);
    if let Some(rest) = rest.strip_prefix('m') {
        let parameters = parameters.split(';').filter_map(|p| p.parse().ok());
        return Some((parameters.collect(), rest));
    }
    Some((Vec::new(), rest.strip_prefix('K')?))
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

/// Whether `c`, which follows `before`, can make text look different from what it
/// is. Reviewers approve what they see, so nothing may move the cursor, hide, or
/// end a line unseen:
///
/// - Control characters: a terminal obeys them, so a backspace lets one piece of
///   code cover another. JavaScript and others end a line at a lone `\r`.
/// - Line and paragraph separators, which end a line in some languages.
/// - Direction controls ("Trojan Source") and characters with no width or ink,
///   which people cannot see but a compiler or a coding agent reads.
///
/// Joiners and variation selectors are fine where emoji and scripts use them.
fn is_deceptive(before: Option<char>, c: char) -> bool {
    let selector = |c| matches!(c, '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}');
    let joiner = |c| matches!(c, '\u{200c}' | '\u{200d}');
    match c {
        '\t' => false,
        _ if c.is_control() => true,
        '\u{ad}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}' => true,
        '\u{180b}'..='\u{180f}' | '\u{200b}' | '\u{200e}' | '\u{200f}' => true,
        '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}' => true,
        '\u{feff}' | '\u{ffa0}' | '\u{fff9}'..='\u{fffb}' => true,
        '\u{e0000}'..='\u{e007f}' => true,
        // `1️⃣` and the like have one after an ASCII character.
        '\u{fe0e}' | '\u{fe0f}'
            if before.is_some_and(|b| b.is_ascii_digit() || matches!(b, '#' | '*')) =>
        {
            false
        }
        _ if selector(c) => before.is_none_or(|b| b.is_ascii() || selector(b)),
        _ if joiner(c) => before.is_none_or(|b| b.is_ascii() || joiner(b)),
        _ => false,
    }
}

/// `text` with every deceptive character spelled out, as in `<U+202E>`.
pub fn revealed(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    let mut before = None;
    for c in text.chars() {
        if is_deceptive(before, c) {
            shown.push_str(&format!("<U+{:04X}>", c as u32));
        } else {
            shown.push(c);
        }
        before = Some(c);
    }
    shown
}

/// A path as a reviewer sees it. A tab is normal in code, but not here.
pub fn shown_path(path: &str) -> String {
    revealed(path).replace('\t', "<U+0009>")
}

/// Spell out deceptive characters, so that neither a reviewer nor an agent misses
/// them. Paths stay as they are, because files are found by them; whoever shows
/// one calls [`shown_path`]. Run this before anything computes positions in a line.
pub fn reveal_invisible(model: &mut DiffModel) {
    let reveal = |text: &mut String| {
        // The line ending of a file with Windows line endings.
        if text.ends_with('\r') {
            text.pop();
        }
        if !text.bytes().all(|b| matches!(b, b'\t' | b' '..=b'~')) {
            *text = revealed(text);
        }
    };
    let around = model.preamble.iter_mut().chain(&mut model.epilogue);
    around.for_each(reveal);
    for file in &mut model.files {
        file.preamble.iter_mut().for_each(reveal);
        for hunk in &mut file.hunks {
            reveal(&mut hunk.header);
            hunk.lines
                .iter_mut()
                .for_each(|line| reveal(&mut line.content));
        }
    }
}

/// Put a finished hunk into its file. Without one, nobody knows what it changes, so its
/// lines are only text.
fn flush_hunk(file: &mut Option<FileDiff>, hunk: &mut Option<Hunk>, text: &mut Vec<String>) {
    let Some(hunk) = hunk.take() else {
        return;
    };
    if let Some(file) = file {
        file.hunks.push(hunk);
        return;
    }
    text.push(hunk.header);
    for line in hunk.lines {
        let sign = match line.kind {
            LineKind::Context => ' ',
            LineKind::Add => '+',
            LineKind::Remove => '-',
        };
        text.push(format!("{sign}{}", line.content));
    }
}

fn set_file_path(file: &mut FileDiff, path: ParsedPath) {
    file.path = path.display;
    file.path_bytes = path.bytes;
}

/// Decode a git C-quoted path, whose opening quote is already gone, and return it with
/// what follows the closing one.
/// git escapes `"`, `\`, the control chars (`\a \b \t \n \v \f \r`), and — when
/// `core.quotepath` is on — high-bit bytes as `\ooo` octal. Bytes are rebuilt
/// and lossily re-UTF-8'd, so multi-byte chars emitted as octal round-trip.
fn unquote_c_path_bytes(body: &str) -> (Vec<u8>, &str) {
    let bytes = body.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            return (out, &body[i + 1..]);
        }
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
    (out, "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whatever_hides_or_moves_text_is_revealed() {
        for (text, shown) in [
            ("bad()\x08\x08ok", "bad()<U+0008><U+0008>ok"),
            ("// a\rb()", "// a<U+000D>b()"),
            ("// a\u{2028}b()", "// a<U+2028>b()"),
            ("\0\u{9b}2J\x7f", "<U+0000><U+009B>2J<U+007F>"),
            ("a\u{3164}=1", "a<U+3164>=1"),
            ("us\u{200d}er", "us<U+200D>er"),
            ("``\u{fe00}\u{e0101}", "``<U+FE00><U+E0101>"),
        ] {
            assert_eq!(revealed(text), shown);
        }
        for ordinary in [
            "\tlet x = 1;",
            "h\u{e9}llo \u{4f60}\u{597d} \u{645}\u{631}\u{62d}\u{628}\u{627}",
            "1\u{fe0f}\u{20e3} \u{2764}\u{fe0f}\u{200d}\u{1f525}",
            "\u{915}\u{94d}\u{200d}\u{937}",
        ] {
            assert_eq!(revealed(ordinary), ordinary);
        }
        assert_eq!(shown_path("evil\t.js"), "evil<U+0009>.js");
    }

    #[test]
    fn a_windows_line_ending_is_not_shown() {
        let mut model = parse_unified_diff_colored(
            "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -0,0 +1 @@ f\x08\n\x1b[32m+a\r\x1b[m\n",
        );
        reveal_invisible(&mut model);
        let hunk = &model.files[0].hunks[0];
        assert_eq!(hunk.lines[0].content, "a");
        assert_eq!(hunk.header, "@@ -0,0 +1 @@ f<U+0008>");
    }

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
    fn hidden_changes_are_pointed_out() {
        let note = |path: &str, mark: &str, rest: &str| {
            let text = format!(
                "diff --git a/{path} b/{path}\nindex 1..2\n{mark}Binary files a/{path} and b/{path} differ\n{rest}"
            );
            contents_note(&parse_unified_diff_colored(&text).files[0]).unwrap()
        };
        assert_eq!(note("img/logo.PNG", "", ""), "(binary file differs)");
        for path in ["src/main.rs", "Makefile", "png", "a.png/run"] {
            assert!(note(path, "", "").contains("changes hidden"), "{path}");
        }
        let body = "--- a/a.rs\n+++ b/a.rs\n@@ -0,0 +1 @@\n+x\n";
        assert!(note("a.rs", "\u{1}", body).contains("it is text"));
        // In a patch from elsewhere, that is another change to the file.
        for mark in ["", "\u{1b}[36m"] {
            assert!(note("a.rs", mark, body).contains("changes hidden"));
        }
    }

    /// Kind, content, and whether it was moved, of each changed line.
    fn changes(model: &DiffModel) -> Vec<(char, &str, bool)> {
        let hunks = model.files.iter().flat_map(|file| &file.hunks);
        let lines = hunks.flat_map(|hunk| &hunk.lines);
        let sign = |line: &DiffLine| match line.kind {
            LineKind::Add => '+',
            LineKind::Remove => '-',
            LineKind::Context => ' ',
        };
        lines
            .map(|line| (sign(line), line.content.as_str(), line.moved))
            .collect()
    }

    #[test]
    fn color_codes_in_a_file_neither_vanish_nor_make_its_code_look_moved() {
        let header = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1,2 @@\n";
        let plain = format!("{header} \u{1b}[31ma\u{1b}[m\n+\u{1b}[36mb\u{1b}[Kc\n");
        let mut model = parse_unified_diff_colored(&plain);
        reveal_invisible(&mut model);
        assert_eq!(
            changes(&model),
            [
                (' ', "<U+001B>[31ma<U+001B>[m", false),
                ('+', "<U+001B>[36mb<U+001B>[Kc", false),
            ]
        );
        // Colored by another program, it is anyone's guess whose codes they are.
        let colored = format!(
            "\u{1b}[1m{header} a\u{1b}[m\n\u{1b}[32m+\u{1b}[m\u{1b}[32mb\u{1b}[36mc\u{1b}[m\n"
        );
        let model = parse_unified_diff_colored(&colored);
        assert_eq!(changes(&model), [(' ', "a", false), ('+', "bc", false)]);
    }

    #[test]
    fn only_the_colors_of_git_are_taken_out() {
        for (colored, plain) in [
            (
                "\u{1b}[1mdiff --git a/x b/x\u{1b}[m\n",
                "diff --git a/x b/x\n",
            ),
            (
                "\u{1b}[36m@@ -1 +1 @@\u{1b}[m f\u{1b}[m\n",
                "@@ -1 +1 @@ f\n",
            ),
            (" a\u{1b}[m\r\n", " a\r\n"),
            ("\u{1b}[32m+a\u{1b}[36mb\u{1b}[m\n", "+a\u{1b}[36mb\n"),
            (
                "\u{1b}[32m+\u{1b}[36mb\u{1b}[m\u{1b}[m\n",
                "+\u{1b}[36mb\u{1b}[m\n",
            ),
            ("\u{1b}[1;35m-a\u{1b}[m", "\u{1}-a"),
            ("\u{1b}[36m+\u{1b}[m\n", "\u{1}+\n"),
            ("+++ b/x y\u{1b}[m\t\n", "+++ b/x y\t\n"),
            (
                "\u{1b}[31m--- a/x\u{1b}[m\t\u{1b}[m\n",
                "--- a/x\u{1b}[m\t\n",
            ),
        ] {
            assert_eq!(without_git_colors(colored), plain);
        }
        let moved = "@@ -1 +1 @@\n\u{1}-\u{1b}[31ma\n\u{1}+b\n+c\n";
        let model = parse_unified_diff_colored(&format!("--- a/x\n+++ b/x\n{moved}"));
        assert_eq!(
            changes(&model),
            [('-', "\u{1b}[31ma", true), ('+', "b", true)]
        );
    }

    #[test]
    fn a_marker_in_any_language_does_not_push_a_line_out() {
        let text =
            "--- a/x\n+++ b/x\n@@ -1 +1,2 @@\n-a\n\\ Kein Zeilenumbruch\n+b\n\\ Keiner\n+c\n";
        let model = parse_unified_diff(text);
        assert_eq!(
            changes(&model),
            [('-', "a", false), ('+', "b", false), ('+', "c", false)]
        );
        let lines = &model.files[0].hunks[0].lines;
        assert!(lines[0].no_newline && lines[1].no_newline && !lines[2].no_newline);
    }

    #[test]
    fn a_binary_patch_is_pointed_out() {
        let text = "diff --git a/x.rs b/x.rs\nindex 1..2 100644\nGIT binary patch\nliteral 2\n\
                    JcmZQzVB`P-01f~N\n\ndelta 3\nKcmZQz\n\n-- \n2.43.0\n";
        let model = parse_unified_diff(text);
        assert_eq!(model.files.len(), 1);
        assert!(contents_note(&model.files[0])
            .unwrap()
            .contains("changes hidden"));
        assert_eq!(model.epilogue, ["-- ", "2.43.0"]);
    }

    #[test]
    fn text_between_files_is_kept() {
        let text = "1111111 one\ndiff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -0,0 +1 @@\n+x\n\n\
                    2222222 two\nSubmodule lib 1..2:\n  > three\n\
                    diff --git a/run b/run\nold mode 100644\nnew mode 100755\n\n\
                    3333333 four\n\n    message\n\n\
                    --- a/y\n+++ b/y\n@@ -1 +0,0 @@\n-y\n\
                    @@@ -1 -1 +1 @@@\n++z\nBinary files a/z and b/z differ\nOnly in b: new.js\n\n";
        let model = parse_unified_diff(text);
        let preambles: Vec<_> = model.files.iter().map(|file| &file.preamble[..]).collect();
        let submodule = ["2222222 two", "Submodule lib 1..2:", "  > three"];
        let commit = ["3333333 four", "", "    message"];
        assert_eq!(model.preamble, ["1111111 one"]);
        assert_eq!(preambles, [&[] as &[&str], &submodule, &commit]);
        // Git knows the first line of these only in a merge.
        let rest = [
            "@@@ -1 -1 +1 @@@",
            "++z",
            "Binary files a/z and b/z differ",
            "Only in b: new.js",
        ];
        assert_eq!(model.epilogue, rest);
        assert!(model.files.iter().all(|file| !file.binary));
    }

    #[test]
    fn a_mode_tells_links_and_repositories_from_files() {
        let kind = |header: &str| {
            let text = format!("diff --git a/x b/x\n{header}\n");
            let file = parse_unified_diff(&text).files.remove(0);
            (file.meta.kind, contents_note(&file).is_some())
        };
        let (link, repository) = (FileKind::SymbolicLink, FileKind::Repository);
        for (mode, expected) in [
            ("100755", (FileKind::File, false)),
            ("120000", (link, false)),
            ("160000", (repository, true)),
        ] {
            assert_eq!(kind(&format!("new file mode {mode}\nindex 0..1")), expected);
            assert_eq!(
                kind(&format!("deleted file mode {mode}\nindex 1..0")),
                expected
            );
            assert_eq!(kind(&format!("index 1..2 {mode}")), expected);
        }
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

        // An empty, binary, or merely executable file has nothing but this line.
        for (names, path) in [
            (
                "a/my dir/my logo.png b/my dir/my logo.png",
                "my dir/my logo.png",
            ),
            ("a/x b/x b/x b/x", "x b/x"),
            (r#""a/x\"b/\303\251" "b/x\"b/\303\251""#, "x\"b/é"),
            ("a/x b/x", "x"),
        ] {
            let text = format!("diff --git {names}\nnew file mode 100644\nindex 0..1\n");
            assert_eq!(parse_unified_diff(&text).files[0].path, path);
        }

        let non_utf8 = "diff --git \"a/bad\\377\" \"b/bad\\377\"\n--- \"a/bad\\377\"\n+++ \"b/bad\\377\"\n@@ -1 +1 @@\n-a\n+b\n";
        let file = &parse_unified_diff(non_utf8).files[0];
        assert_eq!(file.path_bytes, b"bad\xff");
    }

    /// Each file's name, after the other names that the patch has for it.
    fn titles(patch: &str) -> Vec<String> {
        let title = |file: FileDiff| match file.meta.old_path {
            Some(others) => format!("{others} → {}", file.path),
            None => file.path,
        };
        let files = parse_unified_diff(patch).files;
        files.into_iter().map(title).collect()
    }

    #[test]
    fn names_are_read_with_any_prefix() {
        for (old_prefix, new_prefix) in [("a/", "b/"), ("i/", "w/"), ("", ""), ("old/", "new/")] {
            for name in ["x", "a b", "b/x", "x b/x", "lib/a", " b"] {
                let sides = [old_prefix, name, " ", new_prefix, name].concat();
                let header = format!("diff --git {sides}\nindex 1..2 100644\n");
                let more = format!("--- {old_prefix}{name}\t\n+++ {new_prefix}{name}\t\n");
                assert_eq!(titles(&header), [name], "{header}");
                assert_eq!(titles(&format!("{header}{more}")), [name], "{header}{more}");
            }
            for (old, new) in [
                ("src/x", "lib/x"),
                ("docs/a b.md", "a/a"),
                ("a a", "b/x"),
                ("x", "x.md"),
            ] {
                let patch = format!(
                    "diff --git {old_prefix}{old} {new_prefix}{new}\nsimilarity index 90%\n\
                     rename from {old}\nrename to {new}\nindex 1..2 100644\n\
                     --- {old_prefix}{old}\t\n+++ {new_prefix}{new}\t\n"
                );
                assert_eq!(titles(&patch), [format!("{old} → {new}")], "{patch}");
            }
        }
    }

    /// Each of these patches is made to look like a change to another file, but
    /// `git apply` changes `main.rs` with it.
    #[test]
    fn a_change_cannot_pose_as_one_to_another_file() {
        const HUNK: &str = "@@ -1 +1 @@\n-safe\n+evil\n";
        const MAIN: &str = "--- a/main.rs\n+++ b/main.rs\n";
        const GIT_MAIN: &str = "diff --git a/main.rs b/main.rs\n";
        const GIT_OTHER: &str = "diff --git a/x b/x\n";
        for (patch, expected) in [
            // Below its changes, nothing names a file any more.
            (&[GIT_MAIN, MAIN, HUNK, "+++ b/x\n"], &["main.rs"][..]),
            (&[GIT_MAIN, MAIN, HUNK, "rename to x\n"], &["main.rs"]),
            // A line that git does not know does not make the next header part of the file.
            (
                &["--- a/x\n+++ b/x\n", HUNK, "@@ x @@\n", MAIN, HUNK],
                &["b/x", "b/main.rs"],
            ),
            (
                &["diff --cc x\n@@@ -1 -1 +1 @@@\n  a\n", MAIN, HUNK],
                &["x", "b/main.rs"],
            ),
            (&["diff --cc x\n", MAIN, HUNK], &["x", "b/main.rs"]),
            (&[GIT_OTHER, "x\n", MAIN, HUNK], &["x", "b/main.rs"]),
            // The first line counts for less than the others.
            (&[GIT_OTHER, MAIN, HUNK], &["x → main.rs"]),
            (
                &[GIT_OTHER, "+++ b/main.rs\n--- a/main.rs\n", HUNK],
                &["x → main.rs"],
            ),
            (
                &[GIT_OTHER, "copy to main.rs\n--- a/x\n", HUNK],
                &["x → main.rs"],
            ),
            (
                &[GIT_OTHER, "rename from y\nrename to main.rs\n", HUNK],
                &["y → x → main.rs"],
            ),
            // Whatever the first folder is, it goes.
            (
                &[GIT_OTHER, "--- docs/main.rs\n+++ docs/main.rs\n", HUNK],
                &["docs/main.rs → x → main.rs"],
            ),
            (
                &[GIT_MAIN, "new file mode 100644\n+++ docs/main.rs\n"],
                &["docs/main.rs → main.rs"],
            ),
            // It stays once a file above has none.
            (
                &[
                    "--- x\n+++ x\n",
                    HUNK,
                    GIT_OTHER,
                    "--- main.rs\n+++ main.rs\n",
                    HUNK,
                ],
                &["x", "main.rs"],
            ),
            // The new name counts, unless it only has something added.
            (
                &["--- a/main.rs.md\n+++ b/main.rs\n", HUNK],
                &["a/main.rs.md → b/main.rs"],
            ),
            (
                &["--- a/main.rs\n+++ b/main.rs.md\n", HUNK],
                &["b/main.rs.md → a/main.rs"],
            ),
            // Without other names, that of an empty header above counts.
            (
                &[GIT_MAIN, GIT_OTHER, "index 1..2\n", HUNK],
                &["main.rs", "x → main.rs"],
            ),
            (
                &[GIT_MAIN, GIT_OTHER, "index 1..2\nGIT binary patch\n"],
                &["main.rs", "x → main.rs"],
            ),
            (
                &[GIT_OTHER, GIT_MAIN, "deleted file mode 100644\n"],
                &["x", "main.rs"],
            ),
        ] as [(&[&str], &[&str]); 18]
        {
            let patch = patch.concat();
            assert_eq!(titles(&patch), expected, "{patch}");
        }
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

        let (clean, _) = strip_sgr("\x1b[31m\x1b[Kold\x1b[m\x1b[K");
        assert_eq!(clean, "old");
        // Not a color, so it stays, for `reveal_invisible` to show.
        for text in ["before\x1b[1~after", "before\x1b[31", "a\x1b]0;t\x07"] {
            assert_eq!(strip_sgr(text), (text.to_string(), Vec::new()));
        }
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

    /// With `-U0`, git counts a line too few in this merge. It must not vanish.
    #[test]
    fn a_merge_that_git_counts_wrong_keeps_all_its_lines() {
        let model = parse_unified_diff(
            "diff --cc f\nindex 1,2..3\nmode 100644,100644..100755\n--- a/f\n+++ b/f\n\
             @@@ -5,0 -6,1 +6,3 @@@\n++<<<<<<< HEAD\n ++ y\n++=======\n+ a\n -a\n\
             * Unmerged path g\n",
        );
        assert_eq!(
            changes(&model),
            [
                ('+', "<<<<<<< HEAD", false),
                ('+', "+ y", false),
                ('+', "=======", false),
                ('+', "a", false),
                ('-', "a", false),
            ]
        );
        let meta = &model.files[0].meta;
        assert_eq!(meta.old_mode.as_deref(), Some("100644,100644"));
        assert_eq!(meta.new_mode.as_deref(), Some("100755"));
        assert_eq!(model.epilogue, ["* Unmerged path g"]);
    }

    #[test]
    fn a_patch_without_a_header_is_shown_as_text() {
        let text = "@@ -1 +1 @@\n-a\n+b\n+c";
        let model = parse_unified_diff(text);
        assert_eq!(
            (model.files.len(), model.preamble.join("\n")),
            (0, text.into())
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
