//! What `revu pr` shows when the current branch has no pull request: the list from
//! `requests.rs`, to choose one from. A link pasted here opens too. Loading runs
//! beside the list, so it always answers to keys.

use std::io::{IsTerminal, Write};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::time::{Duration, SystemTime};

use anyhow::{anyhow, Result};

use crate::app::{
    init_review_terminal, install_mouse_cleanup_panic_hook, keep_terminal_safe,
    register_termination_signals, restore_review_terminal, wait_for_input, Input,
};
use crate::blame::relative_age;
use crate::comments::printable;
use crate::config::ConfigOverrides;
use crate::forge::PrRef;
use crate::render::wrap_words;
use crate::requests::{Request, Requests};
use crate::source::{load_pr, Loaded};
use crate::tui::crossterm::event::{
    self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use crate::tui::layout::Rect;
use crate::tui::style::{Modifier, Style, Stylize};
use crate::tui::text::{Line, Span};
use crate::tui::widgets::Paragraph;
use crate::tui::{DefaultTerminal, Frame};

const KEYS: &str = " Enter opens · paste a link to open it · r reload · q quit ";
const AUTHOR_WIDTH: usize = 20;

/// Print the list, or let the user choose from it when there is a terminal.
pub fn run(overrides: &ConfigOverrides) -> Result<()> {
    if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
        let text = as_text(&Requests::load()?);
        let _ = std::io::stdout().write_all(text.as_bytes());
        return Ok(());
    }
    install_mouse_cleanup_panic_hook();
    let mut picker = Picker::default();
    loop {
        let chosen = choose(&mut picker);
        restore_review_terminal();
        let Some((label, loaded)) = chosen? else {
            return Ok(());
        };
        picker.message = loaded
            .review(overrides)
            .err()
            .map(|error| format!("{label}: {error:#}"));
    }
}

/// Run `work` on its own thread.
fn spawn<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Job<T> {
    let (sender, receiver) = channel();
    std::thread::spawn(move || sender.send(work()));
    receiver
}

type Job<T> = Receiver<Result<T>>;

/// What a job has come to, once it ends.
fn ended<T>(job: &Job<T>) -> Option<Result<T>> {
    match job.try_recv() {
        Ok(result) => Some(result),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err(anyhow!("loading stopped unexpectedly"))),
    }
}

/// Show the list until the user opens a request, or quits (`None`).
fn choose(picker: &mut Picker) -> Result<Option<(String, Loaded)>> {
    let signal = register_termination_signals()?;
    let mut terminal = init_review_terminal();
    // Also after a review, which may have taken one off the list.
    let mut listing = Some(spawn(Requests::load));
    let mut opening: Option<(String, Job<Loaded>)> = None;
    loop {
        if signal.load(Ordering::Relaxed) != 0 {
            return Ok(None);
        }
        if let Some(result) = listing.as_ref().and_then(ended) {
            listing = None;
            match result {
                Ok(requests) => picker.show(requests),
                // Leave the reason in the terminal, where it can be copied.
                Err(error) if picker.requests.is_none() => return Err(error),
                Err(error) => picker.message = Some(format!("{error:#}")),
            }
        }
        if let Some(result) = opening.as_ref().and_then(|(_, job)| ended(job)) {
            let (label, _) = opening.take().expect("it was just read");
            match result {
                Ok(loaded) => return Ok(Some((label, loaded))),
                Err(error) => picker.message = Some(format!("{label}: {error:#}")),
            }
        }
        let status = match (&opening, &listing) {
            (Some((label, _)), _) => format!(" Opening {label}... (Esc cancels) "),
            (None, Some(_)) => " Loading... ".to_string(),
            (None, None) => KEYS.to_string(),
        };
        draw(&mut terminal, picker, &status)?;
        let busy = listing.is_some() || opening.is_some();
        let tick = Duration::from_millis(if busy { 50 } else { 500 });
        match wait_for_input(tick)? {
            Input::Ready => {}
            Input::None => continue,
            Input::Closed => return Ok(None),
        }
        match picker.answer(&event::read()?) {
            Answer::Open(label, which) => {
                opening = Some((label, spawn(move || load_pr(which))));
            }
            Answer::Reload if listing.is_none() => listing = Some(spawn(Requests::load)),
            Answer::Cancel if opening.is_some() => opening = None,
            Answer::Cancel | Answer::Quit => return Ok(None),
            Answer::Reload | Answer::Nothing => {}
        }
    }
}

fn draw(terminal: &mut DefaultTerminal, picker: &mut Picker, status: &str) -> Result<()> {
    terminal.draw(|frame| {
        picker.draw(frame, status, now());
        keep_terminal_safe(frame.buffer_mut());
    })?;
    Ok(())
}

fn now() -> i64 {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs() as i64)
}

enum Answer {
    Open(String, PrRef),
    Reload,
    /// Stop opening, else quit.
    Cancel,
    Quit,
    Nothing,
}

/// One row of the list.
enum Row<'a> {
    Heading(&'static str),
    Request(usize, &'a Request),
    Text(&'static str),
}

#[derive(Default)]
struct Picker {
    /// `None` until they are loaded.
    requests: Option<Requests>,
    /// Counts through both sections.
    selected: usize,
    /// The first row on screen.
    top: usize,
    /// The request on each row of the screen.
    on_screen: Vec<Option<usize>>,
    message: Option<String>,
}

impl Picker {
    fn all(&self) -> Vec<&Request> {
        let requests = self.requests.iter();
        let sections = requests.flat_map(Requests::sections);
        sections.flat_map(|(_, requests)| requests).collect()
    }

    /// Take a new list, and stay on the same request if it is still there.
    fn show(&mut self, requests: Requests) {
        let selected = self.all().get(self.selected).map(|r| r.link.clone());
        self.requests = Some(requests);
        let all = self.all();
        let found = all.iter().position(|r| Some(&r.link) == selected.as_ref());
        let last = all.len().saturating_sub(1);
        self.selected = found.unwrap_or(self.selected.min(last));
    }

    fn rows(&self) -> Vec<Row<'_>> {
        let mut rows = Vec::new();
        let mut count = 0;
        let Some(requests) = &self.requests else {
            return rows;
        };
        for (heading, requests) in requests.sections() {
            if !rows.is_empty() {
                rows.push(Row::Text(""));
            }
            rows.push(Row::Heading(heading));
            if requests.is_empty() {
                rows.push(Row::Text("  none"));
            }
            for request in requests {
                rows.push(Row::Request(count, request));
                count += 1;
            }
        }
        rows
    }

    fn answer(&mut self, event: &Event) -> Answer {
        let last = self.all().len().saturating_sub(1);
        match event {
            Event::Paste(text) => return self.open_link(text),
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollDown => self.selected = (self.selected + 1).min(last),
                MouseEventKind::ScrollUp => self.selected = self.selected.saturating_sub(1),
                MouseEventKind::Down(MouseButton::Left) => {
                    let row = self.on_screen.get(usize::from(mouse.row));
                    if let Some(&Some(request)) = row {
                        self.selected = request;
                        return self.open();
                    }
                }
                _ => {}
            },
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                self.message = None;
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Char('c') if control => return Answer::Quit,
                    _ if control => {}
                    KeyCode::Char('q') => return Answer::Quit,
                    KeyCode::Esc => return Answer::Cancel,
                    KeyCode::Char('r') => return Answer::Reload,
                    KeyCode::Enter => return self.open(),
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.selected = (self.selected + 1).min(last);
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.selected = self.selected.saturating_sub(1);
                    }
                    KeyCode::PageDown | KeyCode::Char(' ') => {
                        self.selected = (self.selected + self.on_screen.len()).min(last);
                    }
                    KeyCode::PageUp | KeyCode::Char('b') => {
                        self.selected = self.selected.saturating_sub(self.on_screen.len());
                    }
                    KeyCode::Home | KeyCode::Char('g') => self.selected = 0,
                    KeyCode::End | KeyCode::Char('G') => self.selected = last,
                    _ => {}
                }
            }
            _ => {}
        }
        Answer::Nothing
    }

    fn open(&mut self) -> Answer {
        self.message = None;
        let request = self.all().get(self.selected).map(|&r| r.clone());
        request.map_or(Answer::Nothing, |request| {
            Answer::Open(request.name(), request.reference())
        })
    }

    fn open_link(&mut self, text: &str) -> Answer {
        self.message = None;
        match text.parse::<PrRef>() {
            Ok(which) => Answer::Open(which.to_string(), which),
            Err(error) => {
                let start: String = printable(text.trim()).chars().take(60).collect();
                self.message = Some(format!("`{start}` is {error}"));
                Answer::Nothing
            }
        }
    }

    fn draw(&mut self, frame: &mut Frame, status: &str, now: i64) {
        let area = frame.area();
        let width = usize::from(area.width);
        let notes = self.requests.iter().flat_map(|r| &r.notes).cloned();
        let mut below: Vec<Line> = notes
            .chain(self.message.clone())
            .flat_map(|text| {
                let lines = text.lines().map(printable).collect::<Vec<_>>();
                let lines = lines.iter().flat_map(|l| wrap_words(l, width.max(3) - 2));
                lines.take(6).collect::<Vec<_>>()
            })
            .map(|text| Line::from(format!(" {text}")).bold())
            .collect();
        below.truncate(usize::from(area.height) / 2);
        below.push(Line::from(status.to_string()).reversed());
        let height = usize::from(area.height).saturating_sub(below.len());

        let rows = self.rows();
        let name_width = self.all().iter().map(|r| columns(&r.name())).max();
        let name_width = name_width.unwrap_or(0).min(width / 3);
        let is_selected = |row: &Row| matches!(row, Row::Request(at, _) if *at == self.selected);
        let selected = rows.iter().position(is_selected).unwrap_or(0);
        // The heading above the first request is worth seeing too.
        let first = if self.selected == 0 { 0 } else { selected };
        let top = self
            .top
            .min(first)
            .max((selected + 1).saturating_sub(height));
        let shown = rows.iter().skip(top).take(height);
        let on_screen = shown.clone().map(|row| match row {
            Row::Request(at, _) => Some(*at),
            _ => None,
        });
        let on_screen = on_screen.collect();
        let lines = shown.map(|row| match row {
            Row::Heading(text) => Line::from(format!(" {text}")).bold(),
            Row::Text(text) => Line::from(*text).dim(),
            Row::Request(at, request) => {
                let line = request_line(request, name_width, width, now);
                if *at == self.selected {
                    line.style(Style::default().add_modifier(Modifier::REVERSED))
                } else {
                    line
                }
            }
        });
        let list = Paragraph::new(lines.collect::<Vec<_>>());
        let split = area.height - (below.len() as u16).min(area.height);
        frame.render_widget(
            list,
            Rect {
                height: split,
                ..area
            },
        );
        let bottom = Rect {
            y: area.y + split,
            height: area.height - split,
            ..area
        };
        frame.render_widget(Paragraph::new(below), bottom);
        (self.top, self.on_screen) = (top, on_screen);
    }
}

fn columns(text: &str) -> usize {
    Span::raw(text).width()
}

/// `text` in exactly `width` columns. A cut is marked.
fn fit(text: &str, width: usize, keep_end: bool) -> String {
    let mut cut = text.to_string();
    if columns(text) > width {
        while !cut.is_empty() && columns(&cut) + 1 > width {
            if keep_end {
                cut.remove(0);
            } else {
                cut.pop();
            }
        }
        cut = match keep_end {
            _ if width == 0 => cut,
            true => format!("…{cut}"),
            false => format!("{cut}…"),
        };
    }
    let missing = width.saturating_sub(columns(&cut));
    cut + &" ".repeat(missing)
}

fn request_line(request: &Request, name: usize, width: usize, now: i64) -> Line<'static> {
    let author = columns(&request.author).min(AUTHOR_WIDTH);
    let author = fit(&request.author, author, false);
    let draft = if request.draft { "draft  " } else { "" };
    let age = match request.updated {
        0 => String::new(),
        time => relative_age(time, now),
    };
    let about = format!("{draft}@{author}  {age:>4} ");
    let title = width.saturating_sub(name + 5 + columns(&about));
    Line::from(vec![
        Span::raw(format!("  {} ", fit(&request.name(), name, true))),
        Span::raw(fit(&request.title.replace('\t', " "), title, false)),
        Span::raw(format!("  {about}")).dim(),
    ])
}

/// The list for a pipe, or an agent.
fn as_text(requests: &Requests) -> String {
    let mut text = String::new();
    for (heading, requests) in requests.sections() {
        text.push_str(&format!("{heading}:\n"));
        if requests.is_empty() {
            text.push_str("  none\n");
        }
        for request in requests {
            let draft = if request.draft { " (draft)" } else { "" };
            let Request { title, author, .. } = request;
            let name = request.name();
            text.push_str(&format!("  {name}  {title}{draft}  @{author}\n"));
        }
    }
    for note in &requests.notes {
        text.push_str(&format!("({note})\n"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::backend::TestBackend;
    use crate::tui::crossterm::event::{KeyEvent, MouseEvent};
    use crate::tui::Terminal;

    fn request(path: &str, number: u64, title: &str) -> Request {
        let url = format!("https://git.corp.test/{path}/-/merge_requests/{number}");
        let time = Some("2026-12-29T10:00:00Z");
        let mut request = Request::new(&url, Some(title), Some("dana"), false, time).unwrap();
        request.here = path == "team/app";
        request
    }

    fn picker(open: usize) -> Picker {
        let mut picker = Picker::default();
        let open = (1..=open).map(|n| request("team/app", n as u64, "Bump the chart"));
        picker.show(Requests {
            waiting: vec![request("ops/tf", 7, "Resize the node pool"), {
                let mut draft = request("team/app", 90, "Cache the build in the pipeline");
                draft.draft = true;
                draft
            }],
            open: Some(open.collect()),
            notes: Vec::new(),
        });
        picker
    }

    fn screen(picker: &mut Picker, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let now = 1_798_538_400 + 3 * 3600;
        terminal
            .draw(|frame| picker.draw(frame, KEYS, now))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row = |y| (0..width).map(|x| buffer[(x, y)].symbol()).collect();
        let rows = (0..height).map(row);
        rows.map(|row: String| row.trim_end().to_string()).collect()
    }

    fn press(picker: &mut Picker, key: KeyCode) -> Answer {
        picker.answer(&Event::Key(KeyEvent::new(key, KeyModifiers::NONE)))
    }

    #[test]
    fn the_list_shows_what_waits_first() {
        let screen = screen(&mut picker(1), 70, 9);
        assert_eq!(
            screen,
            [
                " Waiting for your review",
                "  ops/tf!7 Resize the node pool                           @dana    3h",
                "  !90      Cache the build in the pipeline         draft  @dana    3h",
                "",
                " Others open in this repository",
                "  !1       Bump the chart                                 @dana    3h",
                "",
                "",
                KEYS.trim_end(),
            ]
        );
    }

    #[test]
    fn long_names_are_cut_with_a_mark_and_hide_nothing() {
        let mut picker = picker(0);
        let requests = picker.requests.as_mut().unwrap();
        requests.waiting[0].title = "漢字".repeat(60);
        requests.waiting[0].author = "a".repeat(250);
        requests.waiting[1].link.repo.path = "deep/".repeat(40) + "app";
        requests.waiting[1].here = false;
        let screen = screen(&mut picker, 60, 9);
        assert!(
            screen[1].contains("漢 …") || screen[1].contains("字 …"),
            "{screen:?}"
        );
        assert!(
            screen[1].ends_with("@aaaaaaaaaaaaaaaaaaa…    3h"),
            "{screen:?}"
        );
        assert!(screen[2].starts_with("  …"), "{screen:?}");
        assert!(screen[2].contains("app!90 "), "{screen:?}");
        assert!(screen[4].ends_with("none") || screen[5].ends_with("none"));
    }

    #[test]
    fn keys_and_the_mouse_open_a_request() {
        let mut picker = picker(30);
        assert_eq!(screen(&mut picker, 80, 10).len(), 10);
        let opened = |answer| match answer {
            Answer::Open(label, which) => (label, which.to_string()),
            _ => panic!("nothing was opened"),
        };
        let link = "https://git.corp.test/ops/tf/-/merge_requests/7";
        let first = ("ops/tf!7".to_string(), link.to_string());
        assert_eq!(opened(press(&mut picker, KeyCode::Enter)), first);
        press(&mut picker, KeyCode::Down);
        let second = ("!90".to_string(), "90".to_string());
        assert_eq!(opened(press(&mut picker, KeyCode::Enter)), second);

        press(&mut picker, KeyCode::Char('G'));
        assert!(screen(&mut picker, 80, 10)[8].contains("!30 "));
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 3,
            row: 7,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(opened(picker.answer(&click)).0, "!29");
        press(&mut picker, KeyCode::Char('g'));
        assert!(screen(&mut picker, 80, 10)[0].contains("Waiting"));
    }

    #[test]
    fn a_pasted_link_opens_and_other_text_is_explained() {
        let mut picker = picker(0);
        let link = "https://github.com/acme/app/pull/3/files#diff-1";
        let Answer::Open(_, which) = picker.answer(&Event::Paste(format!(" {link}\n"))) else {
            panic!("the link did not open");
        };
        assert_eq!(which.to_string(), "https://github.com/acme/app/pull/3");
        picker.answer(&Event::Paste("rm \x1b[2J -rf\nhello".into()));
        let text = screen(&mut picker, 80, 10).join("\n");
        assert!(text.contains("`rm [2J -rf hello` is not a number or a link"));
    }

    #[test]
    fn a_new_list_keeps_the_selection() {
        let mut shown = picker(3);
        shown.selected = 3;
        let mut fresh = picker(3).requests.unwrap();
        fresh.waiting.remove(0);
        shown.show(fresh);
        assert_eq!(shown.all()[shown.selected].name(), "!2");
        shown.show(Requests::default());
        assert!(matches!(press(&mut shown, KeyCode::Enter), Answer::Nothing));
    }

    #[test]
    fn the_list_as_text() {
        let text = as_text(picker(1).requests.as_ref().unwrap());
        assert!(text.contains("  !90  Cache the build in the pipeline (draft)  @dana\n"));
    }
}
