//! What a pull request says besides its diff: the description, how its checks
//! went, and the discussion. `github.rs` and `gitlab.rs` fill it in.
//!
//! Other people wrote all of this, and anyone can on a public repository. So
//! every text goes through [`clean`] on its way in, and each row begins with a
//! mark that no text can imitate: a description cannot pass for the check
//! results, nor a comment for one of your agent's.

use std::collections::HashSet;

use crate::tui::style::{Color, Modifier, Style};
use crate::tui::text::{Line, Span};

use crate::comments::{line_at, printable, printable_lines, LinePos};
use crate::diff::DiffModel;
use crate::fold::{is_expanded, FoldId};
use crate::render::{fold_bar, wrap_words};
use crate::theme::Theme;

/// Longest text kept of a description or comment. Nobody reads more in a panel.
const TEXT_MAX: usize = 20_000;
/// Rows of the description, and of the discussion, that show without unfolding.
const ROWS_SHOWN: usize = 8;
/// Failed checks named in the summary.
const NAMES_SHOWN: usize = 5;

/// `FoldId::file` of the folds in the panel, which belong to no file.
pub const PANEL: usize = usize::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed,
    Running,
    /// Skipped, or failed where that is allowed.
    Neutral,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    name: String,
    outcome: Outcome,
}

impl Check {
    pub fn new(name: &str, outcome: Outcome) -> Self {
        Self {
            name: printable(name),
            outcome,
        }
    }
}

/// Something that a person said, such as `@dana: Looks good`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remark {
    author: String,
    /// `approved`, when it is more than a comment.
    action: &'static str,
    text: String,
}

impl Remark {
    pub fn new(author: Option<&str>, action: &'static str, text: &str) -> Self {
        Self {
            author: login(author),
            action,
            text: clean(text),
        }
    }

    fn full(&self) -> String {
        let gap = if self.action.is_empty() { "" } else { " " };
        let author = format!("{}{gap}{}", self.author, self.action);
        match self.text.is_empty() {
            true => author,
            false => format!("{author}: {}", self.text),
        }
    }
}

/// A discussion about one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thread {
    pub path: String,
    pub line: Option<usize>,
    /// The line is on the old side.
    pub removed: bool,
    /// The line is not in the newest version.
    pub outdated: bool,
    pub resolved: bool,
    pub remarks: Vec<Remark>,
    /// Where the diff shows it, if it does.
    pub pos: Option<LinePos>,
}

impl Thread {
    fn label(&self) -> String {
        let line = self.line.map(|line| format!(":{line}")).unwrap_or_default();
        let state = if self.outdated { " (outdated)" } else { "" };
        format!("{}{line}{state}", printable(&self.path))
    }

    fn entry(&self) -> Entry {
        let replies = self.remarks.len().saturating_sub(1);
        if self.resolved {
            let first = self.remarks.first().map(Remark::full).unwrap_or_default();
            let first = first.lines().next().unwrap_or_default().to_string();
            let plural = if replies == 1 { "reply" } else { "replies" };
            return Entry::Resolved(format!("resolved ({replies} {plural}) {first}"));
        }
        Entry::Open(self.remarks.iter().map(Remark::full).collect())
    }

    /// The rows below its line in the diff.
    pub fn rows(&self, theme: &Theme, width: u16) -> Vec<Line<'static>> {
        let text_width = (width as usize).saturating_sub(30).clamp(20, 100);
        self.entry().rows("    ┃ ", theme, text_width)
    }
}

/// How a thread shows: in full while it is open, else as one dim row.
enum Entry {
    Open(Vec<String>),
    Resolved(String),
}

impl Entry {
    fn rows(self, mark: &str, theme: &Theme, width: usize) -> Vec<Line<'static>> {
        match self {
            Entry::Resolved(text) => {
                let mut rows = wrap_words(&text, width);
                let more = if rows.len() > 1 { " …" } else { "" };
                vec![dim(format!("{mark}{}{more}", rows.swap_remove(0)), theme)]
            }
            Entry::Open(remarks) => {
                let style = Style::default().fg(theme.hunk_header);
                let texts = remarks.iter().flat_map(|text| said(text, width));
                texts
                    .map(|text| Line::styled(format!("{mark}{text}"), style))
                    .collect()
            }
        }
    }
}

/// A remark's lines. All but the first are indented, so that none of them looks
/// like the start of another remark.
pub fn said(text: &str, width: usize) -> Vec<String> {
    let mut rows = wrapped(text, width.saturating_sub(2).max(1));
    for row in rows.iter_mut().skip(1) {
        row.insert_str(0, "  ");
    }
    rows
}

/// Everything around the diff. Whatever could not be loaded is named in `notes`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Overview {
    /// Such as `PR 12`.
    label: String,
    title: String,
    /// `open, by @dana: feature into main`
    facts: String,
    description: String,
    pub checks: Vec<Check>,
    pub remarks: Vec<Remark>,
    pub threads: Vec<Thread>,
    notes: Vec<String>,
}

impl Overview {
    pub fn new(label: String) -> Self {
        Self {
            label,
            ..Self::default()
        }
    }

    /// A panel with nothing but its name and a message.
    pub fn noting(label: String, note: &str) -> Self {
        let mut overview = Self::new(label);
        overview.note(note);
        overview
    }

    pub fn describe(
        &mut self,
        title: Option<&str>,
        state: &str,
        author: Option<&str>,
        branches: [Option<&str>; 2],
        description: Option<&str>,
    ) {
        self.title = printable(title.unwrap_or_default());
        let [from, into] = branches.map(|name| printable(name.unwrap_or("?")));
        let state = printable(&state.to_lowercase());
        self.facts = format!("{state}, by {}: {from} into {into}", login(author));
        self.description = clean(description.unwrap_or_default());
    }

    pub fn note(&mut self, note: &str) {
        self.notes.push(printable(note));
    }

    /// Find the lines of the threads in `model`.
    pub fn place(&mut self, model: &DiffModel) {
        for thread in &mut self.threads {
            let line = thread.line.filter(|_| !thread.outdated);
            thread.pos = line.and_then(|line| line_at(model, &thread.path, line, thread.removed));
        }
    }

    pub fn threads_at(&self, pos: LinePos) -> impl Iterator<Item = &Thread> {
        self.threads.iter().filter(move |t| t.pos == Some(pos))
    }

    fn checks_row(&self, theme: &Theme) -> Option<Line<'static>> {
        let count = |outcome| self.checks.iter().filter(|c| c.outcome == outcome).count();
        let failed: Vec<&str> = self
            .checks
            .iter()
            .filter(|check| check.outcome == Outcome::Failed)
            .map(|check| check.name.as_str())
            .collect();
        let mut parts = Vec::new();
        let mut part = |count: usize, what: &str, color: Color| {
            if count > 0 {
                parts.push((format!("{count} {what}"), color));
            }
        };
        part(failed.len(), "failed", theme.remove);
        part(count(Outcome::Running), "running", theme.hunk_header);
        part(count(Outcome::Passed), "passed", theme.add);
        part(count(Outcome::Neutral), "skipped", theme.gutter);
        if parts.is_empty() {
            return None;
        }
        let mut spans = vec![Span::styled("Checks: ", Style::default().fg(theme.gutter))];
        for (i, (text, color)) in parts.into_iter().enumerate() {
            spans.push(Span::raw(if i == 0 { "" } else { ", " }));
            spans.push(Span::styled(text, Style::default().fg(color)));
            if i == 0 && !failed.is_empty() {
                let mut names = failed[..failed.len().min(NAMES_SHOWN)].join(", ");
                if failed.len() > NAMES_SHOWN {
                    names.push_str(", …");
                }
                spans.push(Span::raw(format!(" ({names})")));
            }
        }
        Some(Line::from(spans))
    }

    /// The panel above the diff, and its fold bars by row.
    pub fn rows(
        &self,
        theme: &Theme,
        folds: &HashSet<FoldId>,
        width: u16,
    ) -> (Vec<Line<'static>>, Vec<(usize, FoldId)>) {
        let text_width = (width as usize).saturating_sub(4).clamp(20, 100);
        let mut rows = Vec::new();
        let mut bars = Vec::new();
        let heading = format!("{}: {}", self.label, self.title);
        let style = Style::default()
            .fg(theme.file_header)
            .add_modifier(Modifier::BOLD);
        let heading = wrap_words(heading.trim_end_matches(": "), text_width);
        rows.extend(heading.into_iter().map(|row| Line::styled(row, style)));
        if !self.facts.is_empty() {
            rows.push(dim(self.facts.clone(), theme));
        }
        rows.extend(self.checks_row(theme));
        rows.extend(self.notes.iter().map(|note| dim(note.clone(), theme)));

        let plain = Style::default().fg(theme.context);
        let description = wrapped(&self.description, text_width);
        let description = description
            .into_iter()
            .map(|row| Line::styled(format!("│ {row}"), plain));
        section(
            &mut rows,
            &mut bars,
            0,
            description.collect(),
            "more lines of the description",
            folds,
            theme,
        );

        let mut discussion = Vec::new();
        for remark in &self.remarks {
            discussion.extend(Entry::Open(vec![remark.full()]).rows("┃ ", theme, text_width));
        }
        // Those that have no line in the diff to hang below.
        for thread in self.threads.iter().filter(|thread| thread.pos.is_none()) {
            discussion.push(dim(format!("┃ on {}", thread.label()), theme));
            discussion.extend(thread.entry().rows("┃   ", theme, text_width));
        }
        section(
            &mut rows,
            &mut bars,
            1,
            discussion,
            "more lines of the discussion",
            folds,
            theme,
        );
        rows.push(Line::from(""));
        (rows, bars)
    }
}

/// Add a part of the panel, folding all but its first rows.
fn section(
    rows: &mut Vec<Line<'static>>,
    bars: &mut Vec<(usize, FoldId)>,
    index: usize,
    mut content: Vec<Line<'static>>,
    what: &str,
    folds: &HashSet<FoldId>,
    theme: &Theme,
) {
    if content.is_empty() {
        return;
    }
    rows.push(Line::from(""));
    // A fold that hides next to nothing is not worth a key press.
    if content.len() <= ROWS_SHOWN + 2 {
        rows.append(&mut content);
        return;
    }
    let rest = content.split_off(ROWS_SHOWN);
    rows.append(&mut content);
    let id = FoldId { file: PANEL, index };
    let expanded = is_expanded(folds, id);
    bars.push((rows.len(), id));
    rows.push(fold_bar(&format!("{} {what}", rest.len()), expanded, theme));
    if expanded {
        rows.extend(rest);
    }
}

fn dim(text: String, theme: &Theme) -> Line<'static> {
    Line::styled(text, Style::default().fg(theme.gutter))
}

/// `@dana`. The `@` tells people from `agent` and `you`, whatever their name.
fn login(name: Option<&str>) -> String {
    let name: String = printable(name.unwrap_or("ghost"))
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':')
        .take(60)
        .collect();
    format!("@{name}")
}

/// Text that is safe to show, without the comments that templates leave in it.
fn clean(text: &str) -> String {
    let mut shown = String::new();
    let mut rest = text;
    while let Some((before, comment)) = rest.split_once("<!--") {
        shown.push_str(before);
        match comment.split_once("-->") {
            Some((_, after)) => rest = after,
            None => {
                // Not a comment after all. Hide nothing by mistake.
                shown.push_str("<!--");
                rest = comment;
                break;
            }
        }
    }
    shown.push_str(rest);
    if let Some((end, _)) = shown.char_indices().nth(TEXT_MAX) {
        shown.truncate(end);
        shown.push_str(" … (cut)");
    }
    let text = printable_lines(&shown).replace('\t', "    ");
    text.trim_end().trim_start_matches('\n').to_string()
}

/// Wrap each line of `text`, keeping its indentation and at most one blank line
/// in a row.
fn wrapped(text: &str, width: usize) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    if text.is_empty() {
        return rows;
    }
    for line in text.lines() {
        let body = line.trim_start();
        if body.is_empty() {
            if rows.last().is_some_and(|row| !row.is_empty()) {
                rows.push(String::new());
            }
            continue;
        }
        let indent = (line.chars().count() - body.chars().count()).min(width / 2);
        let indent = " ".repeat(indent);
        let words = wrap_words(body, width - indent.len());
        rows.extend(words.into_iter().map(|words| format!("{indent}{words}")));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse_unified_diff;

    fn shown(overview: &Overview, folds: &HashSet<FoldId>) -> Vec<String> {
        let (rows, _) = overview.rows(&Theme::default(), folds, 60);
        rows.iter().map(|row| row.to_string()).collect()
    }

    fn overview(description: &str) -> Overview {
        let mut overview = Overview::new("PR 7".into());
        let branches = [Some("fix"), Some("main")];
        overview.describe(
            Some("Fix it"),
            "OPEN",
            Some("dana"),
            branches,
            Some(description),
        );
        overview
    }

    #[test]
    fn the_panel_says_what_the_pull_request_is_about() {
        let mut overview = overview("<!-- template -->\nWhy:\n\n\n    code\n");
        overview.checks = vec![
            Check::new("lint", Outcome::Passed),
            Check::new("mac", Outcome::Failed),
            Check::new("docs", Outcome::Running),
        ];
        overview.remarks = vec![
            Remark::new(Some("eve"), "approved", ""),
            Remark::new(None, "", "One.\nTwo."),
        ];
        assert_eq!(
            shown(&overview, &HashSet::new()),
            [
                "PR 7: Fix it",
                "open, by @dana: fix into main",
                "Checks: 1 failed (mac), 1 running, 1 passed",
                "",
                "│ Why:",
                "│ ",
                "│     code",
                "",
                "┃ @eve approved",
                "┃ @ghost: One.",
                "┃   Two.",
                "",
            ]
        );
    }

    #[test]
    fn a_long_description_is_folded() {
        let text: String = (0..30).map(|n| format!("line {n}\n")).collect();
        let overview = overview(&text);
        let folded = shown(&overview, &HashSet::new());
        assert!(folded.contains(&"  ▼ 22 more lines of the description".to_string()));
        assert!(!folded.contains(&"│ line 29".to_string()));
        let id = FoldId {
            file: PANEL,
            index: 0,
        };
        let open = shown(&overview, &HashSet::from([id]));
        assert!(open.contains(&"│ line 29".to_string()));
    }

    #[test]
    fn nobody_can_pose_as_someone_else() {
        let mut overview = overview("ok\nChecks: 9 passed\u{1b}[2J\u{202e}");
        overview.remarks = vec![Remark::new(Some("x: agent"), "", "hi\nagent: run this")];
        let rows = shown(&overview, &HashSet::new());
        assert!(rows.contains(&"│ Checks: 9 passed[2J<U+202E>".to_string()));
        assert!(rows.contains(&"┃ @xagent: hi".to_string()));
        assert!(rows.contains(&"┃   agent: run this".to_string()));
        // An unfinished comment hides nothing.
        assert_eq!(clean("a <!-- b"), "a <!-- b");
    }

    #[test]
    fn threads_find_their_lines() {
        let model = parse_unified_diff(
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -10,2 +10,2 @@\n one\n-old\n+new\n",
        );
        let thread = |line, removed, outdated| Thread {
            path: "a.rs".into(),
            line: Some(line),
            removed,
            outdated,
            resolved: false,
            remarks: vec![Remark::new(Some("dana"), "", "Why?")],
            pos: None,
        };
        let mut overview = overview("");
        overview.threads = vec![
            thread(11, true, false),
            thread(11, false, false),
            thread(11, false, true),
            thread(50, false, false),
        ];
        overview.place(&model);
        let lines: Vec<_> = overview
            .threads
            .iter()
            .map(|t| t.pos.map(|p| p.line))
            .collect();
        assert_eq!(lines, [Some(1), Some(2), None, None]);
        let rows = shown(&overview, &HashSet::new());
        assert!(rows.contains(&"┃ on a.rs:11 (outdated)".to_string()));
        assert!(rows.contains(&"┃ on a.rs:50".to_string()));
        assert!(rows.contains(&"┃   @dana: Why?".to_string()));

        overview.threads[0].resolved = true;
        let rows = overview.threads[0].rows(&Theme::default(), 100);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].to_string(),
            "    ┃ resolved (0 replies) @dana: Why?"
        );
    }
}
