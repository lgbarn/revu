//! Puts the rows of a diff on the screen. A row holds all of its text, which in the
//! split layout is that of two cells beside each other. Each cell is wrapped to its
//! width, or cut. A cut is marked: otherwise a line could hide code by being long.

use std::ops::Range;

use crate::render::split_cell_width;
use crate::tui::buffer::{Buffer, CellWidth};
use crate::tui::layout::Rect;
use crate::tui::style::Style;
use crate::tui::text::{Line, Span, StyledGrapheme};

/// Shown at the edges of a cell where its text goes on.
const MORE_LEFT: &str = "‹";
const MORE_RIGHT: &str = "›";

/// Joins emoji. A terminal would draw it and the characters around it as one.
const JOINER: &str = "\u{200d}";

/// How to fit the text of a cell into its width.
#[derive(Debug, Clone, Copy)]
pub enum Fit {
    /// Cut it, with this many columns scrolled out of view on the left.
    Cut(usize),
    /// Wrap it, with this many rows scrolled out of view at the top.
    Wrapped(usize),
}

/// Draw a row of the diff into `area`. In the split layout, `separator` is the
/// position of the character between its cells.
pub fn draw(
    line: &Line,
    separator: Option<usize>,
    fit: Fit,
    area: Rect,
    mark: Style,
    buf: &mut Buffer,
) {
    if area.is_empty() {
        return;
    }
    for (cell, columns) in cells(line, separator, area.width) {
        let columns = area.x + columns.start..area.x + columns.end;
        let mut text = cell.styled_graphemes(Style::default());
        match fit {
            Fit::Cut(hidden) => {
                let mut passed = 0;
                let mut cut = false;
                while passed < hidden {
                    let Some(grapheme) = text.next() else { break };
                    passed += usize::from(grapheme.symbol.cell_width());
                    cut |= !grapheme.is_whitespace();
                }
                // The visible half of a wide character stays blank.
                let half = passed.saturating_sub(hidden);
                put(text, half, columns.clone(), area.y, mark, buf);
                if cut {
                    let edge = &mut buf[(columns.start, area.y)];
                    edge.set_symbol(MORE_LEFT).set_style(mark);
                }
            }
            Fit::Wrapped(hidden) => {
                let rows = wrap(cell.styled_graphemes(Style::default()), columns.len());
                let end = hidden + usize::from(area.height);
                for (row, length) in rows.into_iter().enumerate().take(end) {
                    let mut text = text.by_ref().take(length);
                    if let Some(below) = row.checked_sub(hidden) {
                        let y = area.y + below as u16;
                        put(&mut text, 0, columns.clone(), y, mark, buf);
                    }
                    text.for_each(drop);
                }
            }
        }
    }
    let middle = split_cell_width(area.width) as u16;
    if let Some(at) = separator.filter(|_| middle < area.width) {
        let [_, rule, _] = split(line, at);
        let x = area.x + middle;
        for row in area.rows() {
            let rule = rule.styled_graphemes(Style::default());
            put(rule, 0, x..x + 1, row.y, mark, buf);
        }
    }
}

/// How many rows of the screen a row of the diff takes when it is wrapped.
pub fn wrapped_height(line: &Line, separator: Option<usize>, width: u16) -> usize {
    let height = |(cell, columns): (Line, Range<u16>)| {
        // Most cells fit. No character takes more columns than bytes.
        let bytes: usize = cell.spans.iter().map(|span| span.content.len()).sum();
        if bytes <= columns.len() {
            return 1;
        }
        wrap(cell.styled_graphemes(Style::default()), columns.len()).len()
    };
    let cells = cells(line, separator, width).into_iter();
    cells.map(height).max().unwrap_or(1)
}

/// The columns that the widest cell of a row needs. Blanks at the end do not count.
pub fn widest_cell(text: &str, separator: Option<usize>) -> usize {
    let needed = |cell: &str| width_of(cell.trim_end_matches(' '));
    match separator.and_then(|at| text.char_indices().nth(at)) {
        Some((at, rule)) => needed(&text[..at]).max(needed(&text[at + rule.len_utf8()..])),
        None => needed(text),
    }
}

/// How far to scroll sideways to see the characters `found` in a row that is `width`
/// columns wide: not at all, or until they start in the middle of their cell.
pub fn scroll_to(text: &str, separator: Option<usize>, found: Range<usize>, width: u16) -> usize {
    let cell_width = separator.map_or(width.into(), |_| split_cell_width(width));
    let cell_start = separator
        .filter(|&at| at < found.start)
        .map_or(0, |at| at + 1);
    let columns_to = |end: usize| {
        let before: String = text.chars().take(end).skip(cell_start).collect();
        width_of(&before)
    };
    // The last column can hold the mark.
    if columns_to(found.end) < cell_width {
        return 0;
    }
    columns_to(found.start).saturating_sub(cell_width / 2)
}

/// The cells of a row that are `width` columns wide together: the text of each, and
/// its columns.
fn cells<'a>(line: &'a Line, separator: Option<usize>, width: u16) -> Vec<(Line<'a>, Range<u16>)> {
    let Some(at) = separator else {
        return vec![(line.clone(), 0..width)];
    };
    let [old, _, new] = split(line, at);
    let half = split_cell_width(width) as u16;
    let mut cells = vec![(old, 0..half), (new, half + 1..2 * half + 1)];
    // Two do not fit into a very narrow window.
    cells.retain(|(_, columns)| columns.end <= width);
    cells
}

/// The parts of a row before, at, and after the character at `separator`.
fn split<'a>(line: &'a Line, separator: usize) -> [Line<'a>; 3] {
    let mut parts = [(); 3].map(|()| Line::default().style(line.style));
    let mut passed = 0;
    for span in &line.spans {
        let text: &str = &span.content;
        let byte_at = |position: usize| {
            let mut rest = text.char_indices().skip(position.saturating_sub(passed));
            rest.next().map_or(text.len(), |(byte, _)| byte)
        };
        let (start, end) = (byte_at(separator), byte_at(separator + 1));
        let pieces = [&text[..start], &text[start..end], &text[end..]];
        for (part, piece) in parts.iter_mut().zip(pieces) {
            part.spans.push(Span::styled(piece, span.style));
        }
        passed += text.chars().count();
    }
    parts
}

/// Wrap text at `width` columns: how many characters go on each row. A row ends after
/// the last space between words that fits, or at the edge when it has none. A space
/// that does not fit stays on its row, where [`put`] drops it, and blanks at the end
/// take no rows.
fn wrap<'a>(text: impl Iterator<Item = StyledGrapheme<'a>>, width: usize) -> Vec<usize> {
    let mut rows = Vec::new();
    // The rows up to the last character that is not blank.
    let mut rows_with_text = 0;
    // Characters and columns since the start of the row, in all and up to the last word.
    let (mut row, mut words) = ((0, 0), (0, 0));
    for grapheme in text {
        let columns = usize::from(grapheme.symbol.cell_width());
        let blank = grapheme.is_whitespace();
        while !blank && row.0 > 0 && row.1 + columns > width {
            let (length, used) = if words.0 > 0 { words } else { row };
            rows.push(length);
            row = (row.0 - length, row.1 - used);
            words = (0, 0);
        }
        row = (row.0 + 1, row.1 + columns);
        if !blank {
            rows_with_text = rows.len() + 1;
        } else if row.1 > width {
            rows.push(row.0);
            (row, words) = ((0, 0), (0, 0));
        } else if rows_with_text > rows.len() {
            words = row;
        }
    }
    rows.push(row.0);
    rows.truncate(rows_with_text.max(1));
    rows
}

/// Draw text on one row of the screen, `indent` columns in. When the row is full and
/// not only blanks are left, mark its end.
fn put<'a>(
    mut text: impl Iterator<Item = StyledGrapheme<'a>>,
    indent: usize,
    columns: Range<u16>,
    y: u16,
    mark: Style,
    buf: &mut Buffer,
) {
    let mut left = columns.len().saturating_sub(indent);
    // The column of the last character drawn.
    let mut last = None;
    while let Some(grapheme) = text.next() {
        let symbol = grapheme.symbol;
        let width = usize::from(symbol.cell_width());
        if width > left {
            if grapheme.is_whitespace() && text.all(|grapheme| grapheme.is_whitespace()) {
                return;
            }
            // A wide character would cover the mark.
            if let Some(x) = last.filter(|_| left == 0) {
                buf[(x, y)].set_symbol(" ");
            }
            let edge = &mut buf[(columns.end - 1, y)];
            edge.set_symbol(MORE_RIGHT).set_style(mark);
            return;
        }
        if width > 0 {
            let x = columns.end - left as u16;
            buf[(x, y)].set_symbol(symbol).set_style(grapheme.style);
            left -= width;
            last = Some(x);
        } else if let Some(x) = last.filter(|_| symbol != JOINER) {
            // An accent that is styled apart from its letter still goes on it.
            let cell = &mut buf[(x, y)];
            let accented = format!("{}{symbol}", cell.symbol());
            if accented.cell_width() == cell.symbol().cell_width() {
                cell.set_symbol(&accented);
            }
        }
    }
}

/// The columns that text takes, as [`put`] draws it.
fn width_of(text: &str) -> usize {
    if text.is_ascii() {
        return text.len();
    }
    let text = Span::raw(text);
    let graphemes = text.styled_graphemes(Style::default());
    graphemes
        .map(|grapheme| usize::from(grapheme.symbol.cell_width()))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::buffer::Cell;
    use crate::tui::style::{Color, Modifier};

    /// The screen after drawing `text`, which is a split row if it has a `│`.
    fn drawn(text: &str, fit: Fit, width: u16, height: u16) -> Vec<String> {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        let separator = text.chars().position(|c| c == '│');
        let line = Line::from(text.to_string());
        draw(&line, separator, fit, area, Style::default(), &mut buf);
        on_screen(&buf)
    }

    /// What a terminal shows: a wide character covers the columns after it.
    fn on_screen(buf: &Buffer) -> Vec<String> {
        let rows = buf.content.chunks(buf.area.width.into());
        let row = |cells: &[Cell]| {
            let mut shown = String::new();
            let mut at = 0;
            while at < cells.len() {
                shown.push_str(cells[at].symbol());
                at += usize::from(cells[at].symbol().cell_width()).max(1);
            }
            assert_eq!(at, cells.len(), "{shown:?} goes past the edge");
            shown
        };
        rows.map(row).collect()
    }

    fn cut(text: &str, hidden: usize, width: u16) -> String {
        drawn(text, Fit::Cut(hidden), width, 1).remove(0)
    }

    #[test]
    fn a_line_that_goes_on_is_marked() {
        assert_eq!(cut("abcde", 0, 5), "abcde");
        assert_eq!(cut("abcdef", 0, 5), "abcd›");
        assert_eq!(cut("abcdef", 1, 5), "‹cdef");
        // However far to the right the rest is.
        let far = format!("ab{}x", " ".repeat(300));
        assert_eq!(cut(&far, 0, 5), "ab  ›");
        assert_eq!(cut(&far, 100, 5), "‹   ›");
        assert_eq!(cut(&far, 298, 5), "‹   x");
        // Blanks hide nothing.
        assert_eq!(cut("abcde   ", 0, 5), "abcde");
        assert_eq!(cut("   abcde", 3, 5), "abcde");
        assert_eq!(cut("", 0, 5), "     ");
    }

    #[test]
    fn a_wide_character_never_covers_a_mark() {
        assert_eq!(cut("abc\u{754c}", 0, 5), "abc\u{754c}");
        assert_eq!(cut("abc\u{754c}d", 0, 5), "abc ›");
        assert_eq!(cut("abcd\u{754c}", 0, 5), "abcd›");
        // Scrolled to the middle of one, what follows stays in its column.
        assert_eq!(cut("\u{754c}bcd", 1, 5), "‹bcd ");
        assert_eq!(cut("a\u{754c}bcd", 1, 5), "‹ bcd");
        // Marks that take a column each can make one character wider than any window.
        let wide = format!("a\u{ff76}{}b", "\u{ff9e}".repeat(70_000));
        assert_eq!(cut(&wide, 0, 5), "a   ›");
        assert_eq!(cut(&wide, 4, 5), "‹   ›");
        let fitting = format!("\u{ff76}{}", "\u{ff9e}".repeat(3));
        let width = fitting.as_str().cell_width();
        assert_eq!(cut(&fitting, 0, width), fitting);
        assert_eq!(cut(&(fitting + "b"), 0, width).trim_start(), "›");
    }

    #[test]
    fn both_cells_of_a_split_row_are_cut_and_scrolled() {
        assert_eq!(cut("old │new ", 0, 9), "old │new ");
        assert_eq!(cut("old text│new text", 0, 9), "old›│new›");
        assert_eq!(cut("old text│new text", 4, 9), "‹ext│‹ext");
        assert_eq!(cut("old text│new", 4, 9), "‹ext│‹   ");
        // The column that is left over stays blank.
        assert_eq!(cut("old text│new text", 0, 10), "old›│new› ");
        // Windows too narrow for two cells must not panic.
        for (width, row) in [(1, "›"), (2, "›│"), (3, "›│›")] {
            assert_eq!(cut("old text│new text", 0, width), row);
        }
    }

    #[test]
    fn a_match_out_of_view_is_scrolled_to() {
        let text = format!("one{}two{}", " ".repeat(20), " ".repeat(20));
        assert_eq!(scroll_to(&text, None, 0..3, 10), 0);
        assert_eq!(scroll_to(&text, None, 23..26, 10), 18);
        assert_eq!(cut(&text, 18, 10), "‹    two  ");
        // In the split layout, the match is somewhere in its own cell.
        let text = format!("{text}│{text}");
        assert_eq!(scroll_to(&text, Some(46), 23..26, 21), 18);
        assert_eq!(scroll_to(&text, Some(46), 70..73, 21), 18);
        assert_eq!(cut(&text, 18, 21), "‹    two  │‹    two  ");
        assert_eq!(scroll_to(&text, Some(46), 47..50, 21), 0);
        // The mark must not cover it.
        assert_eq!(scroll_to("0123456789", None, 7..9, 10), 0);
        assert_eq!(scroll_to("0123456789", None, 8..10, 10), 3);
    }

    #[test]
    fn wrapping_breaks_after_spaces_and_inside_long_words() {
        let wrapped = |text: &str, width, height| drawn(text, Fit::Wrapped(0), width, height);
        assert_eq!(wrapped("one two three", 5, 3), ["one  ", "two  ", "three"]);
        assert_eq!(
            wrapped("a verylongword", 5, 4),
            ["a    ", "veryl", "ongwo", "rd   "]
        );
        assert_eq!(wrapped("  indented", 6, 2), ["  inde", "nted  "]);
        assert_eq!(wrapped("abcd\u{754c}", 5, 2), ["abcd ", "\u{754c}   "]);
        // Each side of a split row wraps in its own cell.
        assert_eq!(
            wrapped("one two│three four five", 11, 4),
            ["one  │three", "two  │four ", "     │five ", "     │     "]
        );
        let scrolled = drawn("one two│three four five", Fit::Wrapped(2), 11, 1);
        assert_eq!(scrolled, ["     │five "]);
    }

    #[test]
    fn a_row_stays_in_its_area() {
        for (fit, height) in [(Fit::Cut(0), 0), (Fit::Cut(2), 1), (Fit::Wrapped(1), 2)] {
            for separator in [None, Some(6)] {
                let mut buf = Buffer::filled(Rect::new(0, 0, 13, 5), Cell::new("#"));
                let area = Rect::new(2, 1, 9, height);
                let line = Line::from("one two three four five six");
                draw(&line, separator, fit, area, Style::default(), &mut buf);
                for (at, cell) in buf.content.iter().enumerate() {
                    let (x, y) = buf.pos_of(at);
                    let inside = area.contains((x, y).into());
                    assert!(inside || cell.symbol() == "#", "{fit:?} at {x},{y}");
                }
            }
        }
    }

    #[test]
    fn a_wrapped_row_is_as_high_as_its_longer_cell() {
        let height =
            |text: &str, separator| wrapped_height(&Line::from(text.to_string()), separator, 11);
        assert_eq!(height("", None), 1);
        assert_eq!(height("one two│three four five", Some(7)), 3);
        assert_eq!(height("three four five│one two", Some(15)), 3);
        // Blanks at the end take no rows.
        assert_eq!(height(&format!("one{}", " ".repeat(50)), None), 1);
    }

    /// Texts made of what is hard to lay out, each with a width and how far to scroll.
    fn hard_texts() -> impl Iterator<Item = (String, u16, usize)> {
        let parts = [
            "a",
            "b",
            "c",
            "(",
            ";",
            " ",
            " ",
            "  ",
            "\u{754c}",
            "\u{1f642}",
            "e\u{301}",
            "\u{644}\u{627}",
            "\u{ff76}\u{ff9e}",
            "\u{3000}",
        ];
        // The same numbers every time (xorshift).
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut below = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        (0..20_000).map(move |_| {
            let (count, width) = (below(40), 1 + below(20) as u16);
            let text = (0..count).map(|_| parts[below(parts.len())]).collect();
            (text, width, below(3) * below(20))
        })
    }

    #[test]
    fn a_cut_shows_every_character_or_a_mark() {
        for (text, width, scrolled) in hard_texts() {
            let area = Rect::new(0, 0, width, 1);
            let mut buf = Buffer::empty(area);
            let line = Line::from(text.clone());
            let window = scrolled..scrolled + usize::from(width);
            draw(
                &line,
                None,
                Fit::Cut(scrolled),
                area,
                Style::default(),
                &mut buf,
            );

            // Where each character belongs, if the window were wide enough.
            let mut column = 0;
            let mut visible = Vec::new();
            for grapheme in line.styled_graphemes(Style::default()) {
                let start = column;
                column += usize::from(grapheme.symbol.cell_width());
                if !grapheme.is_whitespace() {
                    visible.push((start..column, grapheme.symbol));
                }
            }
            let on_the_left = visible.iter().any(|(at, _)| at.start < window.start);
            let on_the_right = visible.iter().any(|(at, _)| at.end > window.end);
            let case = format!("{text:?} at {window:?}");
            if width > 1 {
                let shown = |x: u16| buf[(x, 0)].symbol();
                assert_eq!(shown(0) == MORE_LEFT, on_the_left, "{case}");
                assert_eq!(shown(width - 1) == MORE_RIGHT, on_the_right, "{case}");
            }
            let marks = (usize::from(on_the_left), usize::from(on_the_right));
            let unmarked = window.start + marks.0..window.end - marks.1.min(window.len());
            for (at, symbol) in visible {
                if unmarked.start <= at.start && at.end <= unmarked.end {
                    let x = (at.start - window.start) as u16;
                    assert_eq!(buf[(x, 0)].symbol(), symbol, "{case}");
                }
            }
        }
    }

    #[test]
    fn wrapping_shows_every_character() {
        for (text, width, _) in hard_texts() {
            let height = wrapped_height(&Line::from(text.clone()), None, width);
            let rows = drawn(&text, Fit::Wrapped(0), width, height as u16);
            // The widest of the characters has three columns.
            if width > 2 {
                let without_blanks = |text: &str| text.split_whitespace().collect::<String>();
                let shown = without_blanks(&rows.concat());
                assert_eq!(shown, without_blanks(&text), "{text:?} in {width}");
            }
        }
    }

    #[test]
    fn styles_stay_with_their_text() {
        let line = Line::from(vec![
            Span::styled("ab", Style::default().fg(Color::Red)),
            Span::styled("│cd", Style::default().add_modifier(Modifier::REVERSED)),
        ]);
        let area = Rect::new(0, 0, 5, 1);
        let mut buf = Buffer::empty(area);
        draw(
            &line,
            Some(2),
            Fit::Cut(0),
            area,
            Style::default(),
            &mut buf,
        );
        assert_eq!(buf[(1, 0)].fg, Color::Red);
        assert_eq!(buf[(2, 0)].symbol(), "│");
        for x in 2..5 {
            assert_eq!(buf[(x, 0)].modifier, Modifier::REVERSED, "column {x}");
        }
    }

    #[test]
    fn an_accent_stays_on_its_character_when_the_style_changes() {
        let shown = |parts: [&'static str; 2]| {
            let line = Line::from(parts.map(Span::raw).to_vec());
            let area = Rect::new(0, 0, 5, 1);
            let mut buf = Buffer::empty(area);
            draw(&line, None, Fit::Cut(0), area, Style::default(), &mut buf);
            on_screen(&buf).remove(0)
        };
        assert_eq!(shown(["\"", "\u{301}abc"]), "\"\u{301}abc ");
        // What would make the character before it wider must not cover the next.
        assert_eq!(shown(["\u{2601}", "\u{fe0f}ab"]), "\u{2601}ab  ");
        assert_eq!(
            shown(["\u{1f468}", "\u{200d}\u{1f4bb}"]),
            "\u{1f468}\u{1f4bb} "
        );
    }
}
