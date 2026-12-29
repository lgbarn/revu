//! Turns a [`DiffModel`] into renderable lines, in each of the layouts that
//! [`LayoutMode`] names.
//!
//! This is a pure function over the model, so the same output that the live UI
//! draws can be snapshot-tested against an in-memory buffer.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use crate::tui::style::{Color, Modifier, Style};
use crate::tui::text::{Line, Span};

use crate::comments::{Comment, Comments, LinePos};
use crate::diff::{
    contents_note, shown_path, DiffLine, DiffModel, FileDiff, FileKind, FileStatus, LineKind,
};
use crate::expand::{self, Gap};
use crate::fold::{compute_hunk_folds, file_fold_id, gap_id, is_expanded, is_generated, FoldId};
use crate::highlight::{Highlighter, Paint};
use crate::theme::Theme;

/// The layout the renderer emits. `Copy` so it lives cheaply on
/// [`RenderOptions`]. The app resolves `auto` to one of these per frame from the
/// terminal width; the renderer itself only ever sees a concrete choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutMode {
    /// Unified diff: one column, old/new interleaved (the original view).
    Stack,
    /// Side-by-side: old on the left, new on the right, aligned per row.
    Split,
    /// Top/bottom: per hunk, the old block stacked above the new block, each
    /// full width. Useful on narrow-but-tall terminals where split is cramped.
    Vertical,
}

/// Display toggles that change what [`render_layout`] emits. Wrapping is not one of
/// them: [`crate::cells`] fits the text to the window when it draws a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderOptions {
    /// Render a right-aligned line-number gutter. Stack shows BOTH old and new
    /// columns per line (context both, remove old-only, add new-only); split
    /// shows old on the left cell and new on the right. The left change-bar is
    /// drawn regardless of this toggle.
    pub line_numbers: bool,
    /// Emit the `@@ ... @@` hunk header lines.
    pub hunk_headers: bool,
    /// Collapse (omit) context lines, showing only added/removed lines.
    pub context_collapsed: bool,
    /// The layout. Default [`LayoutMode::Stack`].
    pub mode: LayoutMode,
}

impl Default for RenderOptions {
    fn default() -> Self {
        // Mirrors the config defaults: numbers + headers on, context expanded,
        // unified layout (the others are opt-in via `--mode`/the `m` key).
        Self {
            line_numbers: true,
            hunk_headers: true,
            context_collapsed: false,
            mode: LayoutMode::Stack,
        }
    }
}

/// The rendered diff plus the per-file line offsets that let the UI scroll the
/// main view to a chosen file. `file_starts[i]` is the index in `lines` of the
/// first rendered line of `model.files[i]` (its header row).
///
/// `fold_bars` maps the rendered ROW index of each fold bar (collapsed `▼` or
/// expanded `▲`) to its [`FoldId`], ascending by row, so the app can find the
/// fold nearest the viewport to toggle.
#[derive(Debug, Clone)]
pub struct RenderedDiff {
    pub lines: Vec<Line<'static>>,
    pub file_starts: Vec<usize>,
    /// Rendered ROW index where each hunk begins (its header row, or first body
    /// row when headers are off), ascending. Drives `{`/`}` prev/next-hunk jumps.
    /// A collapsed generated file contributes none (its hunks aren't emitted).
    pub hunk_starts: Vec<usize>,
    pub fold_bars: Vec<(usize, FoldId)>,
    /// Rendered ROW index -> `(file index, new-side line number)` for each
    /// content line that exists on the new side (context + adds). The app uses it
    /// for the blame gutter (stack layout only) and to open the editor at the
    /// line on screen (every layout).
    pub blame_keys: HashMap<usize, (usize, usize)>,
    /// The rows that show a diff line, ascending: where a comment can go.
    pub line_rows: Vec<LineRow>,
}

/// A rendered row that shows a diff line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineRow {
    pub row: usize,
    /// The line shown. In the split layout, the new-side one when both sides
    /// show a changed line.
    pub pos: LinePos,
    /// The removed line beside it, in the split layout only.
    pub removed: Option<LinePos>,
    /// The position of the character between the cells, in the split layout only.
    pub separator: Option<usize>,
}

impl LineRow {
    pub fn shows(&self, pos: LinePos) -> bool {
        self.pos == pos || self.removed == Some(pos)
    }
}

/// The position of the character between the cells of `row`, if it has two.
pub fn separator_at(line_rows: &[LineRow], row: usize) -> Option<usize> {
    let at = line_rows.binary_search_by_key(&row, |line| line.row).ok()?;
    line_rows[at].separator
}

/// One row of the file sidebar: a path with its add/remove line counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSummary {
    pub path: String,
    pub path_bytes: Vec<u8>,
    pub status: FileStatus,
    pub additions: usize,
    pub deletions: usize,
    pub reviewed: bool,
}

/// Per-file add/remove line counts for the sidebar. `additions` counts
/// [`LineKind::Add`] lines and `deletions` counts [`LineKind::Remove`] lines
/// across all hunks of each file. Pure over the model.
pub fn file_summaries(model: &DiffModel) -> Vec<FileSummary> {
    model
        .files
        .iter()
        .map(|file| {
            let mut additions = 0usize;
            let mut deletions = 0usize;
            for hunk in &file.hunks {
                for dl in &hunk.lines {
                    match dl.kind {
                        LineKind::Add => additions += 1,
                        LineKind::Remove => deletions += 1,
                        LineKind::Context => {}
                    }
                }
            }
            FileSummary {
                path: shown_path(&file.path),
                path_bytes: file.path_bytes.clone(),
                status: file.meta.status,
                additions,
                deletions,
                reviewed: file.reviewed,
            }
        })
        .collect()
}

/// Lay out the whole model in plain text, recording where each file, hunk, and
/// fold begins. Content is not syntax-colored: that is slow, so the app calls
/// [`highlight_file`] for just the files on screen.
///
/// `width` is the available content width in columns. Split and vertical size
/// their cells with it; stack only pads the add/remove row tint to it.
#[allow(clippy::too_many_arguments)]
pub fn render_layout(
    model: &DiffModel,
    highlighter: &Highlighter,
    theme: &Theme,
    opts: &RenderOptions,
    folds: &HashSet<FoldId>,
    comments: &Comments,
    width: u16,
) -> RenderedDiff {
    let mut rendered = layout_rows(model, highlighter, theme, opts, folds, width, Paint::Plain);
    rendered.insert_comments(comments, theme, width);
    // Comments on the change as a whole go above everything.
    let mut whole: Vec<Line<'static>> = comments
        .whole()
        .flat_map(|comment| thread_rows(comment, "", theme, width))
        .collect();
    if !whole.is_empty() {
        whole.push(Line::from(""));
        rendered.prepend(whole);
    }
    if let Some(overview) = &comments.overview {
        let (rows, bars) = overview.rows(theme, folds, width);
        rendered.prepend(rows);
        rendered.fold_bars.splice(0..0, bars);
    }
    rendered
}

/// The syntax-colored rows of one file. They replace that file's rows from
/// [`render_layout`] one for one, starting at its `file_starts` entry, provided
/// the other arguments are the same: coloring never changes text or row count.
#[allow(clippy::too_many_arguments)]
pub fn highlight_file(
    model: &DiffModel,
    file_idx: usize,
    highlighter: &Highlighter,
    theme: &Theme,
    opts: &RenderOptions,
    folds: &HashSet<FoldId>,
    comments: &Comments,
    width: u16,
) -> Vec<Line<'static>> {
    let only = file_idx..file_idx + 1;
    let mut rendered = file_rows(
        model,
        only,
        highlighter,
        theme,
        opts,
        folds,
        width,
        Paint::Syntax,
    );
    rendered.insert_comments(comments, theme, width);
    rendered.lines
}

/// The whole model with every file syntax-colored, as the tests inspect it.
#[cfg(test)]
pub fn render_diff(
    model: &DiffModel,
    highlighter: &Highlighter,
    theme: &Theme,
    opts: &RenderOptions,
    folds: &HashSet<FoldId>,
    width: u16,
) -> RenderedDiff {
    layout_rows(model, highlighter, theme, opts, folds, width, Paint::Syntax)
}

/// [`render_diff`] with every fold collapsed, lines only.
#[cfg(test)]
pub fn render_lines(
    model: &DiffModel,
    highlighter: &Highlighter,
    theme: &Theme,
    opts: &RenderOptions,
    width: u16,
) -> Vec<Line<'static>> {
    render_diff(model, highlighter, theme, opts, &HashSet::new(), width).lines
}

/// All rows of the view: the commit header (if any) and every file.
fn layout_rows(
    model: &DiffModel,
    highlighter: &Highlighter,
    theme: &Theme,
    opts: &RenderOptions,
    folds: &HashSet<FoldId>,
    width: u16,
    paint: Paint,
) -> RenderedDiff {
    let mut rendered = if model.files.is_empty() {
        RenderedDiff {
            lines: vec![Line::from("No changes to review.")],
            file_starts: Vec::new(),
            hunk_starts: Vec::new(),
            fold_bars: Vec::new(),
            blame_keys: HashMap::new(),
            line_rows: Vec::new(),
        }
    } else {
        let all = 0..model.files.len();
        file_rows(model, all, highlighter, theme, opts, folds, width, paint)
    };
    // The `git show` commit header (hash/author/date/message) renders above the
    // diff; prepending here covers all three layouts in one place.
    if !model.preamble.is_empty() {
        prepend_commit_header(&mut rendered, &model.preamble, theme);
    }
    let epilogue = model.epilogue.iter();
    rendered
        .lines
        .extend(epilogue.map(|raw| commit_text(raw, theme)));
    rendered
}

/// The rows of the files in `files`, in the layout `opts.mode` selects.
#[allow(clippy::too_many_arguments)]
fn file_rows(
    model: &DiffModel,
    files: Range<usize>,
    highlighter: &Highlighter,
    theme: &Theme,
    opts: &RenderOptions,
    folds: &HashSet<FoldId>,
    width: u16,
    paint: Paint,
) -> RenderedDiff {
    let rows = match opts.mode {
        LayoutMode::Stack => stack_rows,
        LayoutMode::Split => split_rows,
        LayoutMode::Vertical => vertical_rows,
    };
    rows(model, files, highlighter, theme, opts, folds, width, paint)
}

/// Prepend the commit/stash metadata header (the model preamble) above the
/// rendered diff and shift every row index — file starts, hunk starts, fold
/// bars, and blame keys — down by the header height so `{`/`}`/`Tab` navigation
/// and the blame gutter stay aligned with the rows they point at.
fn prepend_commit_header(rendered: &mut RenderedDiff, preamble: &[String], theme: &Theme) {
    let header: Vec<Line<'static>> = preamble
        .iter()
        .enumerate()
        .map(|(i, raw)| {
            // The first line ("commit <hash>") gets the file-header accent; the
            // author/date/message lines are dimmed with the gutter color.
            let color = if i == 0 {
                theme.file_header
            } else {
                theme.gutter
            };
            text_line(raw, color)
        })
        .collect();
    rendered.prepend(header);
}

impl RenderedDiff {
    /// Put rows above everything.
    fn prepend(&mut self, mut rows: Vec<Line<'static>>) {
        let shift = rows.len();
        rows.append(&mut self.lines);
        self.lines = rows;
        self.move_rows(|row| row + shift);
    }

    /// Renumber every row index after rows were inserted.
    fn move_rows(&mut self, moved: impl Fn(usize) -> usize) {
        for row in self.file_starts.iter_mut().chain(&mut self.hunk_starts) {
            *row = moved(*row);
        }
        for (row, _) in &mut self.fold_bars {
            *row = moved(*row);
        }
        for line in &mut self.line_rows {
            line.row = moved(line.row);
        }
        self.blame_keys = self
            .blame_keys
            .iter()
            .map(|(&row, &key)| (moved(row), key))
            .collect();
    }

    /// Show each comment below the row of its line. A comment on a line that is
    /// folded away stays hidden with it.
    fn insert_comments(&mut self, comments: &Comments, theme: &Theme, width: u16) {
        if comments.is_empty() {
            return;
        }
        let mut lines = std::mem::take(&mut self.lines).into_iter();
        let mut taken = 0;
        // `(row, rows inserted up to and including it)`, for renumbering.
        let mut inserted: Vec<(usize, usize)> = Vec::new();
        for line in &self.line_rows {
            let rows = comment_rows(comments, line, theme, width);
            if rows.is_empty() {
                continue;
            }
            self.lines.extend(lines.by_ref().take(line.row + 1 - taken));
            taken = line.row + 1;
            let before = inserted.last().map_or(0, |&(_, count)| count);
            inserted.push((line.row, before + rows.len()));
            self.lines.extend(rows);
        }
        self.lines.extend(lines);
        self.move_rows(|row| {
            let above = inserted.partition_point(|&(at, _)| at < row);
            row + above.checked_sub(1).map_or(0, |last| inserted[last].1)
        });
    }
}

/// The rows showing the comments on `line`, wrapped to stay readable and to fit
/// beside the blame gutter.
pub fn comment_rows(
    comments: &Comments,
    line: &LineRow,
    theme: &Theme,
    width: u16,
) -> Vec<Line<'static>> {
    let on_removed = line.removed.into_iter().flat_map(|pos| comments.at(pos));
    let on_removed = on_removed.map(|comment| ("on the removed line: ", comment));
    let on_line = comments.at(line.pos).map(|comment| ("", comment));
    let sides = line.removed.into_iter().chain([line.pos]);
    let others = sides.flat_map(|pos| comments.threads_at(pos));
    on_removed
        .chain(on_line)
        .flat_map(|(side, comment)| thread_rows(comment, side, theme, width))
        .chain(others.flat_map(|thread| thread.rows(theme, width)))
        .collect()
}

/// One comment with its replies. The agent's words have their own color.
fn thread_rows(comment: &Comment, side: &str, theme: &Theme, width: u16) -> Vec<Line<'static>> {
    const INDENT: &str = "    ┃ ";
    let text_width = (width as usize).saturating_sub(30).clamp(20, 100);
    let state = if comment.outdated { "outdated: " } else { "" };
    let author = if comment.from_agent { "agent: " } else { "" };
    let first = format!("{state}{side}{author}{}", comment.text);
    let mut texts = vec![(comment.from_agent, first)];
    for reply in &comment.replies {
        let author = if reply.from_agent { "agent" } else { "you" };
        texts.push((reply.from_agent, format!("{author}: {}", reply.text)));
    }
    let rows = texts.iter().flat_map(|(from_agent, text)| {
        let color = if *from_agent {
            theme.moved_add
        } else {
            theme.file_header
        };
        let style = Style::default().fg(color).add_modifier(Modifier::BOLD);
        wrap_words(text, text_width)
            .into_iter()
            .map(move |text| Line::styled(format!("{INDENT}{text}"), style))
    });
    rows.collect()
}

/// Break `text` into lines at most `width` columns wide, at spaces where it can.
pub fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    for word in text.split_whitespace() {
        let word_width = Span::raw(word).width();
        if used > 0 && used + 1 + word_width > width {
            lines.push(std::mem::take(&mut line));
            used = 0;
        }
        if used > 0 {
            line.push(' ');
            used += 1;
        }
        for grapheme in Span::raw(word).styled_graphemes(Style::default()) {
            let columns = Span::raw(grapheme.symbol).width();
            if used + columns > width {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            line.push_str(grapheme.symbol);
            used += columns;
        }
    }
    lines.push(line);
    lines
}

/// Width (in digit columns) of each numeric gutter column for the whole model:
/// the digit count of the largest old- or new-side line number reached across
/// every hunk, floored at 3 so single-digit diffs still get a steady gutter.
/// Computed once per render so every line shares one column width.
fn gutter_width(model: &DiffModel) -> usize {
    let mut max_line = 0usize;
    for file in &model.files {
        for hunk in &file.hunks {
            let mut old = parse_hunk_old_start(&hunk.header);
            let mut new = parse_hunk_new_start(&hunk.header);
            for dl in &hunk.lines {
                // A line's number is its counter's value before the increment;
                // the counter advances on the side(s) the line exists on.
                match dl.kind {
                    LineKind::Context => {
                        if let Some(o) = old {
                            max_line = max_line.max(o);
                            old = Some(o + 1);
                        }
                        if let Some(n) = new {
                            max_line = max_line.max(n);
                            new = Some(n + 1);
                        }
                    }
                    LineKind::Remove => {
                        if let Some(o) = old {
                            max_line = max_line.max(o);
                            old = Some(o + 1);
                        }
                    }
                    LineKind::Add => {
                        if let Some(n) = new {
                            max_line = max_line.max(n);
                            new = Some(n + 1);
                        }
                    }
                }
            }
        }
    }
    let digits = if max_line == 0 {
        1
    } else {
        max_line.ilog10() as usize + 1
    };
    digits.max(3)
}

/// Format one numeric gutter cell, right-aligned to `w`; `None` (the absent
/// side of an add/remove line, or an unparseable header) renders `w` spaces.
fn gutter_cell(n: Option<usize>, w: usize) -> String {
    match n {
        Some(v) => format!("{v:>w$}"),
        None => " ".repeat(w),
    }
}

/// The unified (stack) layout: a flat list of styled lines, old/new interleaved.
///
/// Each diff line is laid out left-to-right as
/// `[change-bar(1)][old#(W)] [new#(W)] [prefix(1)][content...][row-pad]`:
/// a 1-column change-indicator bar (vivid add/remove background, blank for
/// context), then — when `opts.line_numbers` is on — the dual old/new line-number
/// gutter (context shows both, remove old-only, add new-only), then the
/// `+`/`-`/space prefix and the syntax-highlighted content.
///
/// `width` is used only to right-pad added/removed rows with spaces so their
/// background tint spans the full row. Padding with spaces leaves the rendered
/// *symbols* identical to the terminal's own blank-cell fill; the tint is a pure
/// background-style change drawn on top. The change-bar keeps its vivid
/// `theme.add`/`theme.remove` background (its bg is set explicitly, so the
/// full-row tint in `apply_row_bg` skips it).
#[allow(clippy::too_many_arguments)]
fn stack_rows(
    model: &DiffModel,
    files: Range<usize>,
    highlighter: &Highlighter,
    theme: &Theme,
    opts: &RenderOptions,
    folds: &HashSet<FoldId>,
    width: u16,
    paint: Paint,
) -> RenderedDiff {
    // One column width for the whole render so every line's gutter aligns.
    let gw = gutter_width(model);

    let mut out: Vec<Line<'static>> = Vec::new();
    let mut file_starts: Vec<usize> = Vec::with_capacity(files.len());
    // Row where each hunk begins, ascending; drives `{`/`}` hunk navigation.
    let mut hunk_starts: Vec<usize> = Vec::new();
    // Row -> (file index, new-side line number) for the optional blame gutter.
    let mut blame_keys: HashMap<usize, (usize, usize)> = HashMap::new();
    let mut line_rows: Vec<LineRow> = Vec::new();
    // Row -> FoldId for every emitted fold bar, ascending by row (we append top
    // to bottom). The app uses this to find the fold nearest the viewport.
    let mut fold_bars: Vec<(usize, FoldId)> = Vec::new();
    for file_idx in files {
        let file = &model.files[file_idx];
        // Record the first rendered line index for this file before emitting it.
        file_starts.push(out.len());
        // Folds are numbered per file, sequentially across its hunks.
        let mut fold_index = 0usize;
        push_file_header(&mut out, file, theme);

        // A generated file (lockfile, minified bundle, codegen) collapses to a
        // single whole-file fold bar so its noise doesn't bury real changes. The
        // reserved fold id means the existing o/O/C controls expand it.
        let file_collapsed =
            file_collapse_bar(&mut out, &mut fold_bars, file, file_idx, folds, theme);

        // Resolve the file's syntax once; unknown extensions fall back to plain
        // text inside `syntax_for_path`.
        let syntax = highlighter.syntax_for_path(&file.path);

        for (hunk_idx, hunk) in file.hunks.iter().enumerate() {
            if file_collapsed {
                break;
            }
            // Record where this hunk starts (its header row, or first body row
            // when headers are off) for `{`/`}` navigation.
            hunk_starts.push(out.len());
            push_hunk_start(
                &mut out,
                &mut fold_bars,
                file,
                file_idx,
                hunk_idx,
                opts,
                theme,
            );
            let pos = |line| LinePos {
                file: file_idx,
                hunk: hunk_idx,
                line,
            };

            // Old- and new-side line counters, seeded from the hunk header.
            // `None` (an unparseable header) renders blank gutters for the whole
            // hunk. Old advances on context+remove, new on context+add.
            let mut old_line = parse_hunk_old_start(&hunk.header);
            let mut new_line = parse_hunk_new_start(&hunk.header);

            // Compute this hunk's folds and project them onto per-line arrays:
            // `bar_fold[i]` is the fold whose bar prints just before line `i`;
            // `hidden[i]` is true when line `i` is collapsed away by its fold.
            // `context_collapsed` (the all-context toggle) supersedes folds — with
            // every context line already hidden there is nothing to fold around.
            let n = hunk.lines.len();
            // `(FoldId, hidden-count)` of the fold whose bar prints before line i.
            let mut bar_fold: Vec<Option<(FoldId, usize)>> = vec![None; n];
            let mut hidden: Vec<bool> = vec![false; n];
            if !opts.context_collapsed {
                for f in compute_hunk_folds(&hunk.lines, file_idx, &mut fold_index) {
                    bar_fold[f.start] = Some((f.id, f.hidden()));
                    if !is_expanded(folds, f.id) {
                        hidden[f.start..f.end].fill(true);
                    }
                }
            }

            // ponytail: a fresh HighlightLines per hunk means highlight state
            // (open strings/comments spanning hunk boundaries) resets at each
            // `@@`. Acceptable for diff review — hunks are non-contiguous slices
            // of the file anyway. Whole-file state would need the full source.
            let mut hl = highlighter.painter(syntax, paint);

            for (i, dl) in hunk.lines.iter().enumerate() {
                // A fold bar prints just above its first line: `▼` collapsed (the
                // hidden lines follow it suppressed) or `▲` expanded (the lines
                // follow it visible, so re-collapsing has a target row).
                if let Some((id, count)) = bar_fold[i] {
                    let expanded = is_expanded(folds, id);
                    fold_bars.push((out.len(), id));
                    out.push(fold_bar_line(count, expanded, theme));
                }
                let (prefix, mut prefix_style) = match dl.kind {
                    LineKind::Add => ('+', Style::default().fg(theme.add)),
                    LineKind::Remove => ('-', Style::default().fg(theme.remove)),
                    LineKind::Context => (' ', Style::default().fg(theme.context)),
                };
                // Moved lines (git `--color-moved`) get the zebra hues — the
                // moved-in (+) side and moved-out (-) side each get their own
                // theme hue so they read as relocations, not genuine add/removes.
                if dl.moved {
                    prefix_style = match dl.kind {
                        LineKind::Add => Style::default().fg(theme.moved_add),
                        LineKind::Remove => Style::default().fg(theme.moved_remove),
                        LineKind::Context => prefix_style,
                    };
                }

                // Always feed the highlighter in order so its token state stays
                // correct even when a context line is collapsed (not rendered).
                let highlighted = hl.paint(&dl.content);

                // Suppress a line when the all-context toggle hides it OR when it
                // falls inside a collapsed fold's hidden range. Either way the
                // counters still advance below, so numbering jumps the hidden run.
                let collapsed =
                    (opts.context_collapsed && dl.kind == LineKind::Context) || hidden[i];
                if !collapsed {
                    let (row_bg, emph_bg) = row_tint(dl, theme);
                    let mut spans: Vec<Span<'static>> = Vec::new();
                    // Far-left change-indicator bar: a 1-col vivid block for
                    // add/remove, a plain space for context. Its bg is set
                    // explicitly so the full-row tint (apply_row_bg) skips it and
                    // it stays drawn even when line numbers are toggled off.
                    let bar_style = match dl.kind {
                        LineKind::Add => Style::default().bg(theme.add),
                        LineKind::Remove => Style::default().bg(theme.remove),
                        LineKind::Context => Style::default(),
                    };
                    spans.push(Span::styled(" ".to_string(), bar_style));
                    if opts.line_numbers {
                        // Dual gutter: context shows both numbers, remove the old
                        // number only, add the new number only.
                        let (old_disp, new_disp) = match dl.kind {
                            LineKind::Context => (old_line, new_line),
                            LineKind::Remove => (old_line, None),
                            LineKind::Add => (None, new_line),
                        };
                        let gutter = format!(
                            "{} {} ",
                            gutter_cell(old_disp, gw),
                            gutter_cell(new_disp, gw)
                        );
                        spans.push(Span::styled(gutter, Style::default().fg(theme.gutter)));
                    }
                    spans.push(Span::styled(prefix.to_string(), prefix_style));
                    append_content_spans(&mut spans, &highlighted, &dl.emphasis, emph_bg);
                    append_no_newline_marker(&mut spans, dl, theme);
                    // Added/removed rows get a full-row background tint: pad to the
                    // row width with spaces, then paint the tint behind every span
                    // that isn't already carrying the stronger emphasis background.
                    if let Some(bg) = row_bg {
                        pad_to_width(&mut spans, width as usize);
                        apply_row_bg(&mut spans, bg);
                    }
                    // Record the blame key for lines that exist on the new side
                    // (context + adds), keyed by this row, before the push.
                    if let Some(n) = new_line {
                        if dl.kind != LineKind::Remove {
                            blame_keys.insert(out.len(), (file_idx, n));
                        }
                    }
                    line_rows.push(LineRow {
                        row: out.len(),
                        pos: pos(i),
                        removed: None,
                        separator: None,
                    });
                    out.push(Line::from(spans));
                }

                // Advance the counters for the side(s) this line exists on, even
                // when a context line is collapsed (so numbering stays correct).
                match dl.kind {
                    LineKind::Context => {
                        old_line = old_line.map(|n| n + 1);
                        new_line = new_line.map(|n| n + 1);
                    }
                    LineKind::Remove => old_line = old_line.map(|n| n + 1),
                    LineKind::Add => new_line = new_line.map(|n| n + 1),
                }
            }
        }

        if !file_collapsed {
            let end = file.hunks.len();
            push_gap(&mut out, &mut fold_bars, file, file_idx, end, opts, theme);
        }
        out.push(Line::from(""));
    }
    RenderedDiff {
        lines: out,
        file_starts,
        hunk_starts,
        fold_bars,
        blame_keys,
        line_rows,
    }
}

/// What goes above a hunk: its `@@` header, if those are on, and the bar for lines
/// that were left out. Without either, a mark shows that lines are missing here, or
/// two distant changes would look like one.
fn push_hunk_start(
    out: &mut Vec<Line<'static>>,
    fold_bars: &mut Vec<(usize, FoldId)>,
    file: &FileDiff,
    file_idx: usize,
    hunk: usize,
    opts: &RenderOptions,
    theme: &Theme,
) {
    let before = out.len();
    if opts.hunk_headers {
        out.push(text_line(&file.hunks[hunk].header, theme.hunk_header));
    }
    push_gap(out, fold_bars, file, file_idx, hunk, opts, theme);
    if out.len() == before && expand::skips_lines_above(file, hunk) {
        out.push(secondary_line("  ⋮", theme));
    }
}

/// The bar for the lines that a pull request's diff leaves out above a hunk, or
/// below the last one.
fn push_gap(
    out: &mut Vec<Line<'static>>,
    fold_bars: &mut Vec<(usize, FoldId)>,
    file: &FileDiff,
    file_idx: usize,
    hunk: usize,
    opts: &RenderOptions,
    theme: &Theme,
) {
    let Some(gap) = expand::gap(file, hunk).filter(|_| !opts.context_collapsed) else {
        return;
    };
    fold_bars.push((out.len(), gap_id(file_idx, hunk)));
    out.push(match gap {
        Gap::Lines(count) => fold_bar_line(count, false, theme),
        Gap::Unknown => fold_bar("more unchanged lines", false, theme),
    });
}

/// One collapsible fold bar: `▼ N unchanged lines` when collapsed, `▲ N
/// unchanged lines` when expanded (the expanded header gives re-collapse a row
/// to target). Drawn dim in the gutter color so it reads as chrome, not content.
fn fold_bar_line(hidden: usize, expanded: bool, theme: &Theme) -> Line<'static> {
    fold_bar(&format!("{hidden} unchanged lines"), expanded, theme)
}

pub fn fold_bar(what: &str, expanded: bool, theme: &Theme) -> Line<'static> {
    let arrow = if expanded { '▲' } else { '▼' };
    secondary_line(format!("  {arrow} {what}"), theme)
}

/// A row that is not part of the diff, in the color of the gutter.
fn secondary_line(text: impl Into<String>, theme: &Theme) -> Line<'static> {
    let style = Style::default()
        .fg(theme.gutter)
        .add_modifier(Modifier::DIM);
    Line::from(Span::styled(text.into(), style))
}

/// Emit the generated-file collapse bar for `file` when it is generated,
/// recording its fold id in `fold_bars`. Returns true when the body should be
/// hidden (generated AND not expanded); false (a no-op) for ordinary files.
/// Shared by both layouts so generated files collapse the same way in each.
fn file_collapse_bar(
    out: &mut Vec<Line<'static>>,
    fold_bars: &mut Vec<(usize, FoldId)>,
    file: &FileDiff,
    file_idx: usize,
    folds: &HashSet<FoldId>,
    theme: &Theme,
) -> bool {
    let why = if file.reviewed {
        "reviewed"
    } else if is_generated(&file.path) {
        "generated"
    } else {
        return false;
    };
    let id = file_fold_id(file_idx);
    let hidden: usize = file.hunks.iter().map(|h| h.lines.len()).sum();
    fold_bars.push((out.len(), id));
    let expanded = is_expanded(folds, id);
    out.push(file_fold_bar_line(hidden, why, expanded, theme));
    !expanded
}

/// The whole-file fold bar for a generated file: collapsed (`▼`) hides the whole
/// diff body behind a one-line summary; expanded (`▲`) gives re-collapse a row to
/// target. Drawn like a normal fold bar so it reads as the same chrome.
fn file_fold_bar_line(hidden: usize, why: &str, expanded: bool, theme: &Theme) -> Line<'static> {
    fold_bar(&format!("{hidden} lines hidden ({why})"), expanded, theme)
}

/// Column separator between the old (left) and new (right) panes in split view.
const SEP: u16 = 1;

/// Width of each side's cell in the split layout, given the content width.
pub fn split_cell_width(width: u16) -> usize {
    (width.saturating_sub(SEP) / 2).max(1) as usize
}

/// The split (side-by-side) layout: per file a full-width header, then per hunk
/// the optional `@@` header and paired old/new rows. Context lines appear on
/// both sides; a change group (a run of removes then adds) emits
/// `max(removes, adds)` rows, blanking the shorter side. Each side is padded to
/// `col_w`, so that short lines tint the whole column.
///
/// `width` is the available content width. `col_w = (width - SEP) / 2`, clamped
/// to at least 1 for a pathologically narrow pane (the app uses `auto` to avoid
/// split below ~120 cols, so this clamp only bites when split is forced on a tiny
/// terminal).
#[allow(clippy::too_many_arguments)]
fn split_rows(
    model: &DiffModel,
    files: Range<usize>,
    highlighter: &Highlighter,
    theme: &Theme,
    opts: &RenderOptions,
    folds: &HashSet<FoldId>,
    width: u16,
    paint: Paint,
) -> RenderedDiff {
    let col_w = split_cell_width(width);
    let gw = gutter_width(model).max(4);

    let mut out: Vec<Line<'static>> = Vec::new();
    let mut file_starts: Vec<usize> = Vec::with_capacity(files.len());
    let mut hunk_starts: Vec<usize> = Vec::new();
    let mut blame_keys: HashMap<usize, (usize, usize)> = HashMap::new();
    let mut line_rows: Vec<LineRow> = Vec::new();
    let mut fold_bars: Vec<(usize, FoldId)> = Vec::new();
    for file_idx in files {
        let file = &model.files[file_idx];
        let mut fold_index = 0usize;
        // Same file_starts contract as stack: the header row index per file.
        file_starts.push(out.len());
        push_file_header(&mut out, file, theme);

        let file_collapsed =
            file_collapse_bar(&mut out, &mut fold_bars, file, file_idx, folds, theme);

        let syntax = highlighter.syntax_for_path(&file.path);

        for (hunk_idx, hunk) in file.hunks.iter().enumerate() {
            if file_collapsed {
                break;
            }
            hunk_starts.push(out.len());
            push_hunk_start(
                &mut out,
                &mut fold_bars,
                file,
                file_idx,
                hunk_idx,
                opts,
                theme,
            );
            let pos = |line| LinePos {
                file: file_idx,
                hunk: hunk_idx,
                line,
            };

            // Old- and new-side line counters, seeded from the header. Old
            // advances on context+removes, new on context+adds.
            let mut old_line = parse_hunk_old_start(&hunk.header);
            let mut new_line = parse_hunk_new_start(&hunk.header);

            // Pre-highlight every line of the hunk in order so syntect's token
            // state matches what stack would feed it; cells then reference the
            // precomputed spans regardless of which side they land on.
            let mut hl = highlighter.painter(syntax, paint);
            let highlighted: Vec<Vec<(Color, String)>> =
                hunk.lines.iter().map(|dl| hl.paint(&dl.content)).collect();

            let mut bar_fold: Vec<Option<(FoldId, usize)>> = vec![None; hunk.lines.len()];
            let mut hidden = vec![false; hunk.lines.len()];
            if !opts.context_collapsed {
                for fold in compute_hunk_folds(&hunk.lines, file_idx, &mut fold_index) {
                    bar_fold[fold.start] = Some((fold.id, fold.hidden()));
                    if !is_expanded(folds, fold.id) {
                        hidden[fold.start..fold.end].fill(true);
                    }
                }
            }

            let mut i = 0;
            while i < hunk.lines.len() {
                let dl = &hunk.lines[i];
                if let Some((id, count)) = bar_fold[i] {
                    fold_bars.push((out.len(), id));
                    out.push(fold_bar_line(count, is_expanded(folds, id), theme));
                }
                if hidden[i] {
                    old_line = old_line.map(|line| line + 1);
                    new_line = new_line.map(|line| line + 1);
                    i += 1;
                    continue;
                }
                if dl.kind == LineKind::Context {
                    if !opts.context_collapsed {
                        let left =
                            build_cell(dl, &highlighted[i], old_line, theme, opts, gw, col_w);
                        let right =
                            build_cell(dl, &highlighted[i], new_line, theme, opts, gw, col_w);
                        if let Some(n) = new_line {
                            blame_keys.insert(out.len(), (file_idx, n));
                        }
                        let (row, separator) = compose_row(left, right, theme);
                        line_rows.push(LineRow {
                            row: out.len(),
                            pos: pos(i),
                            removed: None,
                            separator: Some(separator),
                        });
                        out.push(row);
                    }
                    old_line = old_line.map(|n| n + 1);
                    new_line = new_line.map(|n| n + 1);
                    i += 1;
                    continue;
                }

                // A change group: a maximal run of removes followed by a
                // maximal run of adds (either run may be empty).
                let mut removes: Vec<usize> = Vec::new();
                while i < hunk.lines.len() && hunk.lines[i].kind == LineKind::Remove {
                    removes.push(i);
                    i += 1;
                }
                let mut adds: Vec<usize> = Vec::new();
                while i < hunk.lines.len() && hunk.lines[i].kind == LineKind::Add {
                    adds.push(i);
                    i += 1;
                }

                let rows = removes.len().max(adds.len());
                for r in 0..rows {
                    let left = match removes.get(r) {
                        Some(&idx) => {
                            let cell = build_cell(
                                &hunk.lines[idx],
                                &highlighted[idx],
                                old_line,
                                theme,
                                opts,
                                gw,
                                col_w,
                            );
                            old_line = old_line.map(|n| n + 1);
                            cell
                        }
                        None => blank_cell(col_w),
                    };
                    let right = match adds.get(r) {
                        Some(&idx) => {
                            let cell = build_cell(
                                &hunk.lines[idx],
                                &highlighted[idx],
                                new_line,
                                theme,
                                opts,
                                gw,
                                col_w,
                            );
                            if let Some(n) = new_line {
                                blame_keys.insert(out.len(), (file_idx, n));
                            }
                            new_line = new_line.map(|n| n + 1);
                            cell
                        }
                        None => blank_cell(col_w),
                    };
                    let (old, new) = (removes.get(r), adds.get(r));
                    let (row, separator) = compose_row(left, right, theme);
                    line_rows.push(LineRow {
                        row: out.len(),
                        pos: pos(*new.or(old).expect("a row shows at least one side")),
                        removed: new.and(old).map(|&line| pos(line)),
                        separator: Some(separator),
                    });
                    out.push(row);
                }
            }
        }

        if !file_collapsed {
            let end = file.hunks.len();
            push_gap(&mut out, &mut fold_bars, file, file_idx, end, opts, theme);
        }
        out.push(Line::from(""));
    }
    RenderedDiff {
        lines: out,
        file_starts,
        hunk_starts,
        fold_bars,
        blame_keys,
        line_rows,
    }
}

/// The vertical (top/bottom) layout: per hunk, the old block (context + removes)
/// stacked above the new block (context + adds), each rendered full width with a
/// dim rule between them. Reuses [`build_cell`] for the per-line rendering, so a
/// row looks exactly like one side of the split layout. Line numbers stay
/// correct because the old counter advances on context+remove and the new on
/// context+add — the same as the interleaved walk, just split into two passes.
#[allow(clippy::too_many_arguments)]
fn vertical_rows(
    model: &DiffModel,
    files: Range<usize>,
    highlighter: &Highlighter,
    theme: &Theme,
    opts: &RenderOptions,
    folds: &HashSet<FoldId>,
    width: u16,
    paint: Paint,
) -> RenderedDiff {
    let full_w = width.max(1) as usize;
    let gw = gutter_width(model).max(4);

    let mut out: Vec<Line<'static>> = Vec::new();
    let mut file_starts: Vec<usize> = Vec::with_capacity(files.len());
    let mut hunk_starts: Vec<usize> = Vec::new();
    let mut blame_keys: HashMap<usize, (usize, usize)> = HashMap::new();
    let mut line_rows: Vec<LineRow> = Vec::new();
    let mut fold_bars: Vec<(usize, FoldId)> = Vec::new();
    for file_idx in files {
        let file = &model.files[file_idx];
        let mut fold_index = 0usize;
        file_starts.push(out.len());
        push_file_header(&mut out, file, theme);

        let file_collapsed =
            file_collapse_bar(&mut out, &mut fold_bars, file, file_idx, folds, theme);

        let syntax = highlighter.syntax_for_path(&file.path);

        for (hunk_idx, hunk) in file.hunks.iter().enumerate() {
            if file_collapsed {
                break;
            }
            hunk_starts.push(out.len());
            push_hunk_start(
                &mut out,
                &mut fold_bars,
                file,
                file_idx,
                hunk_idx,
                opts,
                theme,
            );
            let pos = |line| LinePos {
                file: file_idx,
                hunk: hunk_idx,
                line,
            };

            let mut old_line = parse_hunk_old_start(&hunk.header);
            let mut new_line = parse_hunk_new_start(&hunk.header);

            // Pre-highlight in order so syntect's token state matches stack/split.
            let mut hl = highlighter.painter(syntax, paint);
            let highlighted: Vec<Vec<(Color, String)>> =
                hunk.lines.iter().map(|dl| hl.paint(&dl.content)).collect();

            let mut bar_fold: Vec<Option<(FoldId, usize)>> = vec![None; hunk.lines.len()];
            let mut hidden = vec![false; hunk.lines.len()];
            if !opts.context_collapsed {
                for fold in compute_hunk_folds(&hunk.lines, file_idx, &mut fold_index) {
                    bar_fold[fold.start] = Some((fold.id, fold.hidden()));
                    if !is_expanded(folds, fold.id) {
                        hidden[fold.start..fold.end].fill(true);
                    }
                }
            }

            // Old block: context + removes, numbered on the old side.
            let mut old_emitted = 0usize;
            for (i, dl) in hunk.lines.iter().enumerate() {
                if dl.kind == LineKind::Add {
                    continue;
                }
                if let Some((id, count)) = bar_fold[i] {
                    fold_bars.push((out.len(), id));
                    out.push(fold_bar_line(count, is_expanded(folds, id), theme));
                }
                if !(hidden[i] || opts.context_collapsed && dl.kind == LineKind::Context) {
                    let cell = build_cell(dl, &highlighted[i], old_line, theme, opts, gw, full_w);
                    // A context line repeats in the new block; comments go there.
                    if dl.kind == LineKind::Remove {
                        line_rows.push(LineRow {
                            row: out.len(),
                            pos: pos(i),
                            removed: None,
                            separator: None,
                        });
                    }
                    out.push(Line::from(cell));
                    old_emitted += 1;
                }
                old_line = old_line.map(|n| n + 1);
            }
            // Dim rule between the blocks — only when BOTH are non-empty, so a
            // pure-add or pure-delete hunk doesn't leave a rule floating against
            // an empty side.
            let new_nonempty = hunk.lines.iter().any(|dl| {
                dl.kind != LineKind::Remove
                    && !(opts.context_collapsed && dl.kind == LineKind::Context)
            });
            if old_emitted > 0 && new_nonempty {
                out.push(secondary_line("─".repeat(full_w), theme));
            }
            // New block: context + adds, numbered on the new side.
            for (i, dl) in hunk.lines.iter().enumerate() {
                if dl.kind == LineKind::Remove {
                    continue;
                }
                if let Some((id, count)) = bar_fold[i] {
                    fold_bars.push((out.len(), id));
                    out.push(fold_bar_line(count, is_expanded(folds, id), theme));
                }
                if !(hidden[i] || opts.context_collapsed && dl.kind == LineKind::Context) {
                    let cell = build_cell(dl, &highlighted[i], new_line, theme, opts, gw, full_w);
                    if let Some(n) = new_line {
                        blame_keys.insert(out.len(), (file_idx, n));
                    }
                    line_rows.push(LineRow {
                        row: out.len(),
                        pos: pos(i),
                        removed: None,
                        separator: None,
                    });
                    out.push(Line::from(cell));
                }
                new_line = new_line.map(|n| n + 1);
            }
        }

        if !file_collapsed {
            let end = file.hunks.len();
            push_gap(&mut out, &mut fold_bars, file, file_idx, end, opts, theme);
        }
        out.push(Line::from(""));
    }
    RenderedDiff {
        lines: out,
        file_starts,
        hunk_starts,
        fold_bars,
        blame_keys,
        line_rows,
    }
}

/// Build one split cell: optional line-number gutter, the `+`/`-`/space prefix
/// (add/remove/move-colored exactly as in stack), then the syntax-highlighted,
/// word-emphasized content, padded to `col_w`. Longer content stays whole, and
/// [`crate::cells`] fits it to the column when it draws the row.
fn build_cell(
    dl: &DiffLine,
    highlighted: &[(Color, String)],
    gutter: Option<usize>,
    theme: &Theme,
    opts: &RenderOptions,
    gutter_width: usize,
    col_w: usize,
) -> Vec<Span<'static>> {
    let (prefix, prefix_style) = prefix_for(dl, theme);
    let (row_bg, emph_bg) = row_tint(dl, theme);
    let mut spans: Vec<Span<'static>> = Vec::new();
    if opts.line_numbers {
        let g = match gutter {
            Some(n) => format!("{n:>gutter_width$} "),
            None => " ".repeat(gutter_width + 1),
        };
        spans.push(Span::styled(g, Style::default().fg(theme.gutter)));
    }
    spans.push(Span::styled(prefix.to_string(), prefix_style));
    append_content_spans(&mut spans, highlighted, &dl.emphasis, emph_bg);
    append_no_newline_marker(&mut spans, dl, theme);
    // With the padding, the tint reaches the edge of the column.
    pad_to_width(&mut spans, col_w);
    if let Some(bg) = row_bg {
        apply_row_bg(&mut spans, bg);
    }
    spans
}

/// The full-row background tint and the word-emphasis background for a diff
/// line. Added/removed lines get the theme's subtle add/remove row tint plus a
/// medium emphasis tint (`add_emph_bg`/`remove_emph_bg`) for the changed words —
/// clearly stronger than the row but well short of the vivid foreground, so
/// intra-line emphasis reads without a jarring bright box. Context lines get
/// neither. Moved lines (git `--color-moved`) are left untinted so their distinct
/// prefix hue keeps them from reading as a plain add/remove.
fn row_tint(dl: &DiffLine, theme: &Theme) -> (Option<Color>, Option<Color>) {
    if dl.moved {
        return (None, None);
    }
    match dl.kind {
        LineKind::Add => (Some(theme.add_bg), Some(theme.add_emph_bg)),
        LineKind::Remove => (Some(theme.remove_bg), Some(theme.remove_emph_bg)),
        LineKind::Context => (None, None),
    }
}

/// Append a trailing space run so `spans` reach `width` display columns (chars).
/// No-op when already at/over `width`. The pad is plain spaces, matching the
/// terminal's own blank-cell fill, so it never changes a snapshot's symbols.
fn pad_to_width(spans: &mut Vec<Span<'static>>, width: usize) {
    let used: usize = spans.iter().map(Span::width).sum();
    if used < width {
        spans.push(Span::raw(" ".repeat(width - used)));
    }
}

/// Paint `bg` behind every span that has no explicit background, leaving the
/// emphasized word ranges on their stronger hue. Pure style mutation — the
/// rendered text is untouched.
fn apply_row_bg(spans: &mut [Span<'static>], bg: Color) {
    for span in spans.iter_mut() {
        if span.style.bg.is_none() {
            span.style = span.style.bg(bg);
        }
    }
}

/// An empty `col_w`-wide cell (the blank side of a lopsided change group).
fn blank_cell(col_w: usize) -> Vec<Span<'static>> {
    vec![Span::raw(" ".repeat(col_w))]
}

/// The leading prefix char and its style for a diff line, matching stack: green
/// `+` / red `-` / gray space, with git `--color-moved` lines recolored to the
/// cyan/magenta zebra hues.
fn prefix_for(dl: &DiffLine, theme: &Theme) -> (char, Style) {
    let (prefix, mut style) = match dl.kind {
        LineKind::Add => ('+', Style::default().fg(theme.add)),
        LineKind::Remove => ('-', Style::default().fg(theme.remove)),
        LineKind::Context => (' ', Style::default().fg(theme.context)),
    };
    if dl.moved {
        style = match dl.kind {
            LineKind::Add => Style::default().fg(theme.moved_add),
            LineKind::Remove => Style::default().fg(theme.moved_remove),
            LineKind::Context => style,
        };
    }
    (prefix, style)
}

/// Append the syntax-highlighted content of a line to `spans`, with word-level
/// emphasis layered over the changed byte ranges. Only the style depends on either.
fn append_content_spans(
    spans: &mut Vec<Span<'static>>,
    highlighted: &[(Color, String)],
    emphasis: &[(usize, usize)],
    emph_bg: Option<Color>,
) {
    let code = spans.len();
    let mut byte_pos = 0usize;
    for (color, text) in highlighted {
        let len = text.len();
        push_content_spans(spans, text, byte_pos, *color, emphasis, emph_bg);
        byte_pos += len;
    }
    // Without the gutter, so indentation looks as it does in an editor.
    expand_tabs(&mut spans[code..]);
}

fn append_no_newline_marker(spans: &mut Vec<Span<'static>>, dl: &DiffLine, theme: &Theme) {
    if dl.no_newline {
        spans.push(Span::styled(
            " [no newline at end of file]",
            Style::default()
                .fg(theme.gutter)
                .add_modifier(Modifier::DIM),
        ));
    }
}

/// Put spaces where tabs are, up to the next tab stop. When a row is drawn, control
/// characters are left out, so a tab would vanish, and a change of indentation with it.
fn expand_tabs(spans: &mut [Span<'static>]) {
    const TAB_STOP: usize = 8;
    let mut column = 0;
    for span in spans {
        if !span.content.contains('\t') {
            column += span.width();
            continue;
        }
        let mut text = String::new();
        for (i, part) in span.content.split('\t').enumerate() {
            if i > 0 {
                let spaces = TAB_STOP - column % TAB_STOP;
                text.push_str(&" ".repeat(spaces));
                column += spaces;
            }
            text.push_str(part);
            column += Span::raw(part).width();
        }
        span.content = text.into();
    }
}

/// Compose a left cell, the column separator, and a right cell into one line. Also
/// returns the position of the separator, which the text alone does not tell.
fn compose_row(
    mut left: Vec<Span<'static>>,
    right: Vec<Span<'static>>,
    theme: &Theme,
) -> (Line<'static>, usize) {
    let separator = left.iter().map(|span| span.content.chars().count()).sum();
    left.push(Span::styled("│", Style::default().fg(theme.gutter)));
    left.extend(right);
    (Line::from(left), separator)
}

/// The index of the file whose rendered region contains scroll `offset`: the
/// last file whose start line is `<= offset`. This derives the active file from
/// the scroll position so plain scrolling moves through files. Returns 0 when
/// `file_starts` is empty or `offset` precedes the first file. `file_starts` is
/// ascending (as produced by [`render_layout`]), so a partition point locates the
/// boundary in O(log n).
pub fn file_at_offset(file_starts: &[usize], offset: usize) -> usize {
    match file_starts.partition_point(|&start| start <= offset) {
        0 => 0,
        n => n - 1,
    }
}

/// Parse the old-side start line from a unified hunk header `@@ -old,n +new,m @@`,
/// returning `old`. Mirrors [`parse_hunk_new_start`] for the left column's
/// gutter. Returns `None` if no `-<digits>` group is present.
///
/// `None` too for a combined (merge) hunk: it has one old side per parent, and
/// a single old number would be wrong for at least one of them.
pub fn parse_hunk_old_start(header: &str) -> Option<usize> {
    if header.starts_with("@@@") {
        return None;
    }
    // The first `-` in a hunk header precedes the old-side range; take the
    // leading digit run after it.
    let after_minus = header.split('-').nth(1)?;
    let digits: String = after_minus
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// Parse the new-side start line from a unified hunk header
/// `@@ -old,n +new,m @@`, returning `new`. Returns `None` if no `+<digits>`
/// group is present. The optional trailing `,m` count and any text after the
/// closing `@@` are ignored.
pub fn parse_hunk_new_start(header: &str) -> Option<usize> {
    // The first `+` in a hunk header always precedes the new-side range; take
    // the leading digit run after it.
    let after_plus = header.split('+').nth(1)?;
    let digits: String = after_plus
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// Append a syntax-highlighted content token (`text`, a slice of the line
/// content starting at byte `start`) to `spans`, underlining the sub-segments
/// that fall inside an `emphasis` byte range while keeping the syntax `color`.
///
/// The token is split only at emphasis boundaries, which sit on char boundaries
/// (word-diff ranges and syntect tokens both respect UTF-8), so slicing is safe
/// and the visible text is byte-for-byte unchanged — emphasis is style-only.
///
/// `emph_bg` is the medium emphasis tint painted behind emphasized ranges so the
/// changed words read distinctly against the subtle row tint (`None` leaves the
/// segment un-emphasized, e.g. for moved lines).
fn push_content_spans(
    spans: &mut Vec<Span<'static>>,
    text: &str,
    start: usize,
    color: Color,
    emphasis: &[(usize, usize)],
    emph_bg: Option<Color>,
) {
    if text.is_empty() {
        return;
    }
    let base = Style::default().fg(color);
    if emphasis.is_empty() {
        spans.push(Span::styled(text.to_string(), base));
        return;
    }
    // Walk the token's chars, flushing a span whenever the emphasized state
    // flips so each emitted span is uniformly emphasized or not.
    let mut seg_start = 0usize;
    let mut cur = byte_emphasized(start, emphasis);
    for (rel, _) in text.char_indices() {
        if rel == 0 {
            continue;
        }
        let here = byte_emphasized(start + rel, emphasis);
        if here != cur {
            spans.push(styled_segment(&text[seg_start..rel], base, cur, emph_bg));
            seg_start = rel;
            cur = here;
        }
    }
    spans.push(styled_segment(&text[seg_start..], base, cur, emph_bg));
}

/// Whether byte position `pos` lies inside any emphasis range.
fn byte_emphasized(pos: usize, emphasis: &[(usize, usize)]) -> bool {
    emphasis.iter().any(|&(s, e)| pos >= s && pos < e)
}

/// A content sub-span with the base syntax style; when emphasized it is painted
/// on the medium emphasis tint (`emph_bg`) so the changed words read distinctly
/// against the subtle row tint. No underline — the tint alone carries emphasis,
/// avoiding the jarring box-plus-underline double-treatment.
fn styled_segment(
    text: &str,
    base: Style,
    emphasized: bool,
    emph_bg: Option<Color>,
) -> Span<'static> {
    let style = match (emphasized, emph_bg) {
        (true, Some(bg)) => base.bg(bg),
        _ => base,
    };
    Span::styled(text.to_string(), style)
}

/// A line of a commit's metadata or message, or any other text that is not a diff.
fn commit_text(raw: &str, theme: &Theme) -> Line<'static> {
    let color = if raw.starts_with("commit ") {
        theme.file_header
    } else {
        theme.gutter
    };
    text_line(raw, color)
}

/// A row for text of the diff that is not code.
fn text_line(text: &str, color: Color) -> Line<'static> {
    let mut line = Line::styled(text.to_string(), Style::default().fg(color));
    expand_tabs(&mut line.spans);
    line
}

/// Emit a file's header line (and a marker line for binary files). Shared by the
/// stack and split layouts so the header format has one source of truth.
fn push_file_header(out: &mut Vec<Line<'static>>, file: &FileDiff, theme: &Theme) {
    let preamble = file.preamble.iter();
    out.extend(preamble.map(|raw| commit_text(raw, theme)));
    let title = match &file.meta.old_path {
        Some(old) => format!("── {} → {} ", shown_path(old), shown_path(&file.path)),
        None => format!("── {} ", shown_path(&file.path)),
    };
    let mut header = vec![Span::styled(
        title,
        Style::default()
            .fg(theme.file_header)
            .add_modifier(Modifier::BOLD),
    )];
    if let Some(note) = file_note(file) {
        header.push(Span::styled(note, Style::default().fg(theme.gutter)));
    }
    out.push(Line::from(header));
    if let Some(note) = contents_note(file) {
        // Git's word is what the reader expects of an image, and news elsewhere.
        let color = if note.starts_with("(WARNING") {
            theme.remove
        } else {
            theme.gutter
        };
        let style = Style::default().fg(color);
        out.push(Line::styled(format!("  {note}"), style));
    }
}

/// What happened to the file as a whole, e.g. `(renamed, mode 100644 → 100755)`.
/// `None` for an ordinary edit.
fn file_note(file: &FileDiff) -> Option<String> {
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

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::diff::parse_unified_diff;
    use crate::tui::backend::TestBackend;
    use crate::tui::widgets::Paragraph;
    use crate::tui::Terminal;

    const SAMPLE: &str = "\
diff --git a/src/main.rs b/src/main.rs
index e69de29..4b825dc 100644
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,4 @@
 fn main() {
-    println!(\"old\");
+    println!(\"new\");
+    // added line
 }
";

    #[test]
    fn changed_rows_get_full_width_background_tint() {
        let model = parse_unified_diff(SAMPLE);
        let highlighter = Highlighter::new();
        let theme = Theme::default();
        let width: u16 = 50;
        let lines = render_lines(
            &model,
            &highlighter,
            &theme,
            &RenderOptions::default(),
            width,
        );

        // Char width of a line's visible text (what the user sees / a snapshot
        // captures). Used to confirm the tint pad reaches the row width.
        let char_width = |l: &Line<'static>| -> usize {
            l.spans.iter().map(|s| s.content.chars().count()).sum()
        };
        // Whether EVERY span of a line carries a background (the tint covers the
        // whole row, including gutter, prefix, content, and the trailing pad).
        let fully_backed = |l: &Line<'static>| l.spans.iter().all(|s| s.style.bg.is_some());

        let added = lines
            .iter()
            .find(|l| l.to_string().contains("// added line"))
            .expect("added line present");
        assert!(
            added.spans.iter().any(|s| s.style.bg == Some(theme.add_bg)),
            "added row should carry the add_bg tint"
        );
        assert!(fully_backed(added), "add tint must span the full row");
        assert_eq!(char_width(added), width as usize, "add row padded to width");

        let removed = lines
            .iter()
            .find(|l| l.to_string().contains(r#"println!("old")"#))
            .expect("removed line present");
        assert!(
            removed
                .spans
                .iter()
                .any(|s| s.style.bg == Some(theme.remove_bg)),
            "removed row should carry the remove_bg tint"
        );
        assert!(fully_backed(removed), "remove tint must span the full row");

        // Context rows keep the default background (no tint, no forced pad span).
        let context = lines
            .iter()
            .find(|l| l.to_string().contains("fn main()"))
            .expect("context line present");
        assert!(
            context.spans.iter().all(|s| s.style.bg.is_none()),
            "context row must not be tinted"
        );
    }

    #[test]
    fn renders_diff_to_buffer() {
        let model = parse_unified_diff(SAMPLE);
        let highlighter = Highlighter::new();
        let lines = render_lines(
            &model,
            &highlighter,
            &Theme::default(),
            &RenderOptions::default(),
            50,
        );

        let backend = TestBackend::new(50, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| f.render_widget(Paragraph::new(lines.clone()), f.area()))
            .unwrap();

        insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn word_emphasis_is_style_only_text_unchanged() {
        use crate::worddiff::compute_word_emphasis;

        // A diff with a genuinely modified line so word emphasis is non-empty.
        let text = "\
diff --git a/x.txt b/x.txt
--- a/x.txt
+++ b/x.txt
@@ -1,1 +1,1 @@
-the quick brown fox
+the quick red fox
";
        let highlighter = Highlighter::new();
        let opts = RenderOptions::default();

        let plain = parse_unified_diff(text);
        let mut emphasized = parse_unified_diff(text);
        compute_word_emphasis(&mut emphasized);

        // Emphasis must actually be present (otherwise this test is vacuous).
        let has_emphasis = emphasized.files[0].hunks[0]
            .lines
            .iter()
            .any(|l| !l.emphasis.is_empty());
        assert!(has_emphasis, "fixture produced no emphasis");

        let render_text = |m: &DiffModel| -> Vec<String> {
            render_lines(m, &highlighter, &Theme::default(), &opts, 80)
                .iter()
                .map(|l| l.to_string())
                .collect()
        };
        // The visible text is byte-for-byte identical with or without emphasis.
        assert_eq!(render_text(&plain), render_text(&emphasized));
    }

    #[test]
    fn empty_model_shows_placeholder() {
        let highlighter = Highlighter::new();
        let lines = render_lines(
            &DiffModel::default(),
            &highlighter,
            &Theme::default(),
            &RenderOptions::default(),
            80,
        );
        assert_eq!(lines.len(), 1);
    }

    #[test]
    fn hunk_headers_off_omits_at_at_lines() {
        let model = parse_unified_diff(SAMPLE);
        let highlighter = Highlighter::new();
        let opts = RenderOptions {
            hunk_headers: false,
            ..RenderOptions::default()
        };
        let lines = render_lines(&model, &highlighter, &Theme::default(), &opts, 80);
        let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        assert!(
            !text.iter().any(|l| l.starts_with("@@")),
            "hunk header leaked: {text:?}"
        );
    }

    #[test]
    fn left_out_lines_show_without_hunk_headers() {
        let hunk = |line| format!("@@ -{line} +{line} @@\n-old {line}\n+new {line}\n");
        let hunks = [1, 2, 90].map(hunk).concat();
        let mut model = parse_unified_diff(&format!("--- a/f\n+++ b/f\n{hunks}"));
        let rows = |model: &DiffModel, mode| {
            let opts = RenderOptions {
                hunk_headers: false,
                line_numbers: false,
                mode,
                ..RenderOptions::default()
            };
            let lines = render_lines(model, &Highlighter::new(), &Theme::default(), &opts, 60);
            let first = |line: &Line| {
                line.to_string()
                    .split('│')
                    .next()
                    .unwrap()
                    .trim()
                    .to_string()
            };
            lines.iter().map(first).collect::<Vec<_>>()
        };
        for mode in [LayoutMode::Stack, LayoutMode::Split, LayoutMode::Vertical] {
            let rows = rows(&model, mode);
            let marks: Vec<usize> = (0..rows.len()).filter(|&row| rows[row] == "⋮").collect();
            assert_eq!(marks.len(), 1, "{rows:?}");
            assert_eq!(rows[marks[0] + 1], "-old 90", "{rows:?}");
        }

        // In a pull request, the bar that opens the lines says it already.
        expand::mark(&mut model);
        let rows = rows(&model, LayoutMode::Stack);
        assert!(
            rows.contains(&"▼ 87 unchanged lines".to_string()),
            "{rows:?}"
        );
        assert!(!rows.contains(&"⋮".to_string()), "{rows:?}");
    }

    #[test]
    fn context_collapsed_drops_context_lines() {
        let model = parse_unified_diff(SAMPLE);
        let highlighter = Highlighter::new();
        let opts = RenderOptions {
            line_numbers: false,
            context_collapsed: true,
            ..RenderOptions::default()
        };
        let lines = render_lines(&model, &highlighter, &Theme::default(), &opts, 80);
        let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        // The context rows " fn main() {" and " }" must be gone; add/remove stay.
        assert!(
            !text.iter().any(|l| l.contains("fn main")),
            "context line not collapsed: {text:?}"
        );
        assert!(
            text.iter().any(|l| l.contains("old")),
            "removed line missing"
        );
        assert!(text.iter().any(|l| l.contains("new")), "added line missing");
    }

    #[test]
    fn no_newline_marker_renders_without_extra_source_row() {
        let model = parse_unified_diff(
            "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n\\ No newline at end of file\n+new\n",
        );
        let highlighter = Highlighter::new();
        for mode in [LayoutMode::Stack, LayoutMode::Split, LayoutMode::Vertical] {
            let opts = RenderOptions {
                mode,
                ..RenderOptions::default()
            };
            let rendered = render_diff(
                &model,
                &highlighter,
                &Theme::default(),
                &opts,
                &HashSet::new(),
                120,
            );
            let text = rendered
                .lines
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(
                text.matches("[no newline at end of file]").count(),
                1,
                "mode {mode:?}: {text}"
            );
        }
    }

    #[test]
    fn later_commit_preamble_renders_before_its_file() {
        let model = parse_unified_diff(
            "commit one\n\ndiff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-a\n+b\ncommit two\nAuthor: Two\n\ndiff --git a/b b/b\n--- a/b\n+++ b/b\n@@ -1 +1 @@\n-c\n+d\n",
        );
        let rendered = render_diff(
            &model,
            &Highlighter::new(),
            &Theme::default(),
            &RenderOptions::default(),
            &HashSet::new(),
            80,
        );
        let commit_row = rendered
            .lines
            .iter()
            .position(|line| line.to_string() == "commit two")
            .expect("second commit metadata");
        assert_eq!(rendered.file_starts[1], commit_row);
        assert!(rendered.lines[commit_row + 2].to_string().contains("b"));
    }

    #[test]
    fn line_numbers_gutter_uses_new_side_numbering() {
        let model = parse_unified_diff(SAMPLE);
        let highlighter = Highlighter::new();
        let lines = render_lines(
            &model,
            &highlighter,
            &Theme::default(),
            &RenderOptions::default(),
            80,
        );
        let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        // Context "fn main" is new line 1; the added "new" line is new line 2.
        assert!(
            text.iter()
                .any(|l| l.contains("   1 ") && l.contains("fn main")),
            "expected line 1 gutter on context: {text:?}"
        );
        assert!(
            text.iter()
                .any(|l| l.contains("   2 ") && l.contains("new")),
            "expected line 2 gutter on added line: {text:?}"
        );
    }

    #[test]
    fn stack_dual_gutter_and_change_bar() {
        let model = parse_unified_diff(SAMPLE);
        let highlighter = Highlighter::new();
        let theme = Theme::default();
        let rendered = render_diff(
            &model,
            &highlighter,
            &theme,
            &RenderOptions::default(),
            &HashSet::new(),
            80,
        );

        let find = |needle: &str| -> Line<'static> {
            rendered
                .lines
                .iter()
                .find(|l| l.to_string().contains(needle))
                .unwrap_or_else(|| panic!("no row with {needle:?}"))
                .clone()
        };

        // Every diff row leads with a 1-column change-bar span; on add/remove it
        // carries a vivid background, on context it is a plain unbacked space.
        let bar = |l: &Line<'static>| l.spans.first().expect("a leading bar span").clone();

        // Context line: bar is a plain space, gutter shows BOTH old and new (1, 1).
        let context = find("fn main()");
        let cbar = bar(&context);
        assert_eq!(cbar.content.as_ref(), " ", "context bar is one column");
        assert!(cbar.style.bg.is_none(), "context bar carries no background");
        let ctx_text = context.to_string();
        // gutter width is 3 here, so "  1   1 " precedes the prefix+content.
        assert!(
            ctx_text.contains("  1   1 "),
            "context should show both line numbers: {ctx_text:?}"
        );

        // Removed line: bar uses the vivid remove color; gutter shows the old
        // number and a BLANK new column.
        let removed = find(r#"println!("old")"#);
        assert_eq!(
            bar(&removed).style.bg,
            Some(theme.remove),
            "remove bar should use the vivid remove background"
        );
        // old = 2, new blank: "  2     -" (3-wide old, space, 3 blanks, space).
        assert!(
            removed.to_string().contains("  2     -"),
            "removed row should show old# only, blank new#: {:?}",
            removed.to_string()
        );

        // Added line: bar uses the vivid add color; gutter shows a BLANK old
        // column and the new number.
        let added = find("// added line");
        assert_eq!(
            bar(&added).style.bg,
            Some(theme.add),
            "add bar should use the vivid add background"
        );
        // old blank, new = 3: "      3 +" (3 blanks, space, "  3", space).
        assert!(
            added.to_string().contains("      3 +"),
            "added row should show new# only, blank old#: {:?}",
            added.to_string()
        );
    }

    #[test]
    fn stack_change_bar_kept_when_line_numbers_off() {
        let model = parse_unified_diff(SAMPLE);
        let highlighter = Highlighter::new();
        let theme = Theme::default();
        let opts = RenderOptions {
            line_numbers: false,
            ..RenderOptions::default()
        };
        let rendered = render_diff(&model, &highlighter, &theme, &opts, &HashSet::new(), 80);

        let added = rendered
            .lines
            .iter()
            .find(|l| l.to_string().contains("// added line"))
            .expect("added line present");
        // First span is still the 1-col change-bar (vivid add bg)...
        assert_eq!(added.spans[0].content.as_ref(), " ");
        assert_eq!(added.spans[0].style.bg, Some(theme.add));
        // ...and with numbers off, the prefix follows immediately (no digits).
        assert!(
            added.to_string().starts_with(" +"),
            "numbers-off row is bar + prefix: {:?}",
            added.to_string()
        );
    }

    const TWO_FILE: &str = "\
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

    #[test]
    fn file_summaries_counts_adds_and_removes_per_file() {
        let model = parse_unified_diff(TWO_FILE);
        let summaries = file_summaries(&model);
        assert_eq!(summaries.len(), 2);
        // a.txt: one Remove (old), two Add (new, added).
        assert_eq!(summaries[0].path, "a.txt");
        assert_eq!(summaries[0].additions, 2);
        assert_eq!(summaries[0].deletions, 1);
        // b.txt: one Remove (removed), one Add (inserted).
        assert_eq!(summaries[1].path, "b.txt");
        assert_eq!(summaries[1].additions, 1);
        assert_eq!(summaries[1].deletions, 1);
    }

    #[test]
    fn file_summaries_empty_model_is_empty() {
        assert!(file_summaries(&DiffModel::default()).is_empty());
    }

    #[test]
    fn render_diff_file_starts_point_at_each_file_header() {
        let model = parse_unified_diff(TWO_FILE);
        let highlighter = Highlighter::new();
        let rendered = render_diff(
            &model,
            &highlighter,
            &Theme::default(),
            &RenderOptions::default(),
            &HashSet::new(),
            80,
        );

        // One entry per file, strictly ascending.
        assert_eq!(rendered.file_starts.len(), 2);
        assert!(rendered.file_starts[0] < rendered.file_starts[1]);
        assert_eq!(rendered.file_starts[0], 0);

        // Each recorded start is that file's header line.
        let first = rendered.lines[rendered.file_starts[0]].to_string();
        assert!(first.contains("a.txt"), "first header was {first:?}");
        let second = rendered.lines[rendered.file_starts[1]].to_string();
        assert!(second.contains("b.txt"), "second header was {second:?}");
    }

    #[test]
    fn commit_header_renders_above_diff_and_shifts_starts() {
        let mut model = parse_unified_diff(TWO_FILE);
        model.preamble = vec![
            "commit deadbeef".to_string(),
            "Author: A B <a@b.com>".to_string(),
        ];
        let highlighter = Highlighter::new();
        let rendered = render_diff(
            &model,
            &highlighter,
            &Theme::default(),
            &RenderOptions::default(),
            &HashSet::new(),
            80,
        );
        // Header is the first two rows; the first file now starts below it.
        assert!(rendered.lines[0].to_string().contains("commit deadbeef"));
        assert!(rendered.lines[1].to_string().contains("Author:"));
        assert_eq!(rendered.file_starts[0], 2);
        assert!(rendered.lines[rendered.file_starts[0]]
            .to_string()
            .contains("a.txt"));
    }

    #[test]
    fn render_lines_matches_render_diff_lines() {
        let model = parse_unified_diff(TWO_FILE);
        let highlighter = Highlighter::new();
        let opts = RenderOptions::default();
        let plain = render_lines(&model, &highlighter, &Theme::default(), &opts, 80);
        let rendered = render_diff(
            &model,
            &highlighter,
            &Theme::default(),
            &opts,
            &HashSet::new(),
            80,
        );
        assert_eq!(plain.len(), rendered.lines.len());
    }

    #[test]
    fn parse_hunk_new_start_handles_normal_and_edge_headers() {
        assert_eq!(parse_hunk_new_start("@@ -1,2 +1,3 @@"), Some(1));
        assert_eq!(parse_hunk_new_start("@@ -10 +10,2 @@"), Some(10));
        assert_eq!(parse_hunk_new_start("@@ -1 +1 @@"), Some(1));
        // Trailing section heading after the closing `@@` is ignored.
        assert_eq!(
            parse_hunk_new_start("@@ -5,3 +42,6 @@ fn foo(a + b)"),
            Some(42)
        );
        // No `+` group at all.
        assert_eq!(parse_hunk_new_start("not a hunk header"), None);
        assert_eq!(parse_hunk_new_start("@@ -1,2 @@"), None);
    }

    #[test]
    fn file_at_offset_derives_active_file_from_scroll() {
        // Empty: always file 0.
        assert_eq!(file_at_offset(&[], 0), 0);
        assert_eq!(file_at_offset(&[], 42), 0);

        let starts = [0usize, 10, 25];
        // Before / at the first start -> file 0.
        assert_eq!(file_at_offset(&starts, 0), 0);
        assert_eq!(file_at_offset(&starts, 5), 0);
        // Exactly at a start -> that file.
        assert_eq!(file_at_offset(&starts, 10), 1);
        assert_eq!(file_at_offset(&starts, 25), 2);
        // Between starts -> the earlier file.
        assert_eq!(file_at_offset(&starts, 24), 1);
        assert_eq!(file_at_offset(&starts, 11), 1);
        // Past the last start -> the last file.
        assert_eq!(file_at_offset(&starts, 999), 2);

        // A leading non-zero start (offset before the first file) -> file 0.
        let offset_starts = [5usize, 20];
        assert_eq!(file_at_offset(&offset_starts, 0), 0);
        assert_eq!(file_at_offset(&offset_starts, 4), 0);
        assert_eq!(file_at_offset(&offset_starts, 5), 0);
        assert_eq!(file_at_offset(&offset_starts, 20), 1);
    }

    #[test]
    fn parse_hunk_old_start_handles_normal_and_edge_headers() {
        assert_eq!(parse_hunk_old_start("@@ -1,2 +1,3 @@"), Some(1));
        assert_eq!(parse_hunk_old_start("@@ -10 +10,2 @@"), Some(10));
        assert_eq!(parse_hunk_old_start("@@ -5,3 +42,6 @@ fn foo()"), Some(5));
        // No `-` group at all.
        assert_eq!(parse_hunk_old_start("not a hunk header"), None);
        assert_eq!(parse_hunk_old_start("@@ +1,2 @@"), None);
    }

    /// Split builds a side-by-side view: at a wide width, each composed row is a
    /// left cell + `│` separator + right cell, with context on both sides and a
    /// change group placing remove-content on the left and add-content on the
    /// right. Cells are padded to a fixed column width so the separator aligns.
    #[test]
    fn split_mode_pairs_old_and_new_into_aligned_columns() {
        let model = parse_unified_diff(SAMPLE);
        let highlighter = Highlighter::new();
        let width: u16 = 80;
        let opts = RenderOptions {
            mode: LayoutMode::Split,
            ..RenderOptions::default()
        };
        let rendered = render_diff(
            &model,
            &highlighter,
            &Theme::default(),
            &opts,
            &HashSet::new(),
            width,
        );
        let col_w = ((width - SEP) / 2) as usize;

        // Every composed paired row contains exactly one separator, and the left
        // cell occupies exactly `col_w` columns before it (alignment guarantee).
        let sep_rows: Vec<&Line<'static>> = rendered
            .lines
            .iter()
            .filter(|l| l.to_string().contains('│'))
            .collect();
        assert!(!sep_rows.is_empty(), "split produced no paired rows");
        for line in &sep_rows {
            let s = line.to_string();
            let sep_at = s.find('│').unwrap();
            // Left-of-separator width is exactly col_w (chars, not bytes).
            let left_chars = s[..sep_at].chars().count();
            assert_eq!(left_chars, col_w, "left cell not padded to col_w: {s:?}");
        }

        // The context line `fn main() {` appears on BOTH sides of one row.
        let ctx = sep_rows
            .iter()
            .map(|l| l.to_string())
            .find(|s| s.matches("fn main() {").count() == 2)
            .expect("context line should appear on both columns");
        let sep_at = ctx.find('│').unwrap();
        assert!(ctx[..sep_at].contains("fn main() {"), "ctx missing left");
        assert!(ctx[sep_at..].contains("fn main() {"), "ctx missing right");

        // The change group: `println!("old")` (remove) on the LEFT, the matching
        // `println!("new")` (add) on the RIGHT of the same composed row.
        let change = sep_rows
            .iter()
            .map(|l| l.to_string())
            .find(|s| s.contains("old"))
            .expect("removed line should be present");
        let sep_at = change.find('│').unwrap();
        assert!(
            change[..sep_at].contains(r#"println!("old")"#),
            "remove not on left: {change:?}"
        );
        assert!(
            change[sep_at..].contains(r#"println!("new")"#),
            "add not on right: {change:?}"
        );
    }

    /// Stack and split disagree on shape: split emits the `│` separator that
    /// stack never does, and stack's row count differs from split's paired rows.
    #[test]
    fn stack_and_split_produce_distinct_shapes() {
        let model = parse_unified_diff(TWO_FILE);
        let highlighter = Highlighter::new();
        let stack = render_diff(
            &model,
            &highlighter,
            &Theme::default(),
            &RenderOptions::default(),
            &HashSet::new(),
            80,
        );
        let split = render_diff(
            &model,
            &highlighter,
            &Theme::default(),
            &RenderOptions {
                mode: LayoutMode::Split,
                ..RenderOptions::default()
            },
            &HashSet::new(),
            80,
        );
        // Stack never emits the column separator; split does.
        assert!(stack.lines.iter().all(|l| !l.to_string().contains('│')));
        assert!(split.lines.iter().any(|l| l.to_string().contains('│')));
        // Both record one file_start per file (sidebar navigation contract).
        assert_eq!(stack.file_starts.len(), split.file_starts.len());
        assert_eq!(split.file_starts.len(), 2);
        assert_eq!(split.file_starts[0], 0);
    }

    /// A pure deletion (removes with no matching adds) blanks the right column;
    /// a pure insertion blanks the left. Both still pad to `col_w`.
    #[test]
    fn split_blanks_the_shorter_side_of_a_change_group() {
        // One pure-remove and one pure-add hunk.
        let text = "\
diff --git a/x.txt b/x.txt
--- a/x.txt
+++ b/x.txt
@@ -1,2 +1,1 @@
-gone one
-gone two
 kept
@@ -10,1 +10,3 @@
 anchor
+brand new
";
        let model = parse_unified_diff(text);
        let highlighter = Highlighter::new();
        let width: u16 = 60;
        let opts = RenderOptions {
            mode: LayoutMode::Split,
            ..RenderOptions::default()
        };
        let rendered = render_diff(
            &model,
            &highlighter,
            &Theme::default(),
            &opts,
            &HashSet::new(),
            width,
        );
        let col_w = ((width - SEP) / 2) as usize;

        let row_with = |needle: &str| -> String {
            rendered
                .lines
                .iter()
                .map(|l| l.to_string())
                .find(|s| s.contains(needle) && s.contains('│'))
                .unwrap_or_else(|| panic!("no row with {needle:?}"))
        };

        // Pure remove: "gone one" on the left, right side blank (spaces only).
        let del = row_with("gone one");
        let sep_at = del.find('│').unwrap();
        assert!(del[..sep_at].contains("gone one"));
        assert!(
            del[sep_at + '│'.len_utf8()..].trim().is_empty(),
            "right side should be blank for a pure delete: {del:?}"
        );

        // Pure add: left side blank, "brand new" on the right.
        let ins = row_with("brand new");
        let sep_at = ins.find('│').unwrap();
        assert!(
            ins[..sep_at].trim().is_empty(),
            "left side should be blank for a pure insert: {ins:?}"
        );
        assert!(ins[sep_at..].contains("brand new"));
        // Left cell still padded to col_w even when blank.
        assert_eq!(ins[..sep_at].chars().count(), col_w);
    }

    /// Tiny widths must clamp the column to >= 1 and never panic, even on
    /// multibyte content (truncation stays on char boundaries).
    #[test]
    fn split_narrow_width_and_multibyte_do_not_panic() {
        let text = "\
diff --git a/u.txt b/u.txt
--- a/u.txt
+++ b/u.txt
@@ -1,1 +1,1 @@
-café crème brûlée ☕ 日本語
+café latte ☕ 日本語テキスト
";
        let model = parse_unified_diff(text);
        let highlighter = Highlighter::new();
        let opts = RenderOptions {
            mode: LayoutMode::Split,
            ..RenderOptions::default()
        };
        // Widths from pathological (0/1/2) up to comfortable must all render.
        for w in [0u16, 1, 2, 3, 10, 40] {
            let rendered = render_diff(
                &model,
                &highlighter,
                &Theme::default(),
                &opts,
                &HashSet::new(),
                w,
            );
            assert!(!rendered.lines.is_empty(), "width {w} produced no rows");
        }
    }

    #[test]
    fn split_aligns_wide_tabs_and_five_digit_gutters() {
        let model = parse_unified_diff(
            "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -10000 +10000 @@\n-\twide \u{754c} e\u{301} \u{1f642}\n+\tnew \u{754c} e\u{301} \u{1f642}\n",
        );
        let opts = RenderOptions {
            mode: LayoutMode::Split,
            ..RenderOptions::default()
        };
        let width = 81;
        let rendered = render_diff(
            &model,
            &Highlighter::new(),
            &Theme::default(),
            &opts,
            &HashSet::new(),
            width,
        );
        let row = rendered
            .lines
            .iter()
            .find(|line| line.to_string().contains("wide"))
            .expect("paired change row");
        assert_eq!(row.width(), width as usize);
        let row = row.to_string();
        assert!(row.contains("-        wide") && row.contains("+        new"));
        assert_eq!(row.matches("10000").count(), 2);
    }

    #[test]
    fn text_after_the_last_file_is_shown() {
        let model = parse_unified_diff("diff --git a/x b/x\nnew mode 1\nOnly in b:\ty\n");
        let (highlighter, opts) = (Highlighter::new(), RenderOptions::default());
        let rows = render_lines(&model, &highlighter, &Theme::default(), &opts, 80);
        assert_eq!(flatten(&rows).last().unwrap(), "Only in b:      y");
    }

    /// A patch can come from anyone. Whatever its lines are and however they follow one
    /// another, the reviewer must see each of them.
    #[test]
    fn no_line_of_any_patch_goes_unseen() {
        const KINDS: [&str; 12] = [
            "diff --git a/# b/#",
            "diff --cc #",
            "--- a/#",
            "+++ b/#",
            "rename to #",
            "@@ -1 +1 @@ #",
            "@@@ -1 -1 +1 @@@ #",
            "+#",
            "-#",
            " #",
            "#",
            "Binary files # and # differ",
        ];
        let (highlighter, theme) = (Highlighter::new(), Theme::default());
        for number in 0..KINDS.len().pow(4) {
            let kind = |at: u32| KINDS[number / KINDS.len().pow(at) % KINDS.len()];
            let line = |at: u32| kind(at).replace('#', &format!("text{at}"));
            let patch: String = (0..4).map(|at| line(at) + "\n").collect();
            let model = crate::diff::parse_unified_diff_colored(&patch);
            for mode in [LayoutMode::Stack, LayoutMode::Split, LayoutMode::Vertical] {
                let opts = RenderOptions {
                    mode,
                    ..RenderOptions::default()
                };
                let shown = flatten(&render_lines(&model, &highlighter, &theme, &opts, 200));
                let shown = shown.join("\n");
                for at in 0..4 {
                    let binary = kind(at).starts_with("Binary") && shown.contains("changes hidden");
                    let seen = binary || shown.contains(&format!("text{at}"));
                    assert!(seen, "{mode:?} lacks line {at} of\n{patch}\n{shown}");
                }
            }
        }
    }

    #[test]
    fn a_header_says_what_a_path_is() {
        for (header, note) in [
            ("new file mode 100644", "(new file)"),
            ("new file mode 120000", "(new symbolic link)"),
            ("index 1..2 120000", "(symbolic link)"),
            ("new file mode 160000", "(new repository)"),
            ("deleted file mode 120000", "(deleted)"),
            ("old mode 100644\nnew mode 100755", "(mode 100644 → 100755)"),
        ] {
            let model = parse_unified_diff(&format!("diff --git a/x b/x\n{header}\n"));
            let (highlighter, opts) = (Highlighter::new(), RenderOptions::default());
            let rows = render_lines(&model, &highlighter, &Theme::default(), &opts, 80);
            assert_eq!(rows[0].to_string(), format!("── x {note}"));
        }
    }

    #[test]
    fn tabs_take_their_space_in_every_layout() {
        let model = parse_unified_diff(
            "commit 1\n\n    a\tmessage\n\ndiff --git a/x.go b/x.go\n--- a/x.go\n+++ b/x.go\n\
             @@ -1,2 +1,2 @@ in\tfunc\n if ok {\n-\t\tdelete()\n+\tdelete()\tnow\n",
        );
        for mode in [LayoutMode::Stack, LayoutMode::Split, LayoutMode::Vertical] {
            let opts = RenderOptions {
                mode,
                ..RenderOptions::default()
            };
            let highlighter = Highlighter::new();
            let rows = render_lines(&model, &highlighter, &Theme::default(), &opts, 120);
            let text = flatten(&rows).join("\n");
            for shown in [
                "    a   message",
                "@@ in      func",
                "-                delete()",
                "+        delete()        now",
            ] {
                assert!(text.contains(shown), "{mode:?} lacks {shown:?}:\n{text}");
            }
        }
    }

    #[test]
    fn renders_split_layout_to_buffer() {
        let model = parse_unified_diff(TWO_FILE);
        let highlighter = Highlighter::new();
        let opts = RenderOptions {
            mode: LayoutMode::Split,
            ..RenderOptions::default()
        };
        let lines = render_lines(&model, &highlighter, &Theme::default(), &opts, 120);

        let backend = TestBackend::new(120, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| f.render_widget(Paragraph::new(lines.clone()), f.area()))
            .unwrap();

        insta::assert_snapshot!(terminal.backend());
    }

    // A 20-line file with one change in the middle, rendered with FULL context
    // (as `git diff --unified=100000` produces). Lines 1-9 precede the change,
    // lines 11-20 follow it. With FOLD_MARGIN=3 this yields two folds: a leading
    // fold hiding "line 1".."line 6" (6 lines, keeping 7/8/9) and a trailing fold
    // hiding "line 14".."line 20" (7 lines, keeping 11/12/13).
    const FOLD_SAMPLE: &str = "\
diff --git a/file.txt b/file.txt
index 1111111..2222222 100644
--- a/file.txt
+++ b/file.txt
@@ -1,20 +1,20 @@
 line 1
 line 2
 line 3
 line 4
 line 5
 line 6
 line 7
 line 8
 line 9
-line 10 old
+line 10 new
 line 11
 line 12
 line 13
 line 14
 line 15
 line 16
 line 17
 line 18
 line 19
 line 20
";

    #[test]
    fn collapsed_folds_show_bars_with_counts_and_margins() {
        let model = parse_unified_diff(FOLD_SAMPLE);
        let highlighter = Highlighter::new();
        // Default = no expanded folds = everything collapsed.
        let rendered = render_diff(
            &model,
            &highlighter,
            &Theme::default(),
            &RenderOptions::default(),
            &HashSet::new(),
            80,
        );
        let text: Vec<String> = rendered.lines.iter().map(|l| l.to_string()).collect();

        // Both fold bars appear with their exact hidden counts.
        assert!(
            text.iter().any(|l| l.contains("▼ 6 unchanged lines")),
            "leading fold bar (6 lines) missing: {text:?}"
        );
        assert!(
            text.iter().any(|l| l.contains("▼ 7 unchanged lines")),
            "trailing fold bar (7 lines) missing: {text:?}"
        );
        // Kept margins (3 lines either side of the change) stay visible...
        for kept in [
            "line 7", "line 8", "line 9", "line 11", "line 12", "line 13",
        ] {
            assert!(
                text.iter().any(|l| l.contains(kept)),
                "margin line {kept:?} should stay visible: {text:?}"
            );
        }
        // ...and the hidden lines do NOT render (keeping the output small).
        // `ends_with` so "line 1" does not match the visible "line 10".."line 13".
        for gone in ["line 1", "line 5", "line 6", "line 14", "line 20"] {
            assert!(
                !text.iter().any(|l| l.ends_with(gone)),
                "hidden line {gone:?} leaked into the render: {text:?}"
            );
        }
    }

    #[test]
    fn gutter_numbers_jump_across_a_collapsed_fold() {
        // The leading fold hides lines 1-6; the first visible content row is
        // "line 7", so its dual gutter must read old=7 new=7 (the counters
        // advanced through the six hidden lines).
        let model = parse_unified_diff(FOLD_SAMPLE);
        let highlighter = Highlighter::new();
        let rendered = render_diff(
            &model,
            &highlighter,
            &Theme::default(),
            &RenderOptions::default(),
            &HashSet::new(),
            80,
        );
        let row7 = rendered
            .lines
            .iter()
            .map(|l| l.to_string())
            .find(|s| s.contains("line 7"))
            .expect("line 7 row present");
        // gutter width is 3 here: "  7   7 " (old, space, new, space) before content.
        assert!(
            row7.contains("  7   7 "),
            "line 7 should carry old=7 new=7 after the fold: {row7:?}"
        );
    }

    #[test]
    fn fold_bars_map_rows_to_fold_ids() {
        let model = parse_unified_diff(FOLD_SAMPLE);
        let highlighter = Highlighter::new();
        let rendered = render_diff(
            &model,
            &highlighter,
            &Theme::default(),
            &RenderOptions::default(),
            &HashSet::new(),
            80,
        );
        // Two folds -> two bars, ascending by row, each row IS a fold bar line.
        assert_eq!(rendered.fold_bars.len(), 2);
        assert!(rendered.fold_bars[0].0 < rendered.fold_bars[1].0);
        for &(row, _id) in &rendered.fold_bars {
            assert!(
                rendered.lines[row].to_string().contains("unchanged lines"),
                "fold_bars row {row} is not a fold bar"
            );
        }
        // The two folds are file 0's index 0 and 1.
        assert_eq!(rendered.fold_bars[0].1, FoldId { file: 0, index: 0 });
        assert_eq!(rendered.fold_bars[1].1, FoldId { file: 0, index: 1 });
    }

    #[test]
    fn expanding_a_fold_reveals_its_hidden_lines() {
        let model = parse_unified_diff(FOLD_SAMPLE);
        let highlighter = Highlighter::new();
        // Expand the leading fold (file 0, index 0).
        let mut expanded = HashSet::new();
        expanded.insert(FoldId { file: 0, index: 0 });
        let rendered = render_diff(
            &model,
            &highlighter,
            &Theme::default(),
            &RenderOptions::default(),
            &expanded,
            80,
        );
        let text: Vec<String> = rendered.lines.iter().map(|l| l.to_string()).collect();
        // The expanded fold now shows a `▲` header and reveals its hidden lines.
        assert!(
            text.iter().any(|l| l.contains("▲ 6 unchanged lines")),
            "expanded fold should show the ▲ header: {text:?}"
        );
        assert!(
            // `ends_with` distinguishes "line 1" from "line 10".."line 19".
            text.iter().any(|l| l.ends_with("line 1")),
            "expanded fold should reveal line 1: {text:?}"
        );
        // The OTHER (trailing) fold is still collapsed.
        assert!(
            text.iter().any(|l| l.contains("▼ 7 unchanged lines")),
            "trailing fold should remain collapsed: {text:?}"
        );
        assert!(
            !text.iter().any(|l| l.contains("line 20")),
            "trailing fold's hidden lines must stay hidden: {text:?}"
        );
    }

    #[test]
    fn renders_collapsed_fold_to_buffer() {
        let model = parse_unified_diff(FOLD_SAMPLE);
        let highlighter = Highlighter::new();
        let rendered = render_diff(
            &model,
            &highlighter,
            &Theme::default(),
            &RenderOptions::default(),
            &HashSet::new(),
            50,
        );

        let backend = TestBackend::new(50, 14);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| f.render_widget(Paragraph::new(rendered.lines.clone()), f.area()))
            .unwrap();

        insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn renders_expanded_fold_to_buffer() {
        let model = parse_unified_diff(FOLD_SAMPLE);
        let highlighter = Highlighter::new();
        let mut expanded = HashSet::new();
        expanded.insert(FoldId { file: 0, index: 0 });
        let rendered = render_diff(
            &model,
            &highlighter,
            &Theme::default(),
            &RenderOptions::default(),
            &expanded,
            50,
        );

        let backend = TestBackend::new(50, 18);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| f.render_widget(Paragraph::new(rendered.lines.clone()), f.area()))
            .unwrap();

        insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn split_and_vertical_emit_toggleable_context_folds() {
        let model = parse_unified_diff(FOLD_SAMPLE);
        let highlighter = Highlighter::new();
        let theme = Theme::default();
        for mode in [LayoutMode::Split, LayoutMode::Vertical] {
            let opts = RenderOptions {
                mode,
                ..RenderOptions::default()
            };
            let collapsed = render_diff(&model, &highlighter, &theme, &opts, &HashSet::new(), 120);
            assert!(!collapsed.fold_bars.is_empty(), "mode {mode:?}");
            assert!(flatten(&collapsed.lines)
                .iter()
                .any(|line| line.contains("unchanged lines")));

            let expanded: HashSet<FoldId> = collapsed.fold_bars.iter().map(|(_, id)| *id).collect();
            let shown = render_diff(&model, &highlighter, &theme, &opts, &expanded, 120);
            assert!(shown.lines.len() > collapsed.lines.len(), "mode {mode:?}");
        }
    }

    const GENERATED_SAMPLE: &str = "\
diff --git a/Cargo.lock b/Cargo.lock
index 1111111..2222222 100644
--- a/Cargo.lock
+++ b/Cargo.lock
@@ -1,3 +1,3 @@
 [[package]]
-version = \"1.0.0\"
+version = \"1.0.1\"
 name = \"revu\"
";

    /// Flatten rendered lines to their plain text for content assertions.
    fn flatten(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn generated_file_collapses_by_default_and_expands_on_request() {
        let model = parse_unified_diff(GENERATED_SAMPLE);
        let highlighter = Highlighter::new();
        let theme = Theme::default();
        let opts = RenderOptions::default();

        // Collapsed by default (no expanded folds): the header and a "(generated)"
        // bar show, but the diff body is hidden.
        let collapsed = render_diff(&model, &highlighter, &theme, &opts, &HashSet::new(), 60);
        let text = flatten(&collapsed.lines);
        assert!(
            text.iter().any(|l| l.contains("Cargo.lock")),
            "file header still shown: {text:?}"
        );
        assert!(
            text.iter().any(|l| l.contains("(generated)")),
            "collapse bar shown: {text:?}"
        );
        assert!(
            !text.iter().any(|l| l.contains("version =")),
            "body hidden while collapsed: {text:?}"
        );
        // The whole-file fold bar is registered so the o/O/C controls can find it.
        assert!(collapsed
            .fold_bars
            .iter()
            .any(|&(_, id)| id == file_fold_id(0)));

        // Expanding the whole-file fold reveals the body.
        let mut expanded = HashSet::new();
        expanded.insert(file_fold_id(0));
        let shown = render_diff(&model, &highlighter, &theme, &opts, &expanded, 60);
        assert!(
            flatten(&shown.lines)
                .iter()
                .any(|l| l.contains("version =")),
            "body shown once the file fold is expanded"
        );
    }

    #[test]
    fn vertical_layout_stacks_old_block_above_new_block() {
        let model = parse_unified_diff(SAMPLE);
        let highlighter = Highlighter::new();
        let opts = RenderOptions {
            mode: LayoutMode::Vertical,
            ..RenderOptions::default()
        };
        let r = render_diff(
            &model,
            &highlighter,
            &Theme::default(),
            &opts,
            &HashSet::new(),
            60,
        );
        let text = flatten(&r.lines);
        let find = |needle: &str| text.iter().position(|l| l.contains(needle));
        let old_pos = find("old\")").expect("removed line in the old block");
        let new_pos = find("new\")").expect("added line in the new block");
        let sep_pos = find("───").expect("dim rule between the blocks");
        assert!(
            old_pos < sep_pos && sep_pos < new_pos,
            "old block, then rule, then new block: old={old_pos} sep={sep_pos} new={new_pos}"
        );
        // The added line must not appear above the separator (it's new-side only).
        assert!(
            !text[..sep_pos].iter().any(|l| l.contains("added line")),
            "added line must not be in the old block"
        );
    }

    #[test]
    fn vertical_context_collapse_hides_context_on_both_sides() {
        let model = parse_unified_diff(SAMPLE);
        let opts = RenderOptions {
            mode: LayoutMode::Vertical,
            context_collapsed: true,
            ..RenderOptions::default()
        };
        let rendered = render_diff(
            &model,
            &Highlighter::new(),
            &Theme::default(),
            &opts,
            &HashSet::new(),
            60,
        );
        let text = flatten(&rendered.lines);
        assert!(!text.iter().any(|line| line.contains("fn main")));
        assert!(text.iter().any(|line| line.contains("old\")")));
        assert!(text.iter().any(|line| line.contains("new\")")));
    }

    #[test]
    fn vertical_pure_add_hunk_omits_the_dim_rule() {
        // A hunk with only added lines (no context, no removes) must not leave a
        // dim rule floating above an empty old block.
        let add_only = "\
diff --git a/new.txt b/new.txt
new file mode 100644
index 0000000..1111111
--- /dev/null
+++ b/new.txt
@@ -0,0 +1,2 @@
+line one
+line two
";
        let model = parse_unified_diff(add_only);
        let highlighter = Highlighter::new();
        let opts = RenderOptions {
            mode: LayoutMode::Vertical,
            ..RenderOptions::default()
        };
        let r = render_diff(
            &model,
            &highlighter,
            &Theme::default(),
            &opts,
            &HashSet::new(),
            60,
        );
        let text = flatten(&r.lines);
        assert!(
            text.iter().any(|l| l.contains("line one")),
            "added lines render"
        );
        assert!(
            !text.iter().any(|l| l.contains("───")),
            "no dim rule for a pure-add hunk: {text:?}"
        );
    }

    #[test]
    fn stack_blame_keys_map_new_side_content_rows() {
        let model = parse_unified_diff(SAMPLE);
        let highlighter = Highlighter::new();
        let opts = RenderOptions::default(); // stack
        let r = render_diff(
            &model,
            &highlighter,
            &Theme::default(),
            &opts,
            &HashSet::new(),
            80,
        );
        // SAMPLE's hunk has 4 new-side lines (2 context + 2 adds); the single
        // removed line has no new-side number, so it gets no blame key.
        assert_eq!(r.blame_keys.len(), 4);
        for (file, newline) in r.blame_keys.values() {
            assert_eq!(*file, 0);
            assert!(*newline >= 1);
        }
        // The new-side line numbers are exactly 1..=4.
        let mut nums: Vec<usize> = r.blame_keys.values().map(|&(_, n)| n).collect();
        nums.sort_unstable();
        assert_eq!(nums, vec![1, 2, 3, 4]);
    }

    #[test]
    fn transparent_theme_drops_the_add_remove_row_tint() {
        let model = parse_unified_diff(SAMPLE); // contains add and remove lines
        let highlighter = Highlighter::new();
        let opts = RenderOptions::default();
        let base = Theme::default();

        // Control: the normal theme paints the add row tint somewhere.
        let normal = render_diff(&model, &highlighter, &base, &opts, &HashSet::new(), 50);
        let has_tint = |r: &RenderedDiff, bg: Color| {
            r.lines
                .iter()
                .any(|l| l.spans.iter().any(|s| s.style.bg == Some(bg)))
        };
        assert!(
            has_tint(&normal, base.add_bg),
            "control: normal theme should paint the add_bg tint"
        );

        // Transparent: neither the add nor remove row tint is painted.
        let transparent = base.clone().into_transparent();
        let tr = render_diff(
            &model,
            &highlighter,
            &transparent,
            &opts,
            &HashSet::new(),
            50,
        );
        assert!(
            !has_tint(&tr, base.add_bg) && !has_tint(&tr, base.remove_bg),
            "transparent mode must not paint the add/remove row tints"
        );
    }

    #[test]
    fn generated_file_collapses_in_split_layout_too() {
        let model = parse_unified_diff(GENERATED_SAMPLE);
        let highlighter = Highlighter::new();
        let opts = RenderOptions {
            mode: LayoutMode::Split,
            ..RenderOptions::default()
        };
        let collapsed = render_diff(
            &model,
            &highlighter,
            &Theme::default(),
            &opts,
            &HashSet::new(),
            80,
        );
        let text = flatten(&collapsed.lines);
        assert!(text.iter().any(|l| l.contains("(generated)")), "{text:?}");
        assert!(
            !text.iter().any(|l| l.contains("version =")),
            "split also hides a collapsed generated file: {text:?}"
        );
    }

    #[test]
    fn highlighted_file_rows_replace_the_plain_layout_rows() {
        let model = crate::diff::parse_unified_diff(
            "commit 1\n\ndiff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,2 +1,2 @@\n fn a() {}\n-let x\t= 1;\n+let y\t= \"two\";\n\
             diff --git a/b.rs b/b.rs\n--- a/b.rs\n+++ b/b.rs\n@@ -5000,2 +5000,3 @@\n /* open\n+still */ fn b() {}\n done\n",
        );
        let highlighter = Highlighter::new();
        let theme = Theme::default();
        let folds = HashSet::new();
        let mut comments = Comments::default();
        for (file, line, text) in [(0, 1, "why?"), (0, 2, "and why?"), (1, 1, "really?")] {
            comments.write(
                &model,
                None,
                Some(LinePos {
                    file,
                    hunk: 0,
                    line,
                }),
                text,
            );
        }
        for mode in [LayoutMode::Stack, LayoutMode::Split, LayoutMode::Vertical] {
            let opts = RenderOptions {
                mode,
                ..RenderOptions::default()
            };
            let mut plain =
                render_layout(&model, &highlighter, &theme, &opts, &folds, &comments, 60);
            let mut expected = render_diff(&model, &highlighter, &theme, &opts, &folds, 60);
            let uncommented = expected.lines.len();
            expected.insert_comments(&comments, &theme, 60);
            assert_eq!(expected.lines.len(), uncommented + 3, "{mode:?}");
            assert_eq!(plain.file_starts, expected.file_starts);
            assert_ne!(plain.lines, expected.lines, "{mode:?} layout is plain");
            for file in 0..model.files.len() {
                let rows = highlight_file(
                    &model,
                    file,
                    &highlighter,
                    &theme,
                    &opts,
                    &folds,
                    &comments,
                    60,
                );
                let start = plain.file_starts[file];
                plain.lines.splice(start..start + rows.len(), rows);
            }
            assert_eq!(plain.lines, expected.lines, "{mode:?}");
        }
    }

    #[test]
    fn every_layout_maps_rows_to_new_side_line_numbers() {
        let model = crate::diff::parse_unified_diff(
            "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -10,2 +20,3 @@\n ctx\n-old\n+new1\n+new2\n",
        );
        for mode in [LayoutMode::Stack, LayoutMode::Split, LayoutMode::Vertical] {
            let opts = RenderOptions {
                mode,
                ..RenderOptions::default()
            };
            let rendered = render_diff(
                &model,
                &Highlighter::new(),
                &Theme::default(),
                &opts,
                &HashSet::new(),
                60,
            );
            let mut keys: Vec<_> = rendered.blame_keys.into_iter().collect();
            keys.sort_unstable();
            let numbers: Vec<_> = keys.iter().map(|&(_, key)| key).collect();
            assert_eq!(numbers, [(0, 20), (0, 21), (0, 22)], "{mode:?}");
        }
    }

    /// What fits on the screen is up to [`crate::cells`]. Text that a layout drops
    /// could not be scrolled to, wrapped, or found.
    #[test]
    fn every_layout_keeps_long_lines_whole() {
        let (old, new) = ("old │ ".repeat(50), "new │ ".repeat(50));
        let model = crate::diff::parse_unified_diff(&format!(
            "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-{old}\n+{new}\n"
        ));
        for mode in [LayoutMode::Stack, LayoutMode::Split, LayoutMode::Vertical] {
            let opts = RenderOptions {
                mode,
                ..RenderOptions::default()
            };
            let rendered = render_diff(
                &model,
                &Highlighter::new(),
                &Theme::default(),
                &opts,
                &HashSet::new(),
                60,
            );
            let text: Vec<String> = rendered.lines.iter().map(Line::to_string).collect();
            let shown = text.concat();
            assert!(shown.contains(&old) && shown.contains(&new), "{mode:?}");

            let row = rendered.line_rows[0].row;
            let separator = separator_at(&rendered.line_rows, row);
            assert_eq!(separator.is_some(), mode == LayoutMode::Split);
            if let Some(at) = separator {
                let left: String = text[row].chars().take(at).collect();
                let right: String = text[row].chars().skip(at + 1).collect();
                assert!(left.ends_with(&old) && right.ends_with(&new), "{row}");
            }
        }
    }

    /// Every row index must still point at its row once comments push rows down.
    #[test]
    fn comments_show_below_their_line_and_move_what_follows() {
        let model = crate::diff::parse_unified_diff(
            "commit 1\n\ndiff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -10,2 +20,3 @@\n ctx\n-old\n+new1\n+new2\n\
             diff --git a/g b/g\n--- a/g\n+++ b/g\n@@ -1 +1 @@\n-was\n+is\n",
        );
        let mut comments = Comments::default();
        let pos = |file, line| LinePos {
            file,
            hunk: 0,
            line,
        };
        comments.write(&model, None, Some(pos(0, 1)), "about old");
        comments.write(&model, None, Some(pos(0, 2)), "about new1");
        for mode in [LayoutMode::Stack, LayoutMode::Split, LayoutMode::Vertical] {
            let opts = RenderOptions {
                mode,
                ..RenderOptions::default()
            };
            let rendered = render_layout(
                &model,
                &Highlighter::new(),
                &Theme::default(),
                &opts,
                &HashSet::new(),
                &comments,
                60,
            );
            let text: Vec<String> = rendered.lines.iter().map(Line::to_string).collect();
            let row_of = |pos| {
                rendered
                    .line_rows
                    .iter()
                    .find(|l| l.shows(pos))
                    .unwrap()
                    .row
            };
            assert!(text[row_of(pos(0, 1))].contains("old"), "{mode:?}");
            assert!(text[row_of(pos(0, 1)) + 1].contains("about"), "{mode:?}");
            assert!(text[row_of(pos(0, 2))].contains("new1"), "{mode:?}");
            assert!(text[row_of(pos(0, 3))].contains("new2"), "{mode:?}");
            assert!(text[row_of(pos(1, 1))].contains("is"), "{mode:?}");
            assert!(text[rendered.file_starts[1]].contains('g'), "{mode:?}");
            assert!(
                text[rendered.hunk_starts[1]].starts_with("@@ -1"),
                "{mode:?}"
            );
            for (row, (_, number)) in rendered.blame_keys {
                assert!(text[row].contains(&number.to_string()), "{mode:?}");
            }
        }
    }

    #[test]
    fn comment_text_wraps_at_spaces_and_inside_long_words() {
        assert_eq!(wrap_words("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap_words("a abcdefghij", 4), ["a", "abcd", "efgh", "ij"]);
        assert_eq!(wrap_words("日本語", 4), ["日本", "語"]);
    }

    #[test]
    fn combined_hunk_header_yields_only_a_new_side_start() {
        let header = "@@@ -17,7 -18,7 +19,11 @@@ ctx";
        assert_eq!(parse_hunk_old_start(header), None);
        assert_eq!(parse_hunk_new_start(header), Some(19));
    }
}
