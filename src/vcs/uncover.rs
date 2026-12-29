//! Shows text files that git calls binary. Git does so when `.gitattributes`
//! says `-diff`, or when the file has a NUL byte near its start. The author of a
//! change controls both, and git then prints one line in place of the code.

use std::collections::HashMap;

use crate::diff::{parse_unified_diff_colored, FileDiff, BINARY_FILES, MARK};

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
    // Whatever a file contains, its lines begin with a sign.
    if !patch.lines().any(|line| line.starts_with(BINARY_FILES)) {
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
/// files` line stays, so that the reviewer learns of it. Its [`MARK`] tells that the
/// text is from here: in a patch from elsewhere, what follows such a line can be a
/// change of its own.
pub fn splice(patch: &str, as_text: &str) -> String {
    // Both have the same header above the changes. Its first line alone would not do,
    // because a file that turns into a link has two sections.
    let bodies: HashMap<&str, &str> = sections(as_text)
        .into_iter()
        .filter(|section| is_text(section))
        .filter_map(|section| split_before(section, "--- "))
        .collect();
    let mut whole = String::with_capacity(patch.len() + as_text.len());
    for section in sections(patch) {
        let hidden = split_before(section, BINARY_FILES)
            .and_then(|(header, line)| Some((header, line, bodies.get(header)?)));
        match hidden {
            Some((header, line, body)) => {
                whole.push_str(header);
                whole.push(MARK);
                whole.push_str(line);
                whole.push_str(body);
            }
            None => whole.push_str(section),
        }
    }
    whole
}

/// Cut a patch before the header of each file.
fn sections(patch: &str) -> Vec<&str> {
    let mut sections = Vec::new();
    let (mut start, mut at) = (0, 0);
    for line in patch.split_inclusive('\n') {
        // Lines of a file never begin like this: a sign comes first.
        if line.starts_with("diff --") {
            sections.push(&patch[start..at]);
            start = at;
        }
        at += line.len();
    }
    sections.push(&patch[start..]);
    sections
}

/// Cut a section before the line that starts with `start`, and is not its first.
fn split_before<'a>(section: &'a str, start: &str) -> Option<(&'a str, &'a str)> {
    let at = section.find(&format!("\n{start}"))?;
    Some(section.split_at(at + 1))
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

    const HIDDEN: &str = "diff --git a/a.rs b/a.rs\nindex 1..2\n\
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
    fn a_file_that_turns_into_a_link_keeps_its_own_text() {
        let file = "diff --git a/a b/a\ndeleted file mode 100644\nindex 1..0\n";
        let link = "diff --git a/a b/a\nnew file mode 120000\nindex 0..2\n\
                    --- /dev/null\n+++ b/a\n@@ -0,0 +1 @@\n+b\n";
        let text = "--- a/a\n+++ /dev/null\n@@ -1 +0,0 @@\n-check();\n";
        let patch = format!("{file}Binary files a/a and /dev/null differ\n{link}");
        let whole = splice(&patch, &format!("{file}{text}{link}"));
        let files = parse_unified_diff_colored(&whole).files;
        let first = |file: &FileDiff| file.hunks[0].lines[0].content.clone();
        assert_eq!(
            files.iter().map(first).collect::<Vec<_>>(),
            ["check();", "b"]
        );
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
