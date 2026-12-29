//! Line comments: notes the reviewer leaves on diff lines, kept in memory and
//! exported as plain text for a person or a coding agent to act on.
//!
//! A comment remembers the line it was written on (its text, number, and
//! neighbors), so it can follow that line when the diff is refreshed. If the line
//! is gone the comment is kept and marked outdated: a refresh never drops one.
//! Pure over the [`DiffModel`]; the app owns the keys, clipboard, and file.

use crate::diff::{DiffLine, DiffModel, Hunk, LineKind};
use crate::render::{parse_hunk_new_start, parse_hunk_old_start};

/// A line's place in one particular [`DiffModel`]. Orders as the diff reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LinePos {
    pub file: usize,
    pub hunk: usize,
    pub line: usize,
}

/// What identifies a line across refreshes, and what the export says about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anchor {
    path: String,
    /// Set in a commit's diff, where a line number alone would be ambiguous.
    commit: Option<String>,
    removed: bool,
    /// Old-side number of a removed line, new-side number of any other.
    /// `None` when git gives no single number (a line removed by a merge).
    number: Option<usize>,
    content: String,
    before: Option<String>,
    after: Option<String>,
}

/// One side of a hunk, as `(index in the hunk, line number, line)`.
fn side_lines(hunk: &Hunk, removed: bool) -> Vec<(usize, Option<usize>, &DiffLine)> {
    let (start, absent) = if removed {
        (parse_hunk_old_start(&hunk.header), LineKind::Add)
    } else {
        (parse_hunk_new_start(&hunk.header), LineKind::Remove)
    };
    hunk.lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.kind != absent)
        .enumerate()
        .map(|(nth, (index, line))| (index, start.map(|start| start + nth), line))
        .collect()
}

/// The commit whose diff holds `file`, from the header above it: the nearest one
/// in `git log -p` output, else the one `git show` prints first.
fn commit_of(model: &DiffModel, file: usize) -> Option<String> {
    let hash = |preamble: &Vec<String>| {
        let mut commits = preamble.iter().filter_map(|l| l.strip_prefix("commit "));
        let hash = commits.next_back()?.split_whitespace().next()?;
        Some(hash.chars().take(12).collect())
    };
    let above = model.files[..=file].iter().rev();
    above
        .map(|file| &file.preamble)
        .chain([&model.preamble])
        .find_map(hash)
}

impl Anchor {
    pub fn new(model: &DiffModel, pos: LinePos) -> Option<Self> {
        let file = model.files.get(pos.file)?;
        let hunk = file.hunks.get(pos.hunk)?;
        let removed = hunk.lines.get(pos.line)?.kind == LineKind::Remove;
        let lines = side_lines(hunk, removed);
        let at = lines.iter().position(|&(index, ..)| index == pos.line)?;
        let content = |at: usize| lines.get(at).map(|(.., line)| line.content.clone());
        Some(Self {
            path: file.path.clone(),
            commit: commit_of(model, pos.file),
            removed,
            number: lines[at].1,
            content: content(at)?,
            before: at.checked_sub(1).and_then(content),
            after: content(at + 1),
        })
    }

    /// Find this line in `model`. The flag is false when the line itself is gone
    /// and the position is just the nearest one left in its file.
    ///
    /// Equal lines are told apart by their neighbors, then by distance. A line
    /// with no letters or digits (`}`, a blank) needs a matching neighbor too:
    /// alone it would match almost anywhere.
    pub fn locate(&self, model: &DiffModel) -> Option<(LinePos, bool)> {
        let distinctive = self.content.contains(char::is_alphanumeric);
        let mut same = None;
        let mut nearest = None;
        for (file_index, file) in model.files.iter().enumerate() {
            if file.path != self.path {
                continue;
            }
            let other_commit = commit_of(model, file_index) != self.commit;
            for (hunk_index, hunk) in file.hunks.iter().enumerate() {
                let lines = side_lines(hunk, self.removed);
                for (at, &(index, number, line)) in lines.iter().enumerate() {
                    let pos = LinePos {
                        file: file_index,
                        hunk: hunk_index,
                        line: index,
                    };
                    let distance = match (number, self.number) {
                        (Some(a), Some(b)) => a.abs_diff(b),
                        _ => 0,
                    };
                    let rank = (other_commit, distance);
                    if nearest.is_none_or(|(best, _)| rank < best) {
                        nearest = Some((rank, pos));
                    }
                    if line.content != self.content
                        || (line.kind == LineKind::Remove) != self.removed
                    {
                        continue;
                    }
                    let content = |at: usize| lines.get(at).map(|(.., l)| l.content.as_str());
                    let before = at.checked_sub(1).and_then(content);
                    let differing = usize::from(before != self.before.as_deref())
                        + usize::from(content(at + 1) != self.after.as_deref());
                    if differing == 2 && !distinctive {
                        continue;
                    }
                    let rank = (other_commit, differing, distance);
                    if same.is_none_or(|(best, _)| rank < best) {
                        same = Some((rank, pos));
                    }
                }
            }
        }
        let gone = nearest.map(|(_, pos)| (pos, false));
        same.map(|(_, pos)| (pos, true)).or(gone)
    }

    /// `line 12` or `removed line 9`, for the status bar.
    pub fn label(&self) -> String {
        let removed = if self.removed { "removed " } else { "" };
        match self.number {
            Some(number) => format!("{removed}line {number}"),
            None => format!("{removed}line"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comment {
    anchor: Anchor,
    /// Where to show it; `None` while its file is not in the diff.
    pub pos: Option<LinePos>,
    /// The commented line is no longer in the diff.
    pub outdated: bool,
    pub text: String,
}

/// Every comment of the session.
#[derive(Debug, Default)]
pub struct Comments {
    items: Vec<Comment>,
}

impl Comments {
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// `3 comments`, for messages.
    pub fn count_label(&self) -> String {
        let plural = if self.len() == 1 { "" } else { "s" };
        format!("{} comment{plural}", self.len())
    }

    /// The comments shown at `pos`. Usually one at most, but a refresh can bring
    /// the comments of vanished lines together on the nearest one left.
    pub fn at(&self, pos: LinePos) -> impl Iterator<Item = &Comment> {
        self.items.iter().filter(move |c| c.pos == Some(pos))
    }

    /// Set the comment on a line, replacing the first one there. Blank text
    /// deletes it.
    pub fn set(&mut self, model: &DiffModel, pos: LinePos, text: &str) {
        let text = printable(text.trim());
        if text.is_empty() {
            self.remove(pos);
        } else if let Some(comment) = self.items.iter_mut().find(|c| c.pos == Some(pos)) {
            comment.text = text;
        } else if let Some(anchor) = Anchor::new(model, pos) {
            self.items.push(Comment {
                anchor,
                pos: Some(pos),
                outdated: false,
                text,
            });
        }
    }

    /// Delete the first comment on a line; false when it has none.
    pub fn remove(&mut self, pos: LinePos) -> bool {
        let found = self.items.iter().position(|c| c.pos == Some(pos));
        found.map(|index| self.items.remove(index)).is_some()
    }

    /// Follow the commented lines into a refreshed model.
    pub fn relocate(&mut self, model: &DiffModel) {
        for comment in &mut self.items {
            let found = comment.anchor.locate(model);
            comment.pos = found.map(|(pos, _)| pos);
            comment.outdated = !found.is_some_and(|(_, same)| same);
            if let Some((pos, true)) = found {
                if let Some(anchor) = Anchor::new(model, pos) {
                    comment.anchor = anchor;
                }
            }
        }
    }

    /// Every comment as plain text, in diff order:
    ///
    /// ```text
    /// src/app.rs:42
    /// > let total = 0;
    /// Rename this.
    /// ```
    ///
    /// The result goes straight to a terminal, and paths and lines come from an
    /// untrusted diff, so control characters are dropped.
    pub fn export(&self) -> String {
        let mut ordered: Vec<&Comment> = self.items.iter().collect();
        ordered.sort_by_key(|c| (c.pos.is_none(), c.pos));
        let entries: Vec<String> = ordered
            .into_iter()
            .map(|comment| {
                let anchor = &comment.anchor;
                let mut location = printable(&anchor.path);
                if let Some(number) = anchor.number {
                    location.push_str(&format!(":{number}"));
                }
                let mut notes = Vec::new();
                if anchor.removed {
                    notes.push("removed line".to_string());
                }
                if let Some(commit) = &anchor.commit {
                    notes.push(format!("commit {}", printable(commit)));
                }
                if comment.outdated {
                    notes.push("no longer in the diff".to_string());
                }
                if !notes.is_empty() {
                    location.push_str(&format!(" ({})", notes.join(", ")));
                }
                let quoted = printable(&anchor.content);
                format!("{location}\n> {quoted}\n{}\n", comment.text)
            })
            .collect();
        entries.join("\n")
    }
}

/// `text` without control characters, which could drive the terminal. Tabs stay
/// and line breaks become spaces, so the result is always one line.
pub fn printable(text: &str) -> String {
    text.replace("\r\n", " ")
        .replace(['\n', '\r'], " ")
        .chars()
        .filter(|&c| c == '\t' || !c.is_control())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse_unified_diff;

    const DIFF: &str = "\
diff --git a/a.rs b/a.rs
--- a/a.rs
+++ b/a.rs
@@ -10,5 +10,6 @@
 fn one() {
-    old();
+    new();
+    extra();
 }
 fn two() {
 }
";

    fn pos(line: usize) -> LinePos {
        LinePos {
            file: 0,
            hunk: 0,
            line,
        }
    }

    fn commented(line: usize) -> Comments {
        let mut comments = Comments::default();
        comments.set(&parse_unified_diff(DIFF), pos(line), "note");
        comments
    }

    #[test]
    fn export_lists_comments_in_diff_order_with_their_lines() {
        let model = parse_unified_diff(DIFF);
        let mut comments = Comments::default();
        comments.set(&model, pos(3), " Is this needed? ");
        comments.set(&model, pos(1), "Why drop this?");
        assert_eq!(
            comments.export(),
            "a.rs:11 (removed line)\n>     old();\nWhy drop this?\n\n\
             a.rs:12\n>     extra();\nIs this needed?\n"
        );
        assert_eq!(comments.count_label(), "2 comments");
    }

    #[test]
    fn setting_again_edits_and_blank_text_deletes() {
        let model = parse_unified_diff(DIFF);
        let mut comments = commented(2);
        comments.set(&model, pos(2), "better");
        assert_eq!(comments.len(), 1);
        assert_eq!(comments.at(pos(2)).next().unwrap().text, "better");
        comments.set(&model, pos(2), "  ");
        assert!(comments.is_empty());
        assert!(!comments.remove(pos(2)));
        assert_eq!(comments.export(), "");
    }

    #[test]
    fn a_comment_follows_its_line_when_the_diff_shifts() {
        let mut comments = commented(3);
        let shifted = DIFF.replace("@@ -10,5 +10,6 @@\n", "@@ -10,5 +10,7 @@\n+// added\n");
        comments.relocate(&parse_unified_diff(&shifted));
        assert!(comments.at(pos(4)).next().is_some());
        assert!(comments.export().starts_with("a.rs:13\n>     extra();"));
    }

    #[test]
    fn repeated_lines_are_told_apart_by_their_neighbors() {
        // The second `}` is at index 6. Pushed down by four lines, the first `}`
        // lands nearer to where it was.
        let mut comments = commented(6);
        let added = "+x\n+x\n+x\n+x\n";
        let shifted = DIFF.replace(
            "@@ -10,5 +10,6 @@\n",
            &format!("@@ -10,5 +10,10 @@\n{added}"),
        );
        comments.relocate(&parse_unified_diff(&shifted));
        assert!(comments.at(pos(10)).next().is_some());
        assert!(comments.export().starts_with("a.rs:19\n> }"));
    }

    #[test]
    fn a_comment_outlives_its_line_and_its_file() {
        let mut comments = commented(3);
        let changed = parse_unified_diff(&DIFF.replace("extra()", "renamed()"));
        comments.relocate(&changed);
        assert!(comments.at(pos(3)).next().unwrap().outdated);
        let expected = "a.rs:12 (no longer in the diff)\n>     extra();\nnote\n";
        assert_eq!(comments.export(), expected);

        comments.relocate(&DiffModel::default());
        assert_eq!(comments.export(), expected);

        // Undoing the change puts the comment back where it was.
        comments.relocate(&parse_unified_diff(DIFF));
        assert!(!comments.at(pos(3)).next().unwrap().outdated);
    }

    #[test]
    fn a_removed_line_that_returns_is_outdated() {
        let mut comments = commented(1);
        comments.relocate(&parse_unified_diff(&DIFF.replace("-    old", "     old")));
        assert!(comments.export().contains("(removed line, no longer"));
    }

    #[test]
    fn a_line_in_a_commit_names_that_commit() {
        let log = format!(
            "commit 1111111111111111\n\n    One\n\n{DIFF}\ncommit 2222222222222222\n\n    Two\n\n{DIFF}"
        );
        let model = parse_unified_diff(&log);
        assert_eq!(model.files.len(), 2);
        let mut comments = Comments::default();
        for file in 0..2 {
            comments.set(&model, LinePos { file, ..pos(2) }, "note");
        }
        let text = comments.export();
        assert!(text.starts_with("a.rs:11 (commit 111111111111)\n"));
        assert!(text.contains("a.rs:11 (commit 222222222222)\n"), "{text}");
        // A reload keeps each comment on its own commit.
        comments.relocate(&model);
        assert_eq!(comments.export(), text);
    }

    #[test]
    fn export_cannot_drive_the_terminal() {
        let model = parse_unified_diff(&DIFF.replace("extra()", "\x1b]52;c;eA==\x07\u{9b}2J"));
        let mut comments = Comments::default();
        comments.set(&model, pos(3), "pasted\r\ntext\x1b[2J");
        let text = comments.export();
        assert!(!text.contains(|c: char| c.is_control() && c != '\n'));
        assert!(text.ends_with("\npasted text[2J\n"), "{text:?}");
    }
}
