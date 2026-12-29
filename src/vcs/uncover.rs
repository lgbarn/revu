//! Shows text files that git calls binary. Git does so when `.gitattributes`
//! says `-diff`, or when the file has a NUL byte near its start. The author of a
//! change controls both, and git then prints one line in place of the code.

use std::collections::{HashMap, HashSet};

use crate::diff::{parse_unified_diff_colored, strip_sgr, FileDiff};

/// Largest version of a file that is looked into. Beyond it, the reviewer reads
/// that the contents are hidden (see [`crate::diff::contents_note`]).
const FILE_MAX: u64 = 2 * 1024 * 1024;
/// Most that is looked into at once.
const TOTAL_MAX: u64 = 16 * 1024 * 1024;

/// The files that `patch` shows as binary and that are small enough to look into.
/// `sizes` gives the size of the larger version of each file.
pub fn candidates(
    patch: &str,
    sizes: impl FnOnce(&[FileDiff]) -> Vec<Option<u64>>,
) -> Vec<FileDiff> {
    // Whatever a file contains, its lines begin with a sign or a color.
    if !patch.lines().any(is_binary_line) {
        return Vec::new();
    }
    let mut files = parse_unified_diff_colored(patch).files;
    files.retain(|file| file.binary);
    let sizes = sizes(&files);
    let mut left = TOTAL_MAX;
    let small = files.into_iter().zip(sizes).filter(|(_, size)| {
        let Some(size) = size.filter(|&size| size <= FILE_MAX.min(left)) else {
            return false;
        };
        left -= size;
        true
    });
    small.map(|(file, _)| file).collect()
}

/// `patch`, with the lines of those files that `as_text` shows to be text after
/// all. `as_text` is the output of the same command with `--text`. The `Binary
/// files` line stays, so that the reviewer learns of it.
pub fn splice(patch: &str, as_text: &str) -> String {
    let bodies: HashMap<String, &str> = sections(as_text)
        .into_iter()
        .filter(|(_, section)| is_text(section))
        .filter_map(|(header, section)| Some((header?, &section[body_start(section)?..])))
        .collect();
    let mut done = HashSet::new();
    let mut whole = String::with_capacity(patch.len() + as_text.len());
    for (header, section) in sections(patch) {
        whole.push_str(section);
        let Some(header) = header.filter(|_| section.lines().any(is_binary_line)) else {
            continue;
        };
        if let Some(body) = bodies.get(&header) {
            if done.insert(header) {
                whole.push_str(body);
            }
        }
    }
    whole
}

fn is_binary_line(line: &str) -> bool {
    line.starts_with("Binary files ")
}

/// Cut a patch before the header of each file. The first part has no header.
fn sections(patch: &str) -> Vec<(Option<String>, &str)> {
    let mut sections = Vec::new();
    let (mut start, mut at, mut header) = (0, 0, None);
    for line in patch.split_inclusive('\n') {
        // Lines of a file never begin like this: a sign comes first.
        let (plain, _) = strip_sgr(line.trim_end_matches('\n'));
        if plain.starts_with("diff --") {
            sections.push((header.replace(plain), &patch[start..at]));
            start = at;
        }
        at += line.len();
    }
    sections.push((header, &patch[start..]));
    sections
}

/// Where the `---` line of a section starts.
fn body_start(section: &str) -> Option<usize> {
    let mut at = 0;
    for line in section.split_inclusive('\n') {
        if strip_sgr(line).0.starts_with("--- ") {
            return Some(at);
        }
        at += line.len();
    }
    None
}

/// Whether a person could read this. Images and programs are full of control
/// characters and bytes that are no text. One NUL does not make a file binary.
fn is_text(section: &str) -> bool {
    let model = parse_unified_diff_colored(section);
    let hunks = model.files.iter().flat_map(|file| &file.hunks);
    let (mut all, mut odd) = (0usize, 0usize);
    for line in hunks.flat_map(|hunk| &hunk.lines) {
        for c in line.content.chars() {
            all += 1;
            let control = c.is_control() && !matches!(c, '\t' | '\r');
            odd += usize::from(control || c == char::REPLACEMENT_CHARACTER);
        }
    }
    all > 0 && odd * 10 <= all
}

#[cfg(test)]
mod tests {
    use super::*;

    const HIDDEN: &str = "\u{1b}[1mdiff --git a/a.rs b/a.rs\u{1b}[m\nindex 1..2\n\
                          Binary files a/a.rs and b/a.rs differ\n";

    fn as_text(line: &str) -> String {
        format!("diff --git a/a.rs b/a.rs\nindex 1..2\n--- a/a.rs\n+++ b/a.rs\n@@ -0,0 +1 @@\n+{line}\n")
    }

    #[test]
    fn text_is_put_in_and_binary_is_not() {
        let patch = format!(
            "commit 1\n\n{HIDDEN}diff --git a/b b/b\n--- a/b\n+++ b/b\n@@ -0,0 +1 @@\n+b\n"
        );
        let whole = splice(&patch, &as_text("let secret = 1;\0"));
        let model = parse_unified_diff_colored(&whole);
        let [a, b] = &model.files[..] else {
            panic!("{whole}");
        };
        assert!(a.binary);
        assert_eq!(a.hunks[0].lines[0].content, "let secret = 1;\0");
        assert_eq!(b.hunks[0].lines.len(), 1);
        assert_eq!(splice(&patch, &as_text("P\u{fffd}\0\u{1}a\0b")), patch);
    }

    #[test]
    fn large_files_are_left_out() {
        let found = |size| candidates(HIDDEN, |files| vec![size; files.len()]).len();
        assert_eq!(found(Some(FILE_MAX)), 1);
        assert_eq!(found(Some(FILE_MAX + 1)), 0);
        assert_eq!(found(None), 0);
        assert!(candidates("diff --git a/a b/a\n", |_| unreachable!()).is_empty());
    }
}
