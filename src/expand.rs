//! The unchanged code between the changes of a pull request. Local diffs come with
//! whole files, but GitHub and GitLab send three lines around each change. revu
//! shows a bar where they left lines out, and loads the file when it is opened.
//!
//! Each hunk takes in the lines above it, so the hunks stay what they were, and
//! everything that works on a local diff works on the loaded lines too.

use std::ops::Range;

use anyhow::{bail, Result};

use crate::diff::{DiffLine, DiffModel, FileDiff, FileStatus, Hunk, LineKind};
use crate::render::{parse_hunk_new_start, parse_hunk_old_start};

/// Unchanged lines that the hosts send around each change.
const AROUND: usize = 3;

/// Note which files have more lines than the diff shows. For the diffs of hosts.
pub fn mark(model: &mut DiffModel) {
    for file in &mut model.files {
        let whole = matches!(file.meta.status, FileStatus::Added | FileStatus::Deleted);
        let numbered = file.hunks.iter().all(|hunk| sides(hunk).is_some());
        file.left_out = !whole && !file.binary && !file.hunks.is_empty() && numbered;
    }
}

/// The line numbers that a hunk covers on the old side.
fn old_side(hunk: &Hunk) -> Option<Range<usize>> {
    covered(hunk, parse_hunk_old_start(&hunk.header)?, LineKind::Add)
}

/// The line numbers that a hunk covers on the new side.
fn new_side(hunk: &Hunk) -> Option<Range<usize>> {
    covered(hunk, parse_hunk_new_start(&hunk.header)?, LineKind::Remove)
}

/// The line numbers on the side that starts at `start` and has no `absent` lines.
fn covered(hunk: &Hunk, start: usize, absent: LineKind) -> Option<Range<usize>> {
    let count = hunk.lines.iter().filter(|l| l.kind != absent).count();
    // A side without lines carries the number of the line above it.
    let start = start.checked_add(usize::from(count == 0))?;
    // Lines count from 1. The numbers are the host's word, so check them.
    (start > 0).then_some(start..start.checked_add(count)?)
}

fn sides(hunk: &Hunk) -> Option<[Range<usize>; 2]> {
    Some([old_side(hunk)?, new_side(hunk)?])
}

/// Whether a diff leaves out lines above the `hunk`-th hunk, as patches and the
/// diffs that git sends to its pager do. Also when its line numbers make no sense.
pub fn skips_lines_above(file: &FileDiff, hunk: usize) -> bool {
    let skipped = |side: fn(&Hunk) -> Option<Range<usize>>| {
        let above = match hunk.checked_sub(1) {
            Some(previous) => side(&file.hunks[previous])?.end,
            None => 1,
        };
        Some(side(&file.hunks[hunk])?.start != above)
    };
    // The diff of a merge only has numbers for the new side.
    skipped(new_side).unwrap_or(true) || skipped(old_side).unwrap_or(false)
}

/// The unchanged lines left out above the `hunk`-th hunk, or below the last one
/// when `hunk` is the number of hunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gap {
    Lines(usize),
    /// The diff does not tell how long the file is.
    Unknown,
}

pub fn gap(file: &FileDiff, hunk: usize) -> Option<Gap> {
    if !file.left_out {
        return None;
    }
    if hunk == file.hunks.len() {
        let lines = file.hunks.last()?.lines.iter().rev();
        let below = lines.take_while(|l| l.kind == LineKind::Context).count();
        // Fewer lines than usual: the file ends there.
        return (below >= AROUND).then_some(Gap::Unknown);
    }
    let above = match hunk.checked_sub(1) {
        Some(previous) => sides(&file.hunks[previous])?[1].end,
        None => 1,
    };
    let count = sides(&file.hunks[hunk])?[1].start.checked_sub(above)?;
    (count > 0).then_some(Gap::Lines(count))
}

/// Whether a line is one of those left out.
pub fn leaves_out(file: &FileDiff, number: usize, removed: bool) -> bool {
    let side = usize::from(!removed);
    let shown = |hunk| sides(hunk).is_some_and(|sides| sides[side].contains(&number));
    file.left_out && !file.hunks.iter().any(shown)
}

/// Put in the lines left out. `whole` has the lines of the new version, prepared
/// like those of the diff. Returns how many went above each hunk.
pub fn fill(file: &mut FileDiff, whole: Vec<DiffLine>) -> Result<Vec<usize>> {
    let mut hunks = Vec::new();
    let mut added = Vec::new();
    let mut starts = Vec::new();
    let [mut old, mut new] = [1, 1];
    let unchanged = |lines: &[DiffLine]| -> Vec<DiffLine> {
        let loaded = |line: &DiffLine| DiffLine {
            kind: LineKind::Context,
            loaded: true,
            ..line.clone()
        };
        lines.iter().map(loaded).collect()
    };
    for hunk in &file.hunks {
        let Some([old_side, new_side]) = sides(hunk) else {
            bail!("the diff has no line numbers");
        };
        let shown = hunk.lines.iter().filter(|l| l.kind != LineKind::Remove);
        let matches = whole
            .get(new_side.start - 1..new_side.end - 1)
            .is_some_and(|lines| {
                let lines = lines.iter().map(|line| &line.content);
                lines.eq(shown.map(|line| &line.content))
            });
        let above = new_side.start.checked_sub(new);
        // Never show lines that may belong to another version.
        let (true, Some(above)) = (matches, above.filter(|n| old + n == old_side.start)) else {
            bail!("the file does not match the diff; press r to reload");
        };
        let mut lines = unchanged(&whole[new - 1..new - 1 + above]);
        lines.extend(hunk.lines.iter().cloned());
        added.push(above);
        starts.push([old, new]);
        hunks.push(Hunk {
            header: hunk.header.clone(),
            lines,
        });
        (old, new) = (old_side.end, new_side.end);
    }
    if let Some(last) = hunks.last_mut() {
        last.lines.extend(unchanged(&whole[new - 1..]));
    }
    for (hunk, [old, new]) in hunks.iter_mut().zip(starts) {
        let what = hunk.header.splitn(3, "@@").nth(2).unwrap_or_default();
        let count = |absent| hunk.lines.iter().filter(|l| l.kind != absent).count();
        let (olds, news) = (count(LineKind::Add), count(LineKind::Remove));
        // As above: without lines, the number is that of the line before.
        let (old, new) = (old - usize::from(olds == 0), new - usize::from(news == 0));
        hunk.header = format!("@@ -{old},{olds} +{new},{news} @@{what}");
    }
    file.hunks = hunks;
    file.left_out = false;
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{build_model, whole_file};

    #[test]
    fn skipped_lines_are_noticed_on_either_side() {
        let skips = |hunks: &str| -> Vec<bool> {
            let start = if hunks.starts_with("@@@") {
                "diff --cc f\n"
            } else {
                ""
            };
            let model = build_model(&format!("{start}--- a/f\n+++ b/f\n{hunks}"));
            let file = &model.files[0];
            let hunks = 0..file.hunks.len();
            hunks.map(|hunk| skips_lines_above(file, hunk)).collect()
        };
        let change = "-a\n+b\n";
        let two = |first, second| skips(&format!("{first}\n{change}{second}\n{change}"));
        assert_eq!(two("@@ -1 +1 @@", "@@ -2 +2 @@"), [false, false]);
        assert_eq!(two("@@ -5 +5 @@", "@@ -9 +9 @@"), [true, true]);
        assert_eq!(two("@@ -1 +1 @@", "@@ -9 +2 @@"), [false, true]);
        assert_eq!(two("@@ -1 +1 @@", "@@ -2 +9 @@"), [false, true]);
        assert_eq!(two("@@ -9 +9 @@", "@@ -1 +1 @@"), [true, true]);
        // New and deleted files, which only have one side.
        assert_eq!(skips("@@ -0,0 +1 @@\n+a\n"), [false]);
        assert_eq!(skips("@@ -1 +0,0 @@\n-a\n"), [false]);
        // Merges, which have no single old side.
        assert_eq!(skips("@@@ -1 -1 +1 @@@\n--a\n++b\n"), [false]);
        assert_eq!(skips("@@@ -1 -1 +7 @@@\n--a\n++b\n"), [true]);
    }

    /// `n` lines, of which the diff changes 10 and removes the one after 20.
    fn case(n: usize) -> (DiffModel, String) {
        let text: String = (1..=n).map(|n| format!("line {n}\n")).collect();
        let diff = "\
diff --git a/a b/a
--- a/a
+++ b/a
@@ -7,7 +7,7 @@ fn main() {
 line 7
 line 8
 line 9
-old
+line 10
 line 11
 line 12
 line 13
@@ -18,7 +18,6 @@
 line 18
 line 19
 line 20
-gone
 line 21
 line 22
 line 23
";
        let mut model = build_model(diff);
        mark(&mut model);
        (model, text)
    }

    #[test]
    fn gaps_are_counted() {
        let (model, _) = case(40);
        let file = &model.files[0];
        let gaps: Vec<_> = (0..=2).map(|hunk| gap(file, hunk)).collect();
        assert_eq!(
            gaps,
            [Some(Gap::Lines(6)), Some(Gap::Lines(4)), Some(Gap::Unknown)]
        );
        assert!(leaves_out(file, 1, false) && leaves_out(file, 15, true));
        assert!(!leaves_out(file, 10, false) && !leaves_out(file, 24, true));
        assert!(leaves_out(file, 24, false));
    }

    #[test]
    fn loading_the_file_gives_the_diff_with_full_context() {
        for n in [23, 40] {
            let (mut model, text) = case(n);
            let file = &mut model.files[0];
            let mark = crate::comments::fingerprint(file);
            assert_eq!(fill(file, whole_file(&text)).unwrap(), [6, 4]);
            assert!((0..=2).all(|hunk| gap(file, hunk).is_none()));
            assert_eq!(file.hunks[0].header, "@@ -1,13 +1,13 @@ fn main() {");
            let new = file.hunks.iter().flat_map(|hunk| &hunk.lines);
            let new = new.filter(|line| line.kind != LineKind::Remove);
            let new: String = new.map(|line| format!("{}\n", line.content)).collect();
            assert_eq!(new, text);
            // Loading more of a file does not change what was reviewed.
            assert_eq!(crate::comments::fingerprint(file), mark);
        }
    }

    #[test]
    fn another_version_of_the_file_is_refused() {
        let (mut model, text) = case(40);
        let before = model.files[0].clone();
        for other in [text.replace("line 12", "line twelve"), "short\n".into()] {
            let error = fill(&mut model.files[0], whole_file(&other)).unwrap_err();
            assert!(error.to_string().contains("does not match"), "{error}");
            assert_eq!(model.files[0], before);
        }
    }

    #[test]
    fn a_hunk_that_only_removes_lines_has_its_place() {
        let mut model =
            build_model("diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -3,1 +2,0 @@\n-gone\n");
        mark(&mut model);
        let file = &mut model.files[0];
        assert_eq!(gap(file, 0), Some(Gap::Lines(2)));
        assert_eq!(fill(file, whole_file("1\n2\n3\n")).unwrap(), [2]);
        let kinds: Vec<_> = file.hunks[0].lines.iter().map(|l| l.kind.clone()).collect();
        use LineKind::{Context, Remove};
        assert_eq!(kinds, [Context, Context, Remove, Context]);
        assert_eq!(file.hunks[0].header, "@@ -1,4 +1,3 @@");
    }

    #[test]
    fn impossible_line_numbers_are_left_alone() {
        for header in ["-0,1 +0,1", "-1,1 +18446744073709551615,1", "-9,1 +9,1"] {
            let mut model = build_model(&format!(
                "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ {header} @@\n-a\n+b\n"
            ));
            mark(&mut model);
            assert!(fill(&mut model.files[0], whole_file("b\n")).is_err());
        }
    }
}
