//! Terminal setup and the interactive review loop shared by every command that
//! shows a diff (via [`review_text`]).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::IsTerminal;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use crate::tui::crossterm::cursor::Show;
use crate::tui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use crate::tui::crossterm::execute;
use crate::tui::layout::{Constraint, Layout, Rect};
use crate::tui::style::{Color, Modifier, Style};
use crate::tui::text::{Line, Span};
use crate::tui::widgets::{Block, Borders, Clear, Paragraph};
use crate::tui::{DefaultTerminal, Frame};
use anyhow::{anyhow, bail, Context, Result};

use crate::agent;
use crate::cells::{self, Fit};
use crate::comments::{
    self, count_label, new_lines, printable, printable_lines, Anchor, Comment, Comments, LinePos,
    Suggestion,
};
use crate::config::{Config, ConfigOverrides, SetInFile};
use crate::diff::{
    parse_unified_diff_colored, reveal_invisible, DiffLine, DiffModel, FileDiff, FileStatus,
    LineKind,
};
use crate::expand;
use crate::fold::{file_fold_id, file_folds, fold_at_cursor, gap_hunk, stay_open, FoldId};
use crate::forge::{Forge, PullRequest, Verdict};
use crate::highlight::Highlighter;
use crate::live::DiffSource;
use crate::osc;
use crate::overview::{self, Overview};
use crate::render::{
    comment_rows, file_at_offset, file_summaries, highlight_file, render_layout, separator_at,
    split_cell_width, FileSummary, LayoutMode, LineRow, RenderOptions,
};
use crate::search::{Match, Search};
use crate::source::{BlameSide, ReviewTarget};
use crate::state::ViewState;
use crate::store::Store;
use crate::theme::{self, resolve_theme, Theme};
use crate::vcs::git::GitAdapter;
use crate::vcs::VcsAdapter;
use crate::worddiff::compute_word_emphasis;

/// Re-fetches the diff text from its original source on demand (the `r` reload
/// key). `None` for sources that cannot be re-fetched, like piped stdin.
///
/// Shared and thread-safe so live refresh can run it off the UI thread.
pub type ReloadFn = Arc<dyn Fn() -> Result<String> + Send + Sync>;

/// What is known about the diff besides its text.
#[derive(Debug, Default)]
pub struct ReviewContext {
    pub repo_root: Option<PathBuf>,
    pub editor_target: Option<PathBuf>,
    /// Where blame reads the diff's new side. `None` when git has no such version.
    pub blame: Option<BlameSide>,
    /// Where to keep the comments. `None` keeps them for this session only.
    pub saved: Option<ReviewTarget>,
    /// The pull request under review, to submit the comments to.
    pub pr: Option<PullRequest>,
}

/// Parse unified diff text into the renderable model: the ANSI-aware parse plus
/// intra-line word emphasis. Shared by the initial load and every reload so they
/// build the model identically.
pub fn build_model(diff_text: &str) -> DiffModel {
    // The colored parser is ANSI-aware (for git's `--color-moved` output) but
    // behaves identically to the plain parser on zero-ANSI input, so it safely
    // handles arbitrary pager/patch stdin too.
    let mut model = parse_unified_diff_colored(diff_text);
    reveal_invisible(&mut model);
    compute_word_emphasis(&mut model);
    model
}

/// The lines of a file, prepared as [`build_model`] prepares those of a diff.
pub fn whole_file(text: &str) -> Vec<DiffLine> {
    if text.is_empty() {
        return Vec::new();
    }
    let lines: Vec<&str> = text
        .strip_suffix('\n')
        .unwrap_or(text)
        .split('\n')
        .collect();
    let count = lines.len();
    let mut diff = format!("diff --git a/a b/a\n@@ -1,{count} +1,{count} @@\n");
    for line in lines {
        diff.push_str(&format!(" {line}\n"));
    }
    let mut hunks = build_model(&diff).files.into_iter().flat_map(|f| f.hunks);
    hunks.next().map(|hunk| hunk.lines).unwrap_or_default()
}

/// Add to a model what the diff's text does not say.
pub fn apply_context(model: &mut DiffModel, context: &ReviewContext) {
    if context.pr.is_some() {
        expand::mark(model);
    }
    if model.files.len() == 1 {
        if let Some(path) = &context.editor_target {
            let file = &mut model.files[0];
            file.path = path.to_string_lossy().into_owned();
            file.path_bytes = path_bytes(path);
            // `git difftool` compares temporary files, whose names say nothing.
            file.meta.old_path = None;
        }
    }
}

/// Cycle the layout mode for the `m` key: `auto -> split -> stack -> vertical
/// -> auto`. `unified` is an alias for `stack`; any unrecognized value resets to
/// `auto`. Pure, so the cycle order is unit-testable.
fn next_layout_mode(mode: &str) -> String {
    match mode {
        "auto" => "split",
        "split" => "stack",
        "stack" | "unified" => "vertical",
        _ => "auto",
    }
    .to_string()
}

/// The compare-before-rebuild decision for a live re-fetch: rebuild the model
/// only when the freshly fetched text differs from what is on screen, else do
/// nothing. Returning `None` on no change is what keeps an idle poll cheap AND
/// gates the live blame refetch — blame is refreshed only inside the `Some`
/// (changed) branch, so an unchanged diff never re-runs `git blame`. Pulled out
/// of `run_loop` so this rule is unit-testable in isolation.
fn apply_live_fetch(current_text: &str, fetched: &str) -> Option<DiffModel> {
    if fetched == current_text {
        None
    } else {
        Some(build_model(fetched))
    }
}

fn selected_theme(theme: Theme, transparent_background: bool) -> Theme {
    if transparent_background {
        theme.into_transparent()
    } else {
        theme
    }
}

fn initial_live_enabled(
    source: DiffSource,
    configured: bool,
    explicit_override: bool,
    has_reload: bool,
) -> bool {
    let policy = source.live_policy();
    configured && has_reload && (policy.default_on || (explicit_override && policy.toggleable))
}

/// Start with the view the last review ended with, except for what a config file
/// or a flag sets.
fn apply_saved_view_state(
    opts: &mut RenderOptions,
    wrap: &mut bool,
    state: Option<ViewState>,
    set_in_file: SetInFile,
    overrides: &ConfigOverrides,
) {
    let Some(state) = state else { return };
    if !set_in_file.line_numbers && overrides.line_numbers.is_none() {
        opts.line_numbers = state.line_numbers;
    }
    if !set_in_file.hunk_headers && overrides.hunk_headers.is_none() {
        opts.hunk_headers = state.hunk_headers;
    }
    if !set_in_file.wrap_lines && overrides.wrap_lines.is_none() {
        *wrap = state.wrap_lines;
    }
    opts.context_collapsed = state.context_collapsed;
}

/// Parse unified diff text and review it interactively. Shared by every command
/// that shows a diff, so there is a single render-loop path. `overrides` are the
/// CLI display flags. `reload`, when set, re-fetches the diff for the `r` key;
/// `None` disables reload (piped stdin).
pub fn review_text(
    diff_text: &str,
    overrides: &ConfigOverrides,
    reload: Option<ReloadFn>,
    source: DiffSource,
    context: ReviewContext,
) -> Result<()> {
    if !std::io::stdout().is_terminal() {
        bail!("output is not a terminal; to pipe a diff, use git directly");
    }
    let mut model = build_model(diff_text);
    apply_context(&mut model, &context);

    // Resolve config first (this can fail cleanly on malformed TOML, before the
    // terminal is touched). It seeds the initial toggles; a saved state.json then
    // decides the ones that neither a config file nor a flag sets.
    let config = Config::load(overrides)?;

    // Resolve the active theme from config + the detected terminal background.
    // This too fails cleanly (unknown theme name, invalid custom-theme hex)
    // before the terminal is touched. The highlighter is then built on the
    // theme's bundled syntect theme; rebuilding the syntax/theme sets is
    // expensive, so it is created once here and swapped only on a live theme
    // change.
    let theme = resolve_theme(&config, theme::terminal_is_dark())?;
    // Honor `transparent_background`: drop the add/remove row tints so the
    // terminal's own background shows through (foreground +/- colors remain).
    let theme = selected_theme(theme, config.transparent_background);
    let highlighter = Highlighter::with_theme(&theme.syntect_theme, &theme.syntax_overrides);
    let mut opts = RenderOptions {
        line_numbers: config.line_numbers,
        hunk_headers: config.hunk_headers,
        // No config key for context collapse — it is a view-state-only toggle.
        context_collapsed: false,
        // The effective layout is resolved per frame in `run_loop` from the
        // config `mode` string + terminal width; this seed is overwritten there.
        mode: LayoutMode::Stack,
    };
    let mut wrap = config.wrap_lines;
    apply_saved_view_state(
        &mut opts,
        &mut wrap,
        ViewState::load(),
        config.set_in_file,
        overrides,
    );

    // When the diff arrives on a pipe (e.g. git's pager), stdin is not the
    // terminal, so crossterm has nothing to read key events from. Reopen the
    // controlling tty onto fd 0 before initializing the UI.
    #[cfg(unix)]
    if !std::io::stdin().is_terminal() {
        reopen_controlling_tty()?;
    }

    install_mouse_cleanup_panic_hook();
    let termination_signal = register_termination_signals()?;
    let mut terminal = init_review_terminal();
    let mut comments = open_comments(&context, &model);
    comments.flag_reviewed(&mut model);
    let result = run_loop(
        &mut terminal,
        &mut model,
        &mut comments,
        highlighter,
        theme,
        opts,
        wrap,
        config.mode,
        reload,
        source,
        context,
        diff_text.to_string(),
        config.live,
        overrides.live.is_some(),
        config.live_interval_ms,
        config.transparent_background,
        config.set_in_file,
        Arc::clone(&termination_signal),
    );
    restore_review_terminal();
    // However the review ended, hand over the comments: they exist nowhere else.
    let delivered = deliver_comments(&mut comments, &model, overrides.comments.as_deref());
    #[cfg(unix)]
    {
        let signal = termination_signal.load(Ordering::Relaxed);
        if signal != 0 {
            signal_hook::low_level::emulate_default_handler(signal as i32)?;
        }
    }
    result.and(delivered)
}

/// The saved comments on this diff, or a review that lasts as long as this
/// session when the diff has no repository to keep it in.
fn open_comments(context: &ReviewContext, model: &DiffModel) -> Comments {
    let git_dir = || {
        let adapter = context.repo_root.as_deref().map(GitAdapter::at);
        adapter.unwrap_or_default().git_dir().ok()
    };
    match (
        &context.saved,
        context.saved.as_ref().and_then(|_| git_dir()),
    ) {
        (Some(target), Some(git_dir)) => {
            let ReviewTarget { key, args, partial } = target.clone();
            Comments::open(Store::new(&git_dir), key, args, partial, model)
        }
        _ => Comments::default(),
    }
}

/// Finish the review: hand the comments to the waiting agent, or save them to
/// `file`, or print them. Printing is best-effort: after SIGHUP the terminal may
/// be gone.
fn deliver_comments(comments: &mut Comments, model: &DiffModel, file: Option<&Path>) -> Result<()> {
    use std::io::Write;

    let waiting = comments.agent_is_waiting();
    let sent = comments.send(model);
    comments.clear_answered(model);
    let mut stdout = std::io::stdout();
    if let Some(file) = file {
        let unread = comments.undelivered();
        let text = comments::export(unread.iter());
        let saved = std::fs::write(file, &text);
        if saved.is_ok() {
            // Whoever reads the file has them; an agent need not get them twice.
            if !waiting {
                comments.mark_delivered(model);
            }
            let count = count_label(unread.len());
            let _ = writeln!(stdout, "{count} saved to {}", file.display());
            return Ok(());
        }
        let _ = stdout.write_all(text.as_bytes());
        return saved.with_context(|| format!("cannot save comments to {}", file.display()));
    }
    if waiting {
        let count = count_label(sent.len());
        let _ = writeln!(stdout, "{count} sent to your agent");
        return Ok(());
    }
    let _ = stdout.write_all(comments::export(sent.iter()).as_bytes());
    if comments.is_saved() && !sent.is_empty() {
        let _ = writeln!(
            stdout,
            "\nTo hand these to a coding agent, tell it: run `revu ask`"
        );
    }
    Ok(())
}

pub fn install_mouse_cleanup_panic_hook() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = write_input_modes_disable(std::io::stdout());
            previous(info);
        }));
    });
}

#[cfg(unix)]
pub fn register_termination_signals() -> Result<Arc<AtomicUsize>> {
    use signal_hook::consts::{SIGHUP, SIGTERM};

    let signal = Arc::new(AtomicUsize::new(0));
    signal_hook::flag::register_usize(SIGTERM, Arc::clone(&signal), SIGTERM as usize)?;
    signal_hook::flag::register_usize(SIGHUP, Arc::clone(&signal), SIGHUP as usize)?;
    let mut signals = signal_hook::iterator::Signals::new([SIGTERM, SIGHUP])?;
    std::thread::spawn(move || {
        let Some(signal) = signals.forever().next() else {
            return;
        };
        // The review ends by itself within one tick. If it still waits for input
        // by then, crossterm is stuck, and nothing else would end the process.
        loop {
            std::thread::sleep(Duration::from_secs(2));
            if WAITING_FOR_INPUT.load(Ordering::Relaxed) {
                let _ = signal_hook::low_level::emulate_default_handler(signal);
            }
        }
    });
    Ok(signal)
}

/// Set while crossterm looks for input, which takes one tick at most.
static WAITING_FOR_INPUT: AtomicBool = AtomicBool::new(false);

pub enum Input {
    Ready,
    /// Nothing within the time given.
    None,
    /// The terminal is gone.
    Closed,
}

/// Wait for a key, the mouse, or a resize.
///
/// Once its terminal is gone, crossterm 0.29 reads the end of input over and over
/// and never returns, on a full CPU core. So the wait happens here, and crossterm
/// is only asked when it can answer.
pub fn wait_for_input(timeout: Duration) -> Result<Input> {
    // It may hold more than one event from its last read.
    #[cfg(unix)]
    let timeout = {
        use rustix::event::{poll, PollFd, PollFlags, Timespec};

        let stdin = std::io::stdin();
        let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
        let closed = |flags: PollFlags| {
            flags.intersects(PollFlags::HUP | PollFlags::ERR)
                || (!flags.is_empty() && !stdin.is_terminal())
        };
        // Look, without waiting, before crossterm does.
        let _ = poll(&mut fds, Some(&Timespec::default()));
        if closed(fds[0].revents()) {
            return Ok(Input::Closed);
        }
        if poll_crossterm(Duration::ZERO)? {
            return Ok(Input::Ready);
        }
        // A resize or another signal interrupts this, which is as good as a tick.
        let _ = poll(&mut fds, Timespec::try_from(timeout).ok().as_ref());
        let flags = fds[0].revents();
        if closed(flags) {
            return Ok(Input::Closed);
        }
        if flags.contains(PollFlags::NVAL) {
            // This kind of terminal cannot be watched here.
            timeout
        } else {
            Duration::ZERO
        }
    };
    Ok(if poll_crossterm(timeout)? {
        Input::Ready
    } else {
        Input::None
    })
}

fn poll_crossterm(timeout: Duration) -> Result<bool> {
    WAITING_FOR_INPUT.store(true, Ordering::Relaxed);
    let ready = event::poll(timeout);
    WAITING_FOR_INPUT.store(false, Ordering::Relaxed);
    Ok(ready?)
}

#[cfg(not(unix))]
pub fn register_termination_signals() -> Result<Arc<AtomicUsize>> {
    Ok(Arc::new(AtomicUsize::new(0)))
}

/// Enter the review UI: ratatui's alternate screen + raw mode, plus mouse
/// capture so the wheel scrolls the diff. Capture routes mouse events to the
/// app, so the terminal's own click-drag text selection is suspended while
/// reviewing (most terminals still select on Shift+drag).
///
/// The panic hook ratatui installs restores the screen, but leaves mouse capture and
/// bracketed paste on. [`install_mouse_cleanup_panic_hook`] turns them off.
pub fn init_review_terminal() -> DefaultTerminal {
    let terminal = crate::tui::init();
    // Best-effort: a terminal that rejects mouse capture just won't wheel-scroll;
    // the keyboard path is unaffected.
    let _ = execute!(std::io::stdout(), EnableMouseCapture);
    // Pasted text arrives as one event. As key presses, a line break in it would
    // end a comment and the rest would run as commands.
    let _ = execute!(std::io::stdout(), EnableBracketedPaste);
    terminal
}

/// Leave the review UI: disable mouse capture and bracketed paste, show the cursor, then restore the
/// normal screen and cooked mode, handing the terminal back clean to the shell, `$EDITOR`, or
/// the exiting process. Mirrors [`init_review_terminal`].
///
/// ratatui only shows the cursor when its `Terminal` is dropped. That is too late
/// for an editor or a Ctrl-Z, and never happens when a signal ends the process.
pub fn restore_review_terminal() {
    let _ = write_input_modes_disable(std::io::stdout());
    let _ = execute!(std::io::stdout(), Show);
    // `restore` prints an error, and that panics once the terminal is gone.
    let _ = crate::tui::try_restore();
}

fn write_input_modes_disable(mut writer: impl std::io::Write) -> std::io::Result<()> {
    execute!(writer, DisableMouseCapture, DisableBracketedPaste)
}

/// Redirect the terminal onto stdin (fd 0) so the interactive loop can read key
/// events even when the diff was piped in. Uses rustix (no libc).
#[cfg(unix)]
fn reopen_controlling_tty() -> Result<()> {
    use std::fs::OpenOptions;

    let path = terminal_path();
    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("failed to open {} for input", path.display()))?;
    // dup2 makes fd 0 an independent handle on the tty; dropping `tty`
    // afterwards closes only the extra fd, leaving fd 0 valid.
    rustix::stdio::dup2_stdin(&tty).context("failed to redirect the terminal onto stdin")?;
    Ok(())
}

/// The terminal's device file. macOS cannot wait for input on the `/dev/tty`
/// alias (kqueue rejects it), so there we use the real device behind stdout.
#[cfg(unix)]
fn terminal_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    if let Ok(name) = rustix::fs::getpath(std::io::stdout()) {
        return path_from_bytes(name.as_bytes(), "");
    }
    PathBuf::from("/dev/tty")
}

/// Preferred sidebar width in columns (border + content). The sidebar is
/// hidden when the terminal is too narrow to leave room for the main view.
const SIDEBAR_W: u16 = 28;
const BLAME_W: u16 = 18;

fn diff_content_width(main_width: u16, blame_on: bool, wrap: bool, has_blame_rows: bool) -> u16 {
    if blame_on && !wrap && has_blame_rows && main_width > BLAME_W + 10 {
        main_width.saturating_sub(BLAME_W)
    } else {
        main_width
    }
}

/// Run `fetch` on its own thread; the result arrives on the returned channel.
/// Dropping the channel abandons the fetch.
fn spawn_fetch(fetch: &ReloadFn) -> Receiver<Result<String>> {
    let (sender, receiver) = mpsc::channel();
    let fetch = Arc::clone(fetch);
    std::thread::spawn(move || {
        let _ = sender.send(fetch());
    });
    receiver
}

/// Largest file to load around a diff, in bytes. Laying one out takes seconds for
/// each megabyte, and revu does not react meanwhile.
const FILE_MAX: usize = 1_000_000;

/// Files of a pull request that are being loaded, to show more than its diff.
struct PendingFiles {
    paths: Vec<String>,
    texts: Receiver<Vec<Result<String>>>,
    open: Open,
}

/// Which folds to open in them. One that hides a comment opens anyway.
#[derive(Clone, Copy, PartialEq)]
enum Open {
    /// The one above this hunk, or below the last one.
    Gap(usize),
    All,
    Discussed,
}

impl PendingFiles {
    fn load(pr: &PullRequest, paths: Vec<String>, open: Open) -> Self {
        let (sender, texts) = mpsc::channel();
        let (pr, wanted) = (pr.clone(), paths.clone());
        std::thread::spawn(move || {
            let _ = sender.send(pr.files(&wanted));
        });
        Self { paths, texts, open }
    }

    /// Show the files in full, and let `marks` follow their lines. Returns what
    /// went wrong, if anything did.
    fn show(
        self,
        texts: Vec<Result<String>>,
        model: &mut DiffModel,
        comments: &mut Comments,
        folds: &mut HashSet<FoldId>,
        mut marks: [&mut Option<LinePos>; 2],
    ) -> Option<String> {
        let mut problem = None;
        let mut total = 0;
        // Each file, and how many lines its last hunk had before those below it.
        let mut filled = Vec::new();
        for (path, text) in self.paths.iter().zip(texts) {
            let wanted = |file: &FileDiff| file.left_out && file.path == *path;
            let Some(index) = model.files.iter().position(wanted) else {
                continue;
            };
            let file = &mut model.files[index];
            let shown = file.hunks.last().map_or(0, |hunk| hunk.lines.len());
            let small = |text: String| {
                let size = if self.open == Open::Discussed {
                    // Others can comment, so they must not decide how long it takes.
                    total += text.len();
                    total
                } else {
                    text.len()
                };
                if size > FILE_MAX {
                    bail!("too large to show in full; e opens your copy in an editor");
                }
                Ok(text)
            };
            let text = text.and_then(small);
            match text.and_then(|text| expand::fill(file, whole_file(&text))) {
                Ok(added) => {
                    for pos in marks.iter_mut().filter_map(|mark| mark.as_mut()) {
                        if pos.file == index {
                            pos.line += added[pos.hunk];
                        }
                    }
                    filled.push((index, shown + added.last().unwrap_or(&0)));
                }
                Err(error) => {
                    let error = printable(&format!("{error:#}"));
                    problem = Some(format!(" {} did not load: {error} ", printable(path)));
                }
            }
        }
        comments.relocate(model);
        for (file, end) in filled {
            let hunks = &model.files[file].hunks;
            for (hunk, fold) in file_folds(hunks, file) {
                let asked = match self.open {
                    Open::All => true,
                    Open::Gap(gap) if gap == hunks.len() => hunk + 1 == gap && fold.end > end,
                    Open::Gap(gap) => gap == hunk && fold.start == 0,
                    Open::Discussed => false,
                };
                let mut lines = (fold.start..fold.end).map(|line| LinePos { file, hunk, line });
                if asked || lines.any(|pos| comments.is_discussed(pos)) {
                    folds.insert(fold.id);
                }
            }
        }
        problem
    }
}

/// Load what a pull request says besides its diff, on another thread.
fn spawn_overview(pr: &PullRequest) -> Receiver<Overview> {
    let (sender, receiver) = mpsc::channel();
    let pr = pr.clone();
    std::thread::spawn(move || {
        let _ = sender.send(pr.overview());
    });
    receiver
}

/// Open or close a fold. Lines that a pull request's diff leaves out have to be
/// loaded first. Returns a message for the reader.
fn toggle_fold(
    expanded: &mut HashSet<FoldId>,
    id: FoldId,
    pr: Option<&PullRequest>,
    model: &DiffModel,
    pending: &mut Option<PendingFiles>,
) -> Option<String> {
    if let (Some(hunk), Some(pr)) = (gap_hunk(id), pr) {
        if pending.is_none() {
            let paths = vec![model.files[id.file].path.clone()];
            *pending = Some(PendingFiles::load(pr, paths, Open::Gap(hunk)));
        }
        return Some(LOADING.to_string());
    }
    if !expanded.insert(id) {
        expanded.remove(&id);
    }
    None
}

const LOADING: &str = " loading… ";

/// How long a live refresh may look for the opened folds. Keys wait meanwhile.
const FOLLOW_FOLDS: Duration = Duration::from_millis(100);

/// Carry expanded folds over to a refreshed model, in which a file may have another
/// index and other folds.
fn remap_folds(expanded: &HashSet<FoldId>, old: &DiffModel, new: &DiffModel) -> HashSet<FoldId> {
    let new_index: HashMap<&str, usize> = new
        .files
        .iter()
        .enumerate()
        .map(|(index, file)| (file.path.as_str(), index))
        .collect();
    let in_panel = |id: &&FoldId| id.file == overview::PANEL;
    let mut open: HashSet<FoldId> = expanded.iter().filter(in_panel).copied().collect();
    let files: HashSet<usize> = expanded.iter().map(|id| id.file).collect();
    let deadline = Instant::now() + FOLLOW_FOLDS;
    for before in files {
        let Some(file) = old.files.get(before) else {
            continue;
        };
        if let Some(&after) = new_index.get(file.path.as_str()) {
            let (before, after) = ((before, file), (after, &new.files[after]));
            open.extend(stay_open(expanded, before, after, deadline));
        }
    }
    open
}

#[derive(Debug, Default)]
struct VisualRows {
    starts: Vec<usize>,
    total: usize,
    width: u16,
    wrap: bool,
}

impl VisualRows {
    fn build(lines: &[Line<'static>], line_rows: &[LineRow], width: u16, wrap: bool) -> Self {
        let width = width.max(1);
        let mut starts = Vec::with_capacity(lines.len());
        let mut total = 0;
        for (row, line) in lines.iter().enumerate() {
            starts.push(total);
            total += if wrap {
                cells::wrapped_height(line, separator_at(line_rows, row), width)
            } else {
                1
            };
        }
        Self {
            starts,
            total,
            width,
            wrap,
        }
    }

    fn logical_at(&self, visual: usize) -> (usize, usize) {
        if self.starts.is_empty() {
            return (0, 0);
        }
        let logical = self
            .starts
            .partition_point(|&start| start <= visual)
            .saturating_sub(1)
            .min(self.starts.len() - 1);
        (logical, visual.saturating_sub(self.starts[logical]))
    }

    fn visual_start(&self, logical: usize) -> usize {
        self.starts.get(logical).copied().unwrap_or(self.total)
    }

    fn map_starts(&self, logical: &[usize]) -> Vec<usize> {
        logical.iter().map(|&row| self.visual_start(row)).collect()
    }
}

/// Minimum main-content width (columns) at which `--mode auto` switches from the
/// unified (stack) view to the side-by-side (split) view. Below this a split
/// would give each side ~55 cols or fewer, which is too cramped for code; above
/// it, two columns read comfortably.
const AUTO_SPLIT_MIN: u16 = 120;

/// Resolve the configured mode string + current main-content width into the
/// concrete layout the renderer needs. `auto` (and any unrecognized value)
/// picks split once the width reaches [`AUTO_SPLIT_MIN`], else stack — this is
/// re-evaluated every frame so a terminal resize flips the layout live.
fn effective_mode(mode: &str, width: u16) -> LayoutMode {
    match mode {
        "split" => LayoutMode::Split,
        "stack" | "unified" => LayoutMode::Stack,
        "vertical" => LayoutMode::Vertical,
        _ => {
            if width >= AUTO_SPLIT_MIN {
                LayoutMode::Split
            } else {
                LayoutMode::Stack
            }
        }
    }
}

/// The main-content width for a given terminal width: the full width, minus the
/// sidebar when it is visible and there is room for it (mirrors the split in
/// [`draw_review`]). Used to size split columns and drive `auto` selection.
fn main_content_width(term_width: u16, sidebar_visible: bool) -> u16 {
    if sidebar_visible && term_width >= SIDEBAR_W + 20 {
        term_width - SIDEBAR_W
    } else {
        term_width
    }
}

/// The interactive review loop. Owns the diff model + highlighter + render
/// options so display toggles can RE-RENDER the lines in place (rather than
/// re-running the whole pipeline). Persists the final toggle state to
/// `state.json` on quit.
// ponytail: distinct loop inputs (terminal, model, the four view-state values,
// mode, reload, blame flag, the diff source + its current text, and the live
// enable + interval) — all genuinely separate; bundling them into a struct would
// be artificial indirection, so the lint is allowed here rather than worked around.
#[allow(clippy::too_many_arguments)]
fn run_loop(
    terminal: &mut DefaultTerminal,
    model: &mut DiffModel,
    comments: &mut Comments,
    mut highlighter: Highlighter,
    mut theme: Theme,
    mut opts: RenderOptions,
    mut wrap: bool,
    mut mode: String,
    reload: Option<ReloadFn>,
    source: DiffSource,
    context: ReviewContext,
    mut current_text: String,
    live_default: bool,
    live_explicit: bool,
    live_interval_ms: u64,
    transparent_background: bool,
    set_in_file: SetInFile,
    termination_signal: Arc<AtomicUsize>,
) -> Result<()> {
    let mut file_count = model.files.len();
    // Blame gutter (`B`): off until toggled; `blame_cache` maps a file index to
    // its `git blame`, fetched lazily on first toggle and reused. `blame_now`
    // stamps the relative ages.
    let mut blame_on = false;
    let mut blame_cache: HashMap<usize, Vec<crate::blame::BlameLine>> = HashMap::new();
    let blame_now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // The curated catalog the theme selector cycles through. The active theme's
    // index seeds the selector cursor (or 0 when a custom theme isn't in it).
    let catalog = theme::catalog();
    let mut show_theme_selector = false;
    let mut theme_cursor = catalog
        .iter()
        .position(|t| t.name == theme.name)
        .unwrap_or(0);
    // Rendered lines are (re)built lazily inside the loop: the first iteration
    // always renders, and thereafter only when the effective layout mode, the
    // split column width, or a display toggle changes.
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut visual_rows = VisualRows::default();
    // Plain text of each rendered line, rebuilt alongside `lines`, for search.
    let mut line_texts: Vec<String> = Vec::new();
    let mut file_starts: Vec<usize> = Vec::new();
    // Row where each hunk begins, for `{`/`}` navigation; rebuilt with `lines`.
    let mut hunk_starts: Vec<usize> = Vec::new();
    // Row -> FoldId for the fold bars in the current render, ascending by row.
    // Rebuilt every render alongside `lines`; the `o`/Enter toggle reads it.
    let mut fold_bars: Vec<(usize, FoldId)> = Vec::new();
    // Row -> (file index, new-side line) for the blame gutter, rebuilt per render.
    let mut blame_keys: HashMap<usize, (usize, usize)> = HashMap::new();
    // The rows showing a diff line, where the comment cursor can stand.
    let mut line_rows: Vec<LineRow> = Vec::new();
    // The line cursor (`a` or a click), for commenting. `on_removed` is the side
    // it prefers where the split layout shows two lines in one row.
    let mut cursor: Option<LinePos> = None;
    let mut on_removed = false;
    // Where `v` started a range of lines; it ends at the cursor.
    let mut range_start: Option<LinePos> = None;
    // Scroll the cursor's line and its comment into view on the next frame.
    let mut reveal_cursor = false;
    let mut started = false;
    // The comment being typed, while its prompt is open. It is for the cursor's
    // line unless `on_whole` is set, which makes it one on the whole change.
    let mut comment_input: Option<String> = None;
    let mut on_whole = false;
    // The highlighted choice while the menu for sending a PR review is open.
    let mut send_menu: Option<usize> = None;
    // Whether an agent is waiting for this review, looked up now and then.
    let mut agent_waiting = false;
    let mut agent_checked: Option<Instant> = None;
    // The folds the user has expanded. Empty = every fold collapsed (the default
    // view). A render toggle (like the display toggles) re-renders when it changes.
    let mut expanded_folds: HashSet<FoldId> = HashSet::new();
    let mut summaries = file_summaries(model);
    let mut offset: usize = 0;
    let mut show_help = false;
    let mut help_scroll: u16 = 0;
    // Which files' rows in `lines` are syntax-colored. A render lays everything
    // out plain; files are colored as they come on screen.
    let mut painted: Vec<bool> = Vec::new();
    // The widest text in a whole row, and in a cell of the split layout. They bound
    // horizontal scrolling.
    let mut widest_row: usize = 0;
    let mut widest_cell: usize = 0;
    // Where to return after a live refresh: a file and the rows below its start.
    let mut keep_place: Option<(String, usize)> = None;
    // Offsets when `/` was pressed: searches run forward from there, Esc returns.
    let mut search_origin: (usize, usize) = (0, 0);
    // Sidebar starts visible. The active file is DERIVED from the scroll offset
    // every frame (see `file_at_offset`), so plain scrolling moves through files
    // and the sidebar/status follow automatically — there is no separately-held
    // selection to drift out of sync.
    let mut sidebar_visible = true;
    // Render cache: the mode/width the current `lines` were built for, plus a
    // dirty flag set by display toggles. `None` mode forces the first render.
    let mut cur_mode: Option<LayoutMode> = None;
    let mut cur_width: u16 = 0;
    let mut needs_render = true;
    // Horizontal scroll offset (columns) for the left/right arrows when not
    // wrapping.
    let mut h_offset: usize = 0;
    const H_STEP: usize = 8;
    // Active search over the rendered lines (matches + cursor), or `None`. While
    // `search_input` is `Some`, the user is live-typing a query in the prompt;
    // each keystroke recomputes `search` so highlights and the counter update.
    let mut search: Option<Search> = None;
    let mut search_input: Option<String> = None;
    // Scroll the current match into view on the next frame.
    let mut reveal_match = false;
    // Mouse drag-selection (line granularity): `drag_anchor` is the line the
    // press started on; `selection` is the inclusive line range to highlight;
    // `notice` is the transient "copied N lines" status after release.
    let mut drag_anchor: Option<usize> = None;
    // Whether a Drag event has occurred since the last press — a plain click
    // (no drag) must not copy.
    let mut dragged = false;
    let mut selection: Option<(usize, usize)> = None;
    // One-shot message (a copy, an editor failure), cleared by the next key.
    let mut notice: Option<String> = None;
    let mut reload_notice: Option<String> = None;

    // Live auto-refresh: poll the reload source on an interval and rebuild only
    // when the diff text actually changed. On by default for sources whose
    // policy says so (working-tree, staged), unless config/`--no-live` disables
    // it; the `L` key toggles it at runtime for any toggleable source. The
    // cadence comes from config (`live_interval_ms`).
    let live_policy = source.live_policy();
    let mut live_on = initial_live_enabled(source, live_default, live_explicit, reload.is_some());
    let live_interval = Duration::from_millis(live_interval_ms);
    let mut last_fetch = Instant::now();
    // A live fetch running on another thread, so a slow git never blocks input.
    let mut pending_fetch: Option<Receiver<Result<String>>> = None;
    // The pull request's description and discussion, which load beside the review.
    let mut pending_overview = context.pr.as_ref().map(spawn_overview);
    // Files that a comment needs are asked for by themselves, but only once.
    let mut pending_files: Option<PendingFiles> = None;
    let mut asked: HashSet<String> = HashSet::new();
    if let Some(pr) = &context.pr {
        let loading = "loading its description, checks, and comments…";
        comments.overview = Some(Overview::noting(pr.label(), loading));
    }

    loop {
        if termination_signal.load(Ordering::Relaxed) != 0 {
            break;
        }
        if agent_checked.is_none_or(|at| at.elapsed() >= AGENT_POLL) {
            agent_checked = Some(Instant::now());
            comments.announce();
            let waited = std::mem::replace(&mut agent_waiting, comments.agent_is_waiting());
            // The agent is back, so "sent to your agent" is old news.
            if agent_waiting && !waited {
                notice = None;
            }
            if comments.sync(model) {
                comments.flag_reviewed(model);
                summaries = file_summaries(model);
                keep_place = place_of(model, &file_starts, &visual_rows, offset);
                needs_render = true;
            }
        }
        if let Some(problem) = comments.take_problem() {
            notice = Some(format!(" comments last for this session only: {problem} "));
        }
        // Resolve the effective layout from the configured mode + live width so a
        // resize (which changes the width here) re-evaluates `auto` and split
        // column sizing without any extra event.
        let term_size = terminal.size()?;
        let term_width = term_size.width;
        let main_width = main_content_width(term_width, sidebar_visible);
        let eff_mode = effective_mode(&mode, main_width);
        // Rebuild lines only when something that affects them changed: a toggle
        // (needs_render), the layout mode, or — for the width-dependent layouts
        // (split's columns, vertical's full-width cells + rule, wrapped comments) —
        // the width.
        let width_dependent =
            matches!(eff_mode, LayoutMode::Split | LayoutMode::Vertical) || !comments.is_empty();
        if needs_render
            || cur_mode != Some(eff_mode)
            || (width_dependent && main_width != cur_width)
        {
            opts.mode = eff_mode;
            let r = render_layout(
                model,
                &highlighter,
                &theme,
                &opts,
                &expanded_folds,
                comments,
                main_width,
            );
            lines = r.lines;
            line_texts = lines.iter().map(line_plain_text).collect();
            file_starts = r.file_starts;
            hunk_starts = r.hunk_starts;
            fold_bars = r.fold_bars;
            blame_keys = r.blame_keys;
            line_rows = r.line_rows;
            painted = vec![false; file_starts.len()];
            (widest_row, widest_cell) = (0, 0);
            for (row, text) in line_texts.iter().enumerate() {
                let separator = separator_at(&line_rows, row);
                let widest = match separator {
                    Some(_) => &mut widest_cell,
                    None => &mut widest_row,
                };
                *widest = (*widest).max(cells::widest_cell(text, separator));
            }
            cur_mode = Some(eff_mode);
            cur_width = main_width;
            needs_render = false;
            // A re-render can shift line indices (folds, toggled gutters), so
            // recompute an active search against the new text to keep matches
            // valid.
            if let Some(s) = &search {
                search = Some(s.refreshed(&line_texts));
            }
            visual_rows.starts.clear();
        }

        if visual_rows.starts.len() != lines.len()
            || visual_rows.width != main_width
            || visual_rows.wrap != wrap
        {
            visual_rows = VisualRows::build(&lines, &line_rows, main_width, wrap);
        }

        // After a live refresh, stay on the same file even if files above it
        // appeared, vanished, or changed length.
        if let Some((path, below)) = keep_place.take() {
            if let Some(file) = model.files.iter().position(|f| f.path == path) {
                offset = visual_rows.visual_start(file_starts[file]) + below;
            }
        }

        // Start at the agent's first finding: that is what there is to answer.
        if !std::mem::replace(&mut started, true) {
            let finding = |pos| comments.at(pos).any(Comment::is_finding);
            if let Some((pos, removed)) = next_comment(finding, &line_rows, None, 0, false) {
                cursor = Some(pos);
                on_removed = removed;
                reveal_cursor = true;
            }
        }

        let total = visual_rows.total;
        // Plain scrolling stops when the last line reaches the bottom. Jumps may
        // go further, so a short file or hunk near the end can still be selected.
        let view_h = term_size.height.saturating_sub(1) as usize;
        let max_offset = total.saturating_sub(view_h);
        let last_jump = file_starts.last().max(hunk_starts.last());
        let jump_max = last_jump.map_or(max_offset, |&row| {
            max_offset.max(visual_rows.visual_start(row))
        });
        let has_blame_rows = eff_mode == LayoutMode::Stack && !blame_keys.is_empty();
        let content_width = diff_content_width(main_width, blame_on, wrap, has_blame_rows);
        let h_max = widest_row
            .saturating_sub(content_width.into())
            .max(widest_cell.saturating_sub(split_cell_width(main_width)));
        if std::mem::take(&mut reveal_match) {
            if let Some(found) = search.as_ref().and_then(Search::current_match) {
                offset = visual_rows.visual_start(found.line).min(max_offset);
                h_offset = if wrap {
                    0
                } else {
                    let text = &line_texts[found.line];
                    let separator = separator_at(&line_rows, found.line);
                    let found = found.start..found.end;
                    cells::scroll_to(text, separator, found, content_width).min(h_max)
                };
            }
        }
        offset = offset.min(jump_max);
        if let Some(pos) = cursor {
            // A resize must not push the line being commented on out of view.
            if std::mem::take(&mut reveal_cursor) || comment_input.is_some() {
                if let Some(line) = line_rows.iter().find(|line| line.shows(pos)) {
                    let rows = 1 + comment_rows(comments, line, &theme, main_width).len();
                    // The prompt covers the last rows when it has several lines.
                    let typed = comment_input.as_deref();
                    let typed = typed.map_or(0, |text| typed_rows(text, term_width).len());
                    let view_h = view_h.saturating_sub(typed.min(view_h / 2));
                    offset = offset_showing(line.row, rows, &visual_rows, offset, view_h);
                }
            }
            cursor = cursor_in_view(pos, on_removed, &line_rows, &visual_rows, offset, view_h);
        }
        let (logical_offset, _) = visual_rows.logical_at(offset);
        // Derive the active file from the current scroll offset so the sidebar
        // highlight and the "file X/Y" status follow scrolling for free.
        let active_file = file_at_offset(&file_starts, logical_offset);
        for file in active_file..file_starts.len() {
            let start = file_starts[file];
            if start > logical_offset + view_h {
                break;
            }
            if !std::mem::replace(&mut painted[file], true) {
                let rows = highlight_file(
                    model,
                    file,
                    &highlighter,
                    &theme,
                    &opts,
                    &expanded_folds,
                    comments,
                    main_width,
                );
                for (line, row) in lines[start..].iter_mut().zip(rows) {
                    *line = row;
                }
            }
        }
        // Status line for the search prompt / counter, shown in place of the
        // normal status bar while typing a query or with a search active.
        let cursor_label = cursor
            .and_then(|pos| Anchor::new(model, pos))
            .map(|anchor| match range_start {
                Some(_) => format!("lines to {}", anchor.label()),
                None => anchor.label(),
            });
        let prompt_pos = cursor.filter(|_| !on_whole);
        let mut prompt_above = Vec::new();
        let search_status = match (&comment_input, &cursor_label) {
            (Some(text), label) => {
                let place = match label {
                    Some(label) if !on_whole => label,
                    _ => "the whole change",
                };
                let replying = match prompt_pos {
                    Some(pos) => comments.at(pos).next(),
                    None => comments.whole().next(),
                };
                let replying = replying.is_some_and(|comment| !comment.is_editable());
                let action = if replying { "Reply on" } else { "Comment on" };
                let (above, prompt) = comment_prompt(action, place, text, term_width);
                prompt_above = above;
                prompt_above.drain(..prompt_above.len().saturating_sub(view_h / 2));
                Some(prompt)
            }
            _ => search_status_text(search_input.as_deref(), search.as_ref()),
        };
        let cursor_hint =
            cursor_label.map(
                |label| match cursor.and_then(|pos| comments.at(pos).next()) {
                    _ if range_start.is_some() => {
                        format!(" {label}  j/k extend  Enter comment  E edit  Esc one line ")
                    }
                    Some(comment) if comment.suggestion.is_some() && comment.is_editable() => {
                        format!(" {label}  E change edit  Enter add words  x delete it  Esc done ")
                    }
                    Some(comment) if comment.is_editable() => {
                        format!(" {label}  Enter edit comment  E edit  x delete it  Esc done ")
                    }
                    Some(comment) if comment.is_finding() => {
                        let left = comments.findings().0;
                        format!(
                            " {label}  f fix it  x dismiss  Enter reply  . next  ({left} left) "
                        )
                    }
                    Some(_) => format!(" {label}  Enter reply  x delete thread  Esc done "),
                    None => format!(
                        " {label}  j/k move  Enter comment  E edit  v more lines  Esc done "
                    ),
                },
            );
        let mut cursor_cells = Vec::new();
        if let (Some(pos), Some(start)) = (cursor, range_start) {
            let covered = start.min(pos)..=start.max(pos);
            for line in &line_rows {
                let sides = [Some(line.pos), line.removed];
                if sides.iter().flatten().any(|side| covered.contains(side)) {
                    cursor_cells.push((line.row, 0..usize::MAX));
                }
            }
        } else if let Some(pos) = cursor {
            if let Some(line) = line_rows.iter().find(|line| line.shows(pos)) {
                let covered = match (line.removed, line.separator) {
                    (Some(removed), Some(separator)) if removed == pos => 0..separator,
                    (Some(_), Some(separator)) => separator + 1..usize::MAX,
                    _ => 0..usize::MAX,
                };
                cursor_cells.push((line.row, covered));
            }
        }
        let (search_matches, search_current): (&[Match], Option<Match>) = match &search {
            Some(s) => (&s.matches, s.current_match()),
            None => (&[], None),
        };
        let view = ReviewFrame {
            lines: &lines,
            line_rows: &line_rows,
            summaries: &summaries,
            opts: &opts,
            theme: &theme,
            file_count,
            selected_file: active_file,
            offset,
            h_offset,
            total,
            visual_rows: &visual_rows,
            wrap,
            sidebar_visible,
            show_help,
            help_scroll,
            show_theme_selector,
            catalog: &catalog,
            theme_cursor,
            search_matches,
            search_current,
            search_status,
            prompt_above: &prompt_above,
            selection,
            notice: notice.clone(),
            reload_notice: reload_notice.clone().or(cursor_hint),
            cursor: cursor_cells,
            comment_count: comments.written(),
            findings: comments.findings(),
            reviewed_count: model.files.iter().filter(|file| file.reviewed).count(),
            agent_waiting,
            send_menu: context.pr.as_ref().map(|pr| pr.forge).zip(send_menu),
            blame_on,
            blame_cache: &blame_cache,
            blame_keys: &blame_keys,
            blame_now,
            live_on,
            live_toggleable: live_policy.toggleable,
        };
        terminal.draw(|frame| {
            draw_review(frame, &view);
            keep_terminal_safe(frame.buffer_mut());
        })?;

        let page = view_h.saturating_sub(2).max(1);

        // Live auto-refresh, gated on its interval so we never spawn git more
        // than once per interval. Compare-before-rebuild: only rebuild when the
        // text actually changed, so an idle diff costs one cheap `git diff` and
        // no flicker. View-state (offset, h_offset, folds, search) is preserved
        // across the rebuild; the offset is re-clamped above each frame, and an
        // active search is re-validated in the render block (needs_render).
        // Best-effort: a fetch error is swallowed and retried next interval, so
        // a mid-save/rebase hiccup never crashes or blanks the view.
        // Held back while a comment is typed, so its line cannot move or vanish.
        let typing = comment_input.is_some();
        if live_on && !typing && pending_fetch.is_none() && last_fetch.elapsed() >= live_interval {
            pending_fetch = reload.as_ref().map(spawn_fetch);
        }
        let arrived = pending_fetch.as_ref().filter(|_| !typing);
        let fetched = match arrived.map(Receiver::try_recv) {
            None | Some(Err(TryRecvError::Empty)) => None,
            Some(Ok(result)) => Some(result),
            Some(Err(TryRecvError::Disconnected)) => {
                Some(Err(anyhow!("the refresh stopped unexpectedly")))
            }
        };
        if let Some(result) = fetched {
            pending_fetch = None;
            last_fetch = Instant::now();
            match result {
                Ok(text) => {
                    reload_notice = None;
                    // `apply_live_fetch` returns the rebuilt model only when the
                    // text changed; an unchanged diff skips the whole block (no
                    // rebuild, no `git blame`, no flicker).
                    if let Some(mut new_model) = apply_live_fetch(&current_text, &text) {
                        apply_context(&mut new_model, &context);
                        current_text = text;
                        // Content changed, so a live blame gutter is now stale.
                        if blame_on {
                            blame_cache =
                                refresh_blame_scoped(model, &new_model, &blame_cache, &context);
                        }
                        keep_place = place_of(model, &file_starts, &visual_rows, offset);
                        expanded_folds = remap_folds(&expanded_folds, model, &new_model);
                        let follow = |pos| Anchor::new(model, pos)?.locate(&new_model);
                        cursor = cursor.and_then(follow).map(|(pos, _)| pos);
                        range_start = None;
                        comments.relocate(&new_model);
                        *model = new_model;
                        comments.flag_reviewed(model);
                        summaries = file_summaries(model);
                        file_count = model.files.len();
                        drag_anchor = None;
                        selection = None;
                        dragged = false;
                        needs_render = true;
                        continue;
                    }
                }
                Err(error) => reload_notice = Some(format!("reload failed: {error}")),
            }
        }

        let loaded = pending_overview.as_ref().map(Receiver::try_recv);
        if let Some(Ok(overview)) = loaded {
            pending_overview = None;
            // At the very top, the reader is reading this.
            if offset > 0 || cursor.is_some() {
                keep_place = place_of(model, &file_starts, &visual_rows, offset);
            }
            comments.overview = Some(overview);
            comments.relocate(model);
            needs_render = true;
            continue;
        }

        let texts = pending_files.as_ref().map(|files| files.texts.try_recv());
        if let Some(Ok(texts)) = texts {
            let files = pending_files.take().expect("it was just read");
            let marks = [&mut cursor, &mut range_start];
            keep_place = place_of(model, &file_starts, &visual_rows, offset);
            notice = files.show(texts, model, comments, &mut expanded_folds, marks);
            needs_render = true;
            continue;
        }
        if let (Some(pr), None) = (&context.pr, &pending_files) {
            let mut paths = comments.files_left_out(model);
            paths.retain(|path| asked.insert(path.clone()));
            if !paths.is_empty() {
                pending_files = Some(PendingFiles::load(pr, paths, Open::Discussed));
            }
        }

        let loading =
            pending_fetch.is_some() || pending_overview.is_some() || pending_files.is_some();
        let tick = if loading { 50 } else { 250 };
        match wait_for_input(Duration::from_millis(tick))? {
            Input::Ready => {}
            Input::None => continue,
            Input::Closed => break,
        }
        let ev = event::read()?;
        // Mouse: the wheel scrolls; a left-button drag selects whole lines and
        // copies them to the clipboard (OSC 52) on release. Both are inert while
        // an overlay (help / theme selector / search prompt) is open. A plain
        // click selects a sidebar file, toggles a fold bar, or puts the comment
        // cursor on a line. The main view's
        // top is row 0, so a body row maps to line `offset + row`.
        if let Event::Mouse(me) = &ev {
            let prompting =
                search_input.is_some() || comment_input.is_some() || send_menu.is_some();
            if !show_theme_selector && !show_help && !prompting {
                let in_sidebar = main_width < term_width && me.column < SIDEBAR_W;
                // Clamp a body row to a valid line index (rows >= view_h are the
                // status bar).
                let line_at = |row: u16| {
                    let r = (row as usize).min(view_h.saturating_sub(1));
                    visual_rows
                        .logical_at(offset + r)
                        .0
                        .min(lines.len().saturating_sub(1))
                };
                match me.kind {
                    MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                        if let Some(n) = wheel_scroll(me.kind, offset, WHEEL_LINES, max_offset) {
                            offset = n;
                        }
                    }
                    MouseEventKind::Down(MouseButton::Left) if in_sidebar => {
                        let clicked = sidebar_file_at(me.row, view_h, active_file, summaries.len());
                        if let Some(file) = clicked {
                            offset = visual_rows.visual_start(file_starts[file]);
                        }
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        notice = None;
                        let row = me.row as usize;
                        // Below the diff there is nothing to click.
                        if row < view_h && offset + row < total {
                            let l = line_at(me.row);
                            drag_anchor = Some(l);
                            dragged = false;
                            selection = (!wrap).then_some((l, l));
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        if let Some(a) = drag_anchor {
                            dragged = true;
                            // Drag-select is line-granular and unreliable while
                            // wrapping (one line spans several rows), so it does
                            // nothing then.
                            selection = (!wrap).then_some((a, line_at(me.row)));
                        }
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        let was_dragging = drag_anchor.take().is_some();
                        // Only an actual drag copies — a plain click must not
                        // silently clobber the clipboard.
                        if was_dragging && !dragged {
                            let row = line_at(me.row);
                            if let Ok(bar) = fold_bars.binary_search_by_key(&row, |bar| bar.0) {
                                let (id, pr) = (fold_bars[bar].1, context.pr.as_ref());
                                let folds = &mut expanded_folds;
                                notice = toggle_fold(folds, id, pr, model, &mut pending_files);
                                needs_render = true;
                            } else if let Ok(at) = line_rows.binary_search_by_key(&row, |l| l.row) {
                                let column = me.column.saturating_sub(term_width - main_width);
                                on_removed = usize::from(column) < split_cell_width(main_width);
                                cursor = Some(line_on_side(&line_rows[at], on_removed));
                                range_start = None;
                            }
                        }
                        if was_dragging && dragged {
                            if let Some((s, e)) = selection {
                                let text = osc::selected_lines_text(&line_texts, s, e);
                                if !text.is_empty() {
                                    let _ = write_osc52_copy(&text);
                                    let n = s.max(e) - s.min(e) + 1;
                                    let plural = if n == 1 { "" } else { "s" };
                                    notice =
                                        Some(format!(" copied {n} line{plural} to clipboard "));
                                }
                            }
                        }
                        selection = None;
                    }
                    _ => {}
                }
            }
            continue;
        }
        if let Event::Paste(text) = &ev {
            if let Some(input) = comment_input.as_mut() {
                // Terminals paste a line break as Enter sends it.
                let text = text.replace("\r\n", "\n").replace('\r', "\n");
                input.push_str(&printable_lines(&text));
            } else if let Some(input) = search_input.as_mut() {
                input.push_str(&printable(text));
                let mut s = Search::new(input.clone(), &line_texts);
                s.seek(visual_rows.logical_at(search_origin.0).0);
                reveal_match = true;
                search = Some(s);
            }
            continue;
        }
        if let Event::Key(key) = ev {
            if key.kind != KeyEventKind::Press {
                continue;
            }
            // Any key dismisses a transient copy notice / lingering selection
            // and cancels an in-progress drag (e.g. toggling wrap mid-hold).
            notice = None;
            selection = None;
            drag_anchor = None;
            // Ctrl-C and Ctrl-Z work everywhere: no overlay may trap them. In raw
            // mode they arrive as key events rather than signals.
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                match key.code {
                    KeyCode::Char('c') => break,
                    // Suspend to the shell with the terminal restored, then resume
                    // into a fresh alternate screen.
                    #[cfg(unix)]
                    KeyCode::Char('z') => {
                        suspend_and_resume(terminal);
                        continue;
                    }
                    _ => {}
                }
            }
            // Help is longer than many terminals, so it scrolls.
            if show_help {
                let max = help_max_scroll(term_size.height);
                match key.code {
                    KeyCode::Esc | KeyCode::Char('?' | 'q') => show_help = false,
                    KeyCode::Down | KeyCode::Char('j') => help_scroll = (help_scroll + 1).min(max),
                    KeyCode::Up | KeyCode::Char('k') => help_scroll = help_scroll.saturating_sub(1),
                    KeyCode::PageDown | KeyCode::Char(' ') => {
                        help_scroll = (help_scroll + 10).min(max);
                    }
                    KeyCode::PageUp => help_scroll = help_scroll.saturating_sub(10),
                    _ => {}
                }
                continue;
            }
            // When the theme selector is open it captures navigation/confirm keys
            // so they don't also scroll the diff. Enter applies the highlighted
            // theme live (swap the palette + rebuild the highlighter on its
            // syntect theme, then re-render); Esc/`t` cancel.
            if show_theme_selector {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('t') | KeyCode::Char('q') => {
                        show_theme_selector = false;
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        theme_cursor = (theme_cursor + 1).min(catalog.len().saturating_sub(1));
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        theme_cursor = theme_cursor.saturating_sub(1);
                    }
                    KeyCode::Enter => {
                        theme =
                            selected_theme(catalog[theme_cursor].clone(), transparent_background);
                        highlighter =
                            Highlighter::with_theme(&theme.syntect_theme, &theme.syntax_overrides);
                        needs_render = true;
                        show_theme_selector = false;
                    }
                    _ => {}
                }
                continue;
            }
            if let (Some(choice), Some(pr)) = (send_menu, &context.pr) {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q' | 'S') => send_menu = None,
                    KeyCode::Down | KeyCode::Char('j') => {
                        send_menu = Some((choice + 1).min(SEND_CHOICES.len() - 1));
                    }
                    KeyCode::Up | KeyCode::Char('k') => send_menu = Some(choice.saturating_sub(1)),
                    KeyCode::Enter => {
                        send_menu = None;
                        notice = Some(match SEND_CHOICES[choice] {
                            None => send_to_agent(comments, model, agent_waiting),
                            Some(verdict) => {
                                let outcome = submit_review(pr, verdict, comments, model);
                                pending_overview = Some(spawn_overview(pr));
                                outcome
                            }
                        });
                        needs_render = true;
                    }
                    _ => {}
                }
                continue;
            }
            // While typing a search query the prompt captures every key so they
            // don't scroll the diff. Each edit live-recomputes the matches and
            // jumps to the first; Enter confirms (keeping the search for n/N),
            // Esc cancels and clears it.
            if search_input.is_some() {
                let mut recompute = false;
                match key.code {
                    KeyCode::Esc => {
                        search_input = None;
                        search = None;
                        (offset, h_offset) = search_origin;
                    }
                    KeyCode::Enter => {
                        search_input = None;
                    }
                    KeyCode::Backspace => {
                        if let Some(b) = search_input.as_mut() {
                            b.pop();
                        }
                        recompute = true;
                    }
                    KeyCode::Char(c) => {
                        if let Some(b) = search_input.as_mut() {
                            b.push(c);
                        }
                        recompute = true;
                    }
                    _ => {}
                }
                if recompute {
                    let q = search_input.clone().unwrap_or_default();
                    let mut s = Search::new(q, &line_texts);
                    s.seek(visual_rows.logical_at(search_origin.0).0);
                    reveal_match = true;
                    search = Some(s);
                }
                continue;
            }
            // Like the search prompt, the comment prompt takes every key.
            if let Some(input) = comment_input.as_mut() {
                match key.code {
                    KeyCode::Esc => comment_input = None,
                    // Terminals differ in which of these they can tell from Enter.
                    // Ctrl-J is a line break in all of them.
                    KeyCode::Enter if !key.modifiers.is_empty() => input.push('\n'),
                    KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        input.push('\n');
                    }
                    KeyCode::Enter => {
                        let text = comment_input.take().unwrap_or_default();
                        let pos = prompt_pos;
                        if on_whole || pos.is_some() {
                            let (start, end) = range_ends(range_start, pos);
                            comments.write(model, start, end, &text);
                            cursor = if on_whole { cursor } else { end };
                            range_start = None;
                            // The whole change's comments are at the top.
                            offset = if on_whole { 0 } else { offset };
                            needs_render = true;
                            reveal_cursor = !on_whole;
                        }
                    }
                    _ => edit_input(input, key.code, key.modifiers),
                }
                continue;
            }
            // The comment cursor takes the line-movement keys and Enter; every
            // other key keeps its meaning.
            if let Some(pos) = cursor {
                let step = match key.code {
                    KeyCode::Down | KeyCode::Char('j') => Some(1),
                    KeyCode::Up | KeyCode::Char('k') => Some(-1),
                    KeyCode::Left | KeyCode::Right if eff_mode == LayoutMode::Split => {
                        on_removed = key.code == KeyCode::Left;
                        Some(0)
                    }
                    _ => None,
                };
                if let Some(step) = step {
                    let next = step_cursor(pos, step, on_removed, &line_rows);
                    // A range stays inside its hunk, as its line numbers must.
                    let leaves =
                        |start: LinePos| (start.file, start.hunk) != (next.file, next.hunk);
                    if !range_start.is_some_and(leaves) {
                        cursor = Some(next);
                    }
                    reveal_cursor = true;
                    continue;
                }
                match key.code {
                    KeyCode::Enter | KeyCode::Char('a') => {
                        on_whole = false;
                        let (_, end) = range_ends(range_start, Some(pos));
                        let text = comments.editable_text(end).unwrap_or_default();
                        comment_input = Some(text.to_string());
                        continue;
                    }
                    KeyCode::Char('v') => {
                        range_start = match range_start {
                            Some(_) => None,
                            None => Some(pos),
                        };
                        continue;
                    }
                    KeyCode::Char('E') => {
                        let (start, end) = range_ends(range_start.take(), Some(pos));
                        let end = end.unwrap_or(pos);
                        notice = Some(suggest_edit(terminal, model, comments, start, end));
                        cursor = Some(end);
                        needs_render = true;
                        reveal_cursor = true;
                        continue;
                    }
                    // The usual answer to a finding, without typing it.
                    KeyCode::Char('f') => {
                        if comments.at(pos).next().is_some_and(|c| c.is_finding()) {
                            comments.write(model, None, Some(pos), "Fix this.");
                            needs_render = true;
                            reveal_cursor = true;
                        } else {
                            notice = Some(" no open finding on this line ".to_string());
                        }
                        continue;
                    }
                    KeyCode::Char('x') => {
                        if comments.remove(model, pos) {
                            notice = Some(" comment deleted ".to_string());
                            needs_render = true;
                        }
                        continue;
                    }
                    KeyCode::Esc => {
                        if range_start.take().is_none() {
                            cursor = None;
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            // Scroll + file/hunk navigation are pure offset math, extracted into
            // `scroll_offset` so they can be unit-tested. Handle them first;
            // every other key falls through to the match below.
            let visual_file_starts = visual_rows.map_starts(&file_starts);
            let visual_hunk_starts = visual_rows.map_starts(&hunk_starts);
            if let Some(new_offset) = scroll_offset(
                key.code,
                offset,
                page,
                max_offset,
                &visual_file_starts,
                &visual_hunk_starts,
            ) {
                offset = new_offset;
                continue;
            }
            // Horizontal scroll (left/right arrows) when not wrapping.
            if let Some(nh) = h_scroll_offset(key.code, h_offset, H_STEP, h_max, wrap) {
                h_offset = nh;
                continue;
            }
            match key.code {
                KeyCode::Char('q') => break,
                // Open the active file (derived from the scroll offset) in
                // $EDITOR. No-op when the diff has no files.
                KeyCode::Char('e') => {
                    if let Some(summary) = summaries.get(active_file) {
                        let path = review_path(&context, summary);
                        notice = if context.pr.is_some() && context.repo_root.is_none() {
                            Some(" its files are in another repository ".to_string())
                        } else if summary.status == FileStatus::Deleted {
                            Some(format!(" {} is deleted ", summary.path))
                        } else {
                            let end = file_starts.get(active_file + 1).copied();
                            let rows = logical_offset..end.unwrap_or(lines.len());
                            let line = rows.filter_map(|row| blame_keys.get(&row)).next();
                            open_in_editor(terminal, &path, line.map(|&(_, line)| line))
                        };
                    }
                }
                // Start commenting: put the cursor on the first change in view.
                // `v` starts a range of lines there too.
                KeyCode::Char('a' | 'v' | 'E') => {
                    cursor = first_cursor(model, &line_rows, &visual_rows, offset, view_h);
                    if cursor.is_some() {
                        range_start = cursor.filter(|_| key.code == KeyCode::Char('v'));
                        reveal_cursor = true;
                    } else {
                        notice = Some(" no line to comment on below ".to_string());
                    }
                }
                // Go to the next or previous comment, from either side.
                KeyCode::Char('.' | ',') => {
                    let back = key.code == KeyCode::Char(',');
                    let discussed = |pos| comments.is_discussed(pos);
                    match next_comment(discussed, &line_rows, cursor, logical_offset, back) {
                        Some((pos, removed)) => {
                            cursor = Some(pos);
                            on_removed = removed;
                            range_start = None;
                            reveal_cursor = true;
                        }
                        None => notice = Some(" no comments on the lines shown ".to_string()),
                    }
                }
                KeyCode::Char('F') => {
                    comments.toggle_findings();
                    notice = Some(match comments.findings() {
                        (0, _) => " your agent has no open findings ".to_string(),
                        (_, true) => " your agent's findings are hidden: F shows them ".to_string(),
                        (_, false) => " your agent's findings are shown ".to_string(),
                    });
                    keep_place = place_of(model, &file_starts, &visual_rows, offset);
                    needs_render = true;
                }
                KeyCode::Char('A') => {
                    on_whole = true;
                    let text = comments.editable_text(None).unwrap_or_default();
                    comment_input = Some(text.to_string());
                }
                // Send the comments without leaving. A pull request can also
                // take them as a review, so there it asks where they should go.
                KeyCode::Char('S') => {
                    if context.pr.is_some() {
                        send_menu = Some(usize::from(!agent_waiting));
                    } else {
                        notice = Some(send_to_agent(comments, model, agent_waiting));
                        needs_render = true;
                    }
                }
                // Mark the file reviewed, which folds it away, and go on to the
                // next one that is not.
                KeyCode::Char('R') if active_file < model.files.len() => {
                    comments.toggle_reviewed(model, active_file);
                    expanded_folds.remove(&file_fold_id(active_file));
                    summaries = file_summaries(model);
                    let done = model.files[active_file].reviewed;
                    let order = (active_file..model.files.len()).chain(0..active_file);
                    let next = order.into_iter().find(|&file| !model.files[file].reviewed);
                    let next = next.filter(|_| done).unwrap_or(active_file);
                    keep_place = Some((model.files[next].path.clone(), 0));
                    if model.files.iter().all(|file| file.reviewed) {
                        notice = Some(" every file is reviewed ".to_string());
                    }
                    needs_render = true;
                }
                KeyCode::Char('y') => {
                    notice = Some(if comments.written() == 0 {
                        " no comments to copy ".to_string()
                    } else {
                        let _ = write_osc52_copy(&comments.export());
                        format!(" copied {} to clipboard ", comments.count_label())
                    });
                }
                // Reload: re-fetch the diff from its source and rebuild the
                // model. A no-op when the source can't be re-fetched (piped
                // stdin -> `reload` is None) or the fetch errors (keep the
                // current view). Scroll resets to the top and search/folds clear,
                // since line indices and fold ids change with the new diff.
                KeyCode::Char('r') => {
                    if let Some(fetch) = &reload {
                        // Drop any poll in flight: its text predates this fetch.
                        pending_fetch = None;
                        match fetch() {
                            Ok(text) => {
                                reload_notice = None;
                                pending_overview = context.pr.as_ref().map(spawn_overview);
                                pending_files = None;
                                asked.clear();
                                *model = build_model(&text);
                                apply_context(model, &context);
                                comments.relocate(model);
                                comments.flag_reviewed(model);
                                cursor = None;
                                range_start = None;
                                // Track the reloaded text so the next live-poll's
                                // compare-before-rebuild sees it unchanged and skips
                                // a redundant fetch+rebuild right after `r`.
                                current_text = text;
                                summaries = file_summaries(model);
                                file_count = model.files.len();
                                offset = 0;
                                h_offset = 0;
                                expanded_folds.clear();
                                search = None;
                                drag_anchor = None;
                                selection = None;
                                dragged = false;
                                // The new model may have a different file set/order,
                                // so the old blame cache (keyed by file index) is
                                // stale — refetch against the new files when blame is
                                // on, else just drop it.
                                blame_cache = if blame_on {
                                    fetch_all_blame(&summaries, &context)
                                } else {
                                    HashMap::new()
                                };
                                needs_render = true;
                            }
                            Err(error) => {
                                reload_notice = Some(format!("reload failed: {error}"));
                            }
                        }
                    }
                }
                // Esc clears an active search first, then quits.
                KeyCode::Esc => {
                    if search.is_some() {
                        search = None;
                    } else {
                        break;
                    }
                }
                KeyCode::Char('?') => {
                    show_help = true;
                    help_scroll = 0;
                }
                // Open the incremental-search prompt (cleared of any prior search).
                KeyCode::Char('/') => {
                    search_input = Some(String::new());
                    search = None;
                    search_origin = (offset, h_offset);
                }
                // `n`/`N` step matches while a search is active; otherwise `n`
                // keeps its normal job of toggling the line-number gutter.
                KeyCode::Char('N') => {
                    if let Some(s) = search.as_mut().filter(|s| !s.is_empty()) {
                        s.prev();
                        reveal_match = true;
                    }
                }
                // Display toggles: flip the option and re-render the lines.
                // hunk-header / context toggles change line counts, so the
                // per-file offsets are refreshed alongside the lines.
                KeyCode::Char('n') => {
                    if let Some(s) = search.as_mut().filter(|s| !s.is_empty()) {
                        s.next();
                        reveal_match = true;
                    } else {
                        opts.line_numbers = !opts.line_numbers;
                        needs_render = true;
                    }
                }
                KeyCode::Char('w') => {
                    let logical = visual_rows.logical_at(offset).0;
                    wrap = !wrap;
                    visual_rows = VisualRows::build(&lines, &line_rows, main_width, wrap);
                    offset = visual_rows.visual_start(logical);
                }
                KeyCode::Char('H') => {
                    opts.hunk_headers = !opts.hunk_headers;
                    needs_render = true;
                }
                KeyCode::Char('c') => {
                    opts.context_collapsed = !opts.context_collapsed;
                    needs_render = true;
                }
                // Folds: toggle the first fold on screen (`o`/Enter),
                // expand all (`O`), or collapse all (`C`). `fold_bars` lists every
                // fold's bar row, so expand-all just inserts them all.
                KeyCode::Char('o') | KeyCode::Enter => {
                    let last_row = offset + view_h.saturating_sub(1);
                    let end = visual_rows.logical_at(last_row).0 + 1;
                    if let Some(id) = fold_at_cursor(&fold_bars, logical_offset, end) {
                        let (folds, pr) = (&mut expanded_folds, context.pr.as_ref());
                        notice = toggle_fold(folds, id, pr, model, &mut pending_files);
                        needs_render = true;
                    }
                }
                KeyCode::Char('O') => {
                    let gaps = fold_bars.iter().filter(|(_, id)| gap_hunk(*id).is_some());
                    let files: BTreeSet<usize> = gaps.map(|(_, id)| id.file).collect();
                    let folds = fold_bars.iter().map(|&(_, id)| id);
                    expanded_folds.extend(folds.filter(|&id| gap_hunk(id).is_none()));
                    // The files above grow too, so stay with this one.
                    keep_place = place_of(model, &file_starts, &visual_rows, offset);
                    if let (Some(pr), false) = (&context.pr, files.is_empty()) {
                        if pending_files.is_none() {
                            let path = |file: usize| model.files[file].path.clone();
                            let paths = files.into_iter().map(path).collect();
                            pending_files = Some(PendingFiles::load(pr, paths, Open::All));
                        }
                        notice = Some(LOADING.to_string());
                    }
                    needs_render = true;
                }
                KeyCode::Char('C') => {
                    expanded_folds.clear();
                    needs_render = true;
                }
                // Cycle the layout auto -> split -> stack -> vertical -> auto.
                // The next loop iteration re-resolves the effective mode and
                // re-renders.
                KeyCode::Char('m') => {
                    mode = next_layout_mode(&mode);
                    needs_render = true;
                }
                // Open the theme selector, seeding the cursor at the active theme.
                KeyCode::Char('t') => {
                    theme_cursor = catalog
                        .iter()
                        .position(|t| t.name == theme.name)
                        .unwrap_or(theme_cursor);
                    show_theme_selector = true;
                }
                // Sidebar visibility toggle. (Tab/BackTab and `[`/`]` file
                // navigation are handled by `scroll_offset` above.)
                KeyCode::Char('s') => sidebar_visible = !sidebar_visible,
                // Toggle the blame gutter. On first turn-on, fetch `git blame` for each file once
                // and cache it; subsequent toggles reuse the cache.
                KeyCode::Char('B') => {
                    let obstacle = blame_obstacle(&context, eff_mode, wrap);
                    if blame_on || obstacle.is_none() {
                        blame_on = !blame_on;
                    } else {
                        notice = obstacle.map(str::to_string);
                    }
                    if blame_on && blame_cache.is_empty() {
                        blame_cache = fetch_all_blame(&summaries, &context);
                    }
                }
                // Toggle live auto-refresh. A no-op on sources that can never go
                // live (a commit/stash/PR/patch file, or piped stdin) — their
                // indicator is greyed out. Re-arm the timer on enable so the
                // first poll lands within one interval, not after a stale one.
                KeyCode::Char('L') if live_policy.toggleable && reload.is_some() => {
                    live_on = !live_on;
                    pending_fetch = None;
                    if live_on {
                        last_fetch = Instant::now();
                    }
                }
                _ => {}
            }
        }
    }

    // Quitting mid-comment (Ctrl-C, a signal) keeps what was typed.
    let pos = cursor.filter(|_| !on_whole);
    if let Some(text) = comment_input {
        if !text.trim().is_empty() && (on_whole || pos.is_some()) {
            let (start, end) = range_ends(range_start, pos);
            comments.write(model, start, end, &text);
        }
    }

    // Persist the toggle state so the next run reopens with the same view.
    // Best-effort: a write failure must not fail the (already-finished) review.
    let _ = ViewState {
        line_numbers: opts.line_numbers,
        wrap_lines: wrap,
        hunk_headers: opts.hunk_headers,
        context_collapsed: opts.context_collapsed,
    }
    .save(set_in_file);
    Ok(())
}

/// How often to look for an agent's replies, and for one waiting.
const AGENT_POLL: Duration = Duration::from_millis(250);

/// Where a pull request's comments can go. `None` is the agent.
const SEND_CHOICES: [Option<Verdict>; 4] = [
    None,
    Some(Verdict::Comment),
    Some(Verdict::Approve),
    Some(Verdict::RequestChanges),
];

fn send_choice_label(choice: Option<Verdict>, forge: Forge) -> String {
    let host = forge.name();
    match choice {
        None => "To your coding agent".to_string(),
        Some(Verdict::Comment) => format!("To {host} as comments"),
        Some(Verdict::Approve) => format!("To {host}, and approve"),
        Some(Verdict::RequestChanges) => format!("To {host}, and request changes"),
    }
}

/// Send the comments written so far to the agent. Without one waiting, they also
/// go to the clipboard, ready to paste into any agent. Returns the message for
/// the reviewer.
fn send_to_agent(comments: &mut Comments, model: &DiffModel, waiting: bool) -> String {
    if waiting {
        let sent = comments.send(model);
        return format!(" sent {} to your agent ", count_label(sent.len()));
    }
    let unread = comments.undelivered();
    if unread.is_empty() {
        return " no new comments to send ".to_string();
    }
    let _ = write_osc52_copy(&agent::for_agent(&unread));
    let count = count_label(unread.len());
    if !comments.is_saved() {
        return format!(" copied {count} for your agent: paste them there ");
    }
    comments.send(model);
    format!(" copied {count}: paste them to your agent, or tell it to run `revu ask` ")
}

/// Submit the comments as a review. They leave revu once the host has them.
fn submit_review(
    pr: &PullRequest,
    verdict: Verdict,
    comments: &mut Comments,
    model: &DiffModel,
) -> String {
    let unread = comments.undelivered();
    match pr.submit(verdict, &unread, model) {
        Ok(caveat) => {
            let ids: Vec<u64> = unread.iter().map(|comment| comment.id).collect();
            comments.remove_ids(model, &ids);
            let count = count_label(unread.len());
            let label = pr.label();
            if let Some(caveat) = caveat {
                let caveat = printable(&caveat);
                return format!(" submitted {count} to {label}, but {caveat} ");
            }
            match verdict {
                Verdict::Comment => format!(" submitted {count} to {label} "),
                Verdict::Approve => format!(" approved {label} with {count} "),
                Verdict::RequestChanges => format!(" requested changes on {label} with {count} "),
            }
        }
        Err(error) => {
            let reason = printable(&format!("{error:#}"));
            format!(" not submitted: {reason} ")
        }
    }
}

/// A range's first and last line. The cursor may have moved up from its start.
fn range_ends(start: Option<LinePos>, pos: Option<LinePos>) -> (Option<LinePos>, Option<LinePos>) {
    match (start, pos) {
        (Some(start), Some(pos)) => (Some(start.min(pos)), Some(start.max(pos))),
        _ => (None, pos),
    }
}

/// The nearest `wanted` line after the cursor (or before it, going `back`), and
/// whether it is a removed line beside a new one. Without a cursor, looks from
/// row `top`. Goes round at either end.
fn next_comment(
    wanted: impl Fn(LinePos) -> bool,
    line_rows: &[LineRow],
    cursor: Option<LinePos>,
    top: usize,
    back: bool,
) -> Option<(LinePos, bool)> {
    let sides = line_rows.iter().flat_map(|line| {
        let removed = line.removed.map(|pos| (line.row, pos, true));
        removed.into_iter().chain([(line.row, line.pos, false)])
    });
    let sides: Vec<(usize, LinePos, bool)> = sides.collect();
    let here = cursor.and_then(|cursor| sides.iter().position(|&(_, pos, _)| pos == cursor));
    // Where the lines after the cursor start, and where those before it end.
    let (after, before) = match here {
        Some(here) => (here + 1, here),
        None => {
            let first = sides.partition_point(|&(row, ..)| row < top);
            (first, first)
        }
    };
    let found = |&&(_, pos, _): &&(usize, LinePos, bool)| wanted(pos);
    let side = if back {
        let (start, end) = sides.split_at(before);
        start.iter().rev().chain(end.iter().rev()).find(found)
    } else {
        let (start, end) = sides.split_at(after);
        end.iter().chain(start).find(found)
    };
    side.map(|&(_, pos, removed)| (pos, removed))
}

/// The file at the top of the view and how far it is scrolled, to come back to
/// after rows above it change.
fn place_of(
    model: &DiffModel,
    file_starts: &[usize],
    visual_rows: &VisualRows,
    offset: usize,
) -> Option<(String, usize)> {
    let file = file_at_offset(file_starts, visual_rows.logical_at(offset).0);
    let below = offset.checked_sub(visual_rows.visual_start(*file_starts.get(file)?))?;
    Some((model.files.get(file)?.path.clone(), below))
}

/// Why the blame gutter cannot be shown, for the status bar.
fn blame_obstacle(context: &ReviewContext, mode: LayoutMode, wrap: bool) -> Option<&'static str> {
    if context.blame.is_none() {
        Some(" no blame here: git has no commit or file for this side of the diff ")
    } else if mode != LayoutMode::Stack {
        Some(" blame needs the unified layout: press m ")
    } else if wrap {
        Some(" blame needs wrapping off: press w ")
    } else {
        None
    }
}

/// The line of a row that the cursor stands on, given the side it prefers.
fn line_on_side(line: &LineRow, on_removed: bool) -> LinePos {
    line.removed.filter(|_| on_removed).unwrap_or(line.pos)
}

/// Where the cursor starts: the first changed line in view, else the first line
/// from the top of the view on.
fn first_cursor(
    model: &DiffModel,
    line_rows: &[LineRow],
    visual_rows: &VisualRows,
    offset: usize,
    view_h: usize,
) -> Option<LinePos> {
    let first = line_rows.partition_point(|l| visual_rows.visual_start(l.row) < offset);
    let below = &line_rows[first..];
    let changed = |line: &&LineRow| {
        let LinePos { file, hunk, line } = line.pos;
        model.files[file].hunks[hunk].lines[line].kind != LineKind::Context
    };
    below
        .iter()
        .take_while(|l| visual_rows.visual_start(l.row) < offset + view_h)
        .find(changed)
        .or(below.first())
        .map(|line| line.pos)
}

/// The cursor after moving `step` rows, stopping at either end of the diff.
fn step_cursor(pos: LinePos, step: isize, on_removed: bool, line_rows: &[LineRow]) -> LinePos {
    let Some(at) = line_rows.iter().position(|line| line.shows(pos)) else {
        return pos;
    };
    let next = at.saturating_add_signed(step).min(line_rows.len() - 1);
    line_on_side(&line_rows[next], on_removed)
}

/// Keep the cursor on screen when the view scrolls under it, by moving it to the
/// nearest line in view. `None` when its line is no longer shown at all.
fn cursor_in_view(
    pos: LinePos,
    on_removed: bool,
    line_rows: &[LineRow],
    visual_rows: &VisualRows,
    offset: usize,
    view_h: usize,
) -> Option<LinePos> {
    let line = line_rows.iter().find(|line| line.shows(pos))?;
    let first = line_rows.partition_point(|l| visual_rows.visual_start(l.row) < offset);
    let end = line_rows.partition_point(|l| visual_rows.visual_start(l.row) < offset + view_h);
    let in_view = &line_rows[first..end];
    let nearest = if visual_rows.visual_start(line.row) < offset {
        in_view.first()
    } else if visual_rows.visual_start(line.row) >= offset + view_h {
        in_view.last()
    } else {
        None
    };
    Some(nearest.map_or(pos, |line| line_on_side(line, on_removed)))
}

/// The scroll offset nearest to `offset` that shows `rows` rows from `row` on, or
/// as many as fit.
fn offset_showing(
    row: usize,
    rows: usize,
    visual_rows: &VisualRows,
    offset: usize,
    view_h: usize,
) -> usize {
    let top = visual_rows.visual_start(row);
    let bottom = visual_rows.visual_start(row + rows);
    offset.max(bottom.saturating_sub(view_h)).min(top)
}

/// Apply one key to the text being typed: a character, Backspace, or the shell's
/// Ctrl-W (delete a word) and Ctrl-U (delete everything).
fn edit_input(input: &mut String, key: KeyCode, modifiers: KeyModifiers) {
    let control = modifiers.contains(KeyModifiers::CONTROL);
    match key {
        KeyCode::Char('u') if control => input.clear(),
        KeyCode::Char('w') if control => {
            let kept = input.trim_end().rfind([' ', '\n']);
            let kept = kept.map_or(0, |space| space + 1);
            input.truncate(kept);
        }
        KeyCode::Char(c) if !control => input.push(c),
        KeyCode::Backspace => {
            input.pop();
        }
        _ => {}
    }
}

/// The comment prompt for the status line, and the rows above it when the comment
/// does not fit beside the prompt.
fn comment_prompt(action: &str, label: &str, text: &str, width: u16) -> (Vec<String>, String) {
    let prompt = format!(" {action} {label} (Enter saves, Ctrl-J new line, Esc cancels):");
    let room = usize::from(width).saturating_sub(prompt.len() + 2);
    if !text.contains('\n') && Span::raw(text).width() <= room {
        return (Vec::new(), format!("{prompt} {text}█"));
    }
    let mut rows = typed_rows(text, width);
    let last = rows.pop().unwrap_or_default();
    rows.insert(0, prompt);
    (rows, format!("{last}█"))
}

/// What is typed, broken into rows that fit. The end is always the last row.
fn typed_rows(text: &str, width: u16) -> Vec<String> {
    let room = usize::from(width).saturating_sub(3).max(2);
    let mut rows = Vec::new();
    for line in text.split('\n') {
        let mut row = String::new();
        for c in line.chars() {
            if Span::raw(format!("{row}{c}")).width() > room {
                rows.push(format!("  {}", std::mem::take(&mut row)));
            }
            row.push(c);
        }
        rows.push(format!("  {row}"));
    }
    rows
}

/// Resolve which editor to launch: `$VISUAL`, else `$EDITOR`, else `vi`. The
/// spec is split on whitespace into a program plus its base args (the file path
/// is appended by the caller). Pure — the env values are passed in so it never
/// reads the environment and can be tested deterministically.
///
/// ponytail: whitespace split, not full shell-word parsing (mirrors
/// `pager.rs`). Covers `code -w` and bare program names; quoted args in the
/// editor spec are a later refinement.
fn editor_command(visual: Option<&str>, editor: Option<&str>) -> (String, Vec<String>) {
    let spec = visual
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| editor.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("vi");
    let mut parts = spec.split_whitespace();
    let program = parts.next().unwrap_or("vi").to_string();
    let args = parts.map(str::to_string).collect();
    (program, args)
}

/// Build the complete editor invocation, including the file path and, for
/// editors whose syntax we know, the line to open at.
fn editor_invocation(
    visual: Option<&str>,
    editor: Option<&str>,
    path: &Path,
    line: Option<usize>,
) -> (String, Vec<OsString>) {
    let (program, args) = editor_command(visual, editor);
    let mut args: Vec<OsString> = args.into_iter().map(OsString::from).collect();
    let name = Path::new(&program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&program);
    let mut target = path.as_os_str().to_os_string();
    if let Some(line) = line {
        match name {
            "vi" | "vim" | "nvim" | "nano" | "emacs" | "emacsclient" | "kak" | "micro" => {
                args.push(OsString::from(format!("+{line}")));
            }
            _ if is_window_editor(name) && name != "subl" && name != "zed" => {
                args.push(OsString::from("--goto"));
                target.push(format!(":{line}"));
            }
            "hx" | "helix" | "subl" | "zed" => target.push(format!(":{line}")),
            _ => {}
        }
    }
    // An absolute path cannot be mistaken for an option, so only other paths need
    // the `--` guard. It has a cost: the VS Code family drops `--goto` handling
    // after it, and micro opens it as a file of that name when it follows `+LINE`.
    if !path.is_absolute() {
        args.push(OsString::from("--"));
    }
    args.push(target);
    (program, args)
}

/// Editors that open the file in a window and return at once, unless they are told
/// to wait.
fn is_window_editor(name: &str) -> bool {
    let names = ["code", "code-insiders", "codium", "cursor", "windsurf"];
    names.contains(&name) || matches!(name, "subl" | "zed")
}

/// The invocation for a file that revu reads back once the editor is done.
fn waiting_editor(
    visual: Option<&str>,
    editor: Option<&str>,
    path: &Path,
) -> (String, Vec<OsString>) {
    let (program, mut args) = editor_invocation(visual, editor, path, None);
    let name = Path::new(&program).file_name().and_then(OsStr::to_str);
    let waits = args.iter().any(|arg| arg == "--wait" || arg == "-w");
    if name.is_some_and(is_window_editor) && !waits {
        args.insert(0, "--wait".into());
    }
    (program, args)
}

/// Let the user edit the lines from `start` to `end` in their editor, and save the
/// result as a suggestion on them. Returns what to tell the user.
fn suggest_edit(
    terminal: &mut DefaultTerminal,
    model: &DiffModel,
    comments: &mut Comments,
    start: Option<LinePos>,
    end: LinePos,
) -> String {
    // On a comment without a new range, the edit is for the lines it covers.
    let covered = comments.at(end).next().and_then(|c| c.start.as_ref());
    let covered = covered.and_then(|start| Some(start.locate(model)?.0));
    let start = start.or(covered.filter(|s| (s.file, s.hunk) == (end.file, end.hunk)));
    let Some((first, last, from)) = new_lines(model, start, end) else {
        return " removed lines cannot be edited: choose a line of the new version ".into();
    };
    let existing = comments.at(last).next();
    if existing.is_some_and(|comment| !comment.is_editable()) {
        return " there is a thread on this line already: Enter replies to it ".into();
    }
    let suggestion = existing.and_then(|comment| comment.suggestion.as_ref());
    // Go on from what it says.
    let suggestion = suggestion.filter(|suggestion| suggestion.from == from);
    let text = suggestion.map_or_else(|| from.clone(), |suggestion| suggestion.to.clone());
    // In these the diff shows something else than the file has.
    if from.iter().any(|l| l.contains("<U+") || printable(l) != *l) {
        return " these lines have hidden characters, so they cannot be edited here ".into();
    }
    let started = Instant::now();
    let to = match edit_lines(terminal, &model.files[last.file].path, &text) {
        Ok(to) => to,
        Err(error) => return format!(" no suggestion: {} ", printable(&format!("{error:#}"))),
    };
    if to.iter().any(|line| printable(line) != *line) {
        return " not saved: the edit has hidden or control characters ".into();
    }
    if to == from {
        comments.suggest(model, Some(first), last, None);
        if started.elapsed() < Duration::from_millis(500) {
            return " nothing changed. $EDITOR must wait until you close the file ".into();
        }
        return " nothing changed, so there is no suggestion ".into();
    }
    comments.suggest(model, Some(first), last, Some(Suggestion { from, to }));
    " suggestion saved: Enter adds words, x deletes it ".into()
}

/// Open `lines` in the user's editor, and return what they are when it closes.
fn edit_lines(terminal: &mut DefaultTerminal, path: &str, lines: &[String]) -> Result<Vec<String>> {
    let dir = tempfile::tempdir().context("cannot create a temporary file")?;
    let file = dir.path().join(edit_name(path));
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(&file, text).context("cannot write a temporary file")?;
    let visual = std::env::var("VISUAL").ok();
    let editor = std::env::var("EDITOR").ok();
    let (program, args) = waiting_editor(visual.as_deref(), editor.as_deref(), &file);
    let status = run_in_terminal(terminal, &program, &args)
        .with_context(|| format!("could not run editor `{program}`"))?;
    if !status.success() {
        bail!("the editor reported an error");
    }
    let text = std::fs::read_to_string(&file).context("cannot read the edited lines")?;
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let text = text.strip_suffix('\n').unwrap_or(&text);
    let line = |line: &str| line.strip_suffix('\r').unwrap_or(line).to_string();
    Ok(text.split('\n').map(line).collect())
}

/// A name that tells the editor the language. The path is not to be trusted: a
/// name such as `.exrc` could mean something to the editor.
fn edit_name(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or_default();
    let plain = |text: &str| {
        let short = (1..=20).contains(&text.len());
        short && text.chars().all(|c| c.is_ascii_alphanumeric())
    };
    match name.rsplit_once('.') {
        Some((_, extension)) if plain(extension) => format!("suggestion.{extension}"),
        // Such as `Dockerfile`.
        None if plain(name) => name.to_string(),
        _ => "suggestion".to_string(),
    }
}

fn review_path(context: &ReviewContext, summary: &FileSummary) -> PathBuf {
    if let Some(path) = &context.editor_target {
        return path.clone();
    }
    let native = path_from_bytes(&summary.path_bytes, &summary.path);
    match &context.repo_root {
        Some(root) => root.join(native),
        None => native,
    }
}

#[cfg(unix)]
fn path_from_bytes(bytes: &[u8], _display: &str) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    PathBuf::from(OsString::from_vec(bytes.to_vec()))
}

#[cfg(not(unix))]
fn path_from_bytes(_bytes: &[u8], display: &str) -> PathBuf {
    PathBuf::from(display)
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Vec<u8> {
    path.to_string_lossy().into_owned().into_bytes()
}

/// Suspend the TUI, run `$EDITOR <path>` as a foreground child (inheriting our
/// stdio so the editor takes over the terminal), then re-enter the alternate
/// screen. The path is a discrete arg-vector element appended after the
/// editor's base args, so there is no shell and nothing in it can be
/// interpreted as a command. Always re-enters the UI; returns a message when the
/// editor could not be started.
fn open_in_editor(
    terminal: &mut DefaultTerminal,
    path: &Path,
    line: Option<usize>,
) -> Option<String> {
    let visual = std::env::var("VISUAL").ok();
    let editor = std::env::var("EDITOR").ok();
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let (program, args) = editor_invocation(visual.as_deref(), editor.as_deref(), &path, line);

    run_in_terminal(terminal, &program, &args)
        .err()
        .map(|error| format!(" could not run editor `{program}`: {error} "))
}

/// Run a program that takes over the terminal until it ends.
fn run_in_terminal(
    terminal: &mut DefaultTerminal,
    program: &str,
    args: &[OsString],
) -> std::io::Result<std::process::ExitStatus> {
    // Leave the alternate screen + raw mode (and mouse capture) so the editor
    // owns the terminal.
    restore_review_terminal();
    let result = std::process::Command::new(program).args(args).status();
    // Re-enter our UI regardless of how (or whether) the editor ran. The next
    // loop iteration redraws.
    *terminal = init_review_terminal();
    result
}

/// Suspend the process to the shell (Ctrl-Z semantics) with the terminal
/// restored, then resume into a fresh alternate screen. Restores cooked mode +
/// the normal screen, raises `SIGTSTP` on our own pid via rustix (no libc), and
/// the `kill` call returns once the shell continues us (`fg` -> `SIGCONT`).
#[cfg(unix)]
fn suspend_and_resume(terminal: &mut DefaultTerminal) {
    use rustix::process::{getpid, kill_process, Signal};

    // Hand the terminal back in a sane state before stopping.
    restore_review_terminal();
    // Stop ourselves; control returns to the shell. Best-effort — if the signal
    // cannot be raised we simply re-enter below rather than hanging.
    let _ = kill_process(getpid(), Signal::TSTP);
    // Foregrounded again: re-enter the alternate screen; the loop redraws.
    *terminal = init_review_terminal();
}

/// Everything `draw_review` needs to paint one frame. Bundled so the live loop
/// and the snapshot test render through the exact same code path.
struct ReviewFrame<'a> {
    lines: &'a [Line<'static>],
    line_rows: &'a [LineRow],
    summaries: &'a [FileSummary],
    opts: &'a RenderOptions,
    /// Active theme — drives the status-bar and sidebar chrome colors.
    theme: &'a Theme,
    file_count: usize,
    selected_file: usize,
    offset: usize,
    /// Horizontal scroll offset in columns (0 unless the user arrowed sideways).
    h_offset: usize,
    /// Total rendered row count, with wrapped lines as several rows.
    total: usize,
    visual_rows: &'a VisualRows,
    wrap: bool,
    sidebar_visible: bool,
    show_help: bool,
    /// First help line shown, for terminals shorter than the help text.
    help_scroll: u16,
    /// Whether the theme-selector overlay is open.
    show_theme_selector: bool,
    /// The curated catalog the selector lists.
    catalog: &'a [Theme],
    /// The selector's highlighted row.
    theme_cursor: usize,
    /// Search matches to highlight in the main view (empty = no active search).
    search_matches: &'a [Match],
    /// The current match (emphasized differently from the rest), if any.
    search_current: Option<Match>,
    /// Prompt/counter text shown in place of the status bar while searching.
    search_status: Option<String>,
    /// The first rows of a comment prompt with several lines.
    prompt_above: &'a [String],
    /// Inclusive line range currently drag-selected, reversed for highlight.
    selection: Option<(usize, usize)>,
    /// Transient "copied N lines" notice shown in the status bar after a copy.
    notice: Option<String>,
    /// Most recent automatic/manual reload error, cleared on recovery.
    reload_notice: Option<String>,
    /// The comment cursor: its rows and the characters to reverse in each.
    cursor: Vec<(usize, Range<usize>)>,
    comment_count: usize,
    /// The agent's unanswered findings, and whether they are hidden.
    findings: (usize, bool),
    reviewed_count: usize,
    /// Whether an agent waits for this review.
    agent_waiting: bool,
    /// The highlighted choice of the open send menu.
    send_menu: Option<(Forge, usize)>,
    /// Whether the blame gutter is shown (stack layout only).
    blame_on: bool,
    /// Per-file `git blame`, indexed by file then new-side line (0-based).
    blame_cache: &'a HashMap<usize, Vec<crate::blame::BlameLine>>,
    /// Row -> (file index, new-side line number) for blame-gutter alignment.
    blame_keys: &'a HashMap<usize, (usize, usize)>,
    /// Epoch seconds used to render relative blame ages.
    blame_now: i64,
    /// Whether live auto-refresh is currently polling.
    live_on: bool,
    /// Whether `L` can toggle live here (drives the greyed-out indicator).
    live_toggleable: bool,
}

/// The last check on what reaches the terminal: ratatui passes control characters
/// on. Diff text has none left by now; this covers whatever else came from outside.
pub fn keep_terminal_safe(buffer: &mut crate::tui::buffer::Buffer) {
    for cell in &mut buffer.content {
        if cell.symbol().contains(char::is_control) {
            let safe: String = cell.symbol().chars().filter(|c| !c.is_control()).collect();
            cell.set_symbol(if safe.is_empty() { " " } else { &safe });
        }
    }
}

/// Paint one frame: optional sidebar + scrolled main view + status bar (+ help
/// overlay). Only the rows on screen are touched, so the cost of a frame does not
/// grow with the size of the diff.
fn draw_review(frame: &mut Frame, v: &ReviewFrame) {
    let area = frame.area();
    // Split off a 1-line status bar at the bottom; the rest is the body.
    let chunks = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).split(area);
    let body = chunks[0];

    // Split the body into sidebar + main when the sidebar is on AND the terminal
    // is wide enough to leave a usable main pane; otherwise the main view takes
    // the whole body (graceful hide on narrow widths).
    let main = if v.sidebar_visible && body.width >= SIDEBAR_W + 20 {
        let panes =
            Layout::horizontal([Constraint::Length(SIDEBAR_W), Constraint::Min(0)]).split(body);
        frame.render_widget(
            sidebar(v.summaries, v.selected_file, v.theme, panes[0].height),
            panes[0],
        );
        panes[1]
    } else {
        body
    };

    // Optional blame gutter: a fixed-width column at the left of the main area,
    // scrolled in sync with the diff so each row lines up. Stack layout only
    // (the other layouts have no single column of new-side lines).
    // Suppressed while wrapping: a wrapped logical line spans several terminal
    // rows, but the gutter is one row per logical line, so it can't stay aligned.
    let has_blame = v.opts.mode == LayoutMode::Stack && !v.blame_keys.is_empty();
    let main = if v.blame_on && !v.wrap && has_blame && main.width > BLAME_W + 10 {
        let cols =
            Layout::horizontal([Constraint::Length(BLAME_W), Constraint::Min(0)]).split(main);
        let rows = v.offset..v.lines.len().min(v.offset + main.height as usize);
        let gutter = blame_gutter_lines(v, rows, BLAME_W as usize);
        frame.render_widget(Paragraph::new(gutter), cols[0]);
        cols[1]
    } else {
        main
    };

    // Every logical line fills at least one row, so `height + 1` lines always
    // cover the view even when the first is partly scrolled off.
    let (logical_start, intra_line) = v.visual_rows.logical_at(v.offset);
    let logical_end = v.lines.len().min(logical_start + main.height as usize + 1);
    let on_screen = logical_start..logical_end;
    let mut display_lines: Vec<Line<'static>> = v.lines[on_screen.clone()].to_vec();
    // Overlay the search highlight; matches are sorted by line.
    let first = v
        .search_matches
        .partition_point(|m| m.line < on_screen.start);
    let after = v.search_matches.partition_point(|m| m.line < on_screen.end);
    for matches in v.search_matches[first..after].chunk_by(|a, b| a.line == b.line) {
        let line = &mut display_lines[matches[0].line - logical_start];
        *line = highlight_line(line, matches, v.search_current);
    }
    // Reverse the drag-selected line range so the user sees what will be copied.
    if let Some((a, b)) = v.selection {
        let selected = a.min(b)..=a.max(b);
        for (line, row) in display_lines.iter_mut().zip(on_screen.clone()) {
            if selected.contains(&row) {
                for span in line.spans.iter_mut() {
                    span.style = span.style.add_modifier(Modifier::REVERSED);
                }
            }
        }
    }
    for (row, covered) in &v.cursor {
        if on_screen.contains(row) {
            let line = &mut display_lines[row - logical_start];
            let range = Match {
                line: *row,
                start: covered.start,
                end: covered.end,
            };
            *line = highlight_line(line, &[range], Some(range));
        }
    }
    let mark = Style::default().fg(v.theme.status_fg).bg(v.theme.status_bg);
    // The rows of the window that each line takes.
    let in_view = |row| {
        let below = v.visual_rows.visual_start(row).saturating_sub(v.offset);
        below.min(main.height.into()) as u16
    };
    for (line, row) in display_lines.iter().zip(on_screen) {
        let (top, end) = (in_view(row), in_view(row + 1));
        let area = Rect {
            y: main.y + top,
            height: end - top,
            ..main
        };
        let fit = if !v.wrap {
            Fit::Cut(v.h_offset)
        } else if row == logical_start {
            Fit::Wrapped(intra_line)
        } else {
            Fit::Wrapped(0)
        };
        let separator = separator_at(v.line_rows, row);
        cells::draw(line, separator, fit, area, mark, frame.buffer_mut());
    }

    let max_off = v.total.saturating_sub(main.height as usize);
    // The chip goes first, where a narrow pane cannot cut it off, but not in the
    // way of a prompt.
    let bar = if v.agent_waiting && v.search_status.is_none() {
        let chip = " agent waiting: S sends ";
        let width = chip.len() as u16;
        let parts =
            Layout::horizontal([Constraint::Length(width), Constraint::Min(0)]).split(chunks[1]);
        let style = Style::default()
            .fg(v.theme.status_fg)
            .bg(v.theme.status_bg)
            .add_modifier(Modifier::BOLD | Modifier::REVERSED);
        frame.render_widget(Paragraph::new(chip).style(style), parts[0]);
        parts[1]
    } else {
        chunks[1]
    };
    let height = (v.prompt_above.len() as u16).min(body.height);
    let above = Rect {
        y: body.y + body.height - height,
        height,
        ..body
    };
    let rows = v.prompt_above.iter().map(|row| Line::from(row.as_str()));
    let bold = Style::default().add_modifier(Modifier::BOLD);
    frame.render_widget(Clear, above);
    frame.render_widget(Paragraph::new(rows.collect::<Vec<_>>()).style(bold), above);
    if let Some(text) = status_notice(
        v.search_status.as_deref(),
        v.notice.as_deref(),
        v.reload_notice.as_deref(),
    ) {
        // The search prompt/counter (or, after a copy, the copy notice) takes
        // over the status line.
        frame.render_widget(
            Paragraph::new(Line::from(text.to_string()))
                .style(Style::default().add_modifier(Modifier::BOLD)),
            bar,
        );
    } else {
        frame.render_widget(
            status_bar(
                v.file_count,
                v.selected_file,
                v.offset,
                max_off,
                v.opts,
                v.wrap,
                v.theme,
                v.live_on,
                v.live_toggleable,
                v.comment_count,
                v.findings,
                v.reviewed_count,
            ),
            bar,
        );
    }

    if v.show_help {
        render_help(frame, area, &v.theme.name, v.help_scroll);
    }
    if let Some((forge, choice)) = v.send_menu {
        render_send_menu(frame, area, forge, choice, v.comment_count);
    }
    if v.show_theme_selector {
        render_theme_selector(frame, area, v.catalog, v.theme_cursor, &v.theme.name);
    }
}

fn status_notice<'a>(
    search: Option<&'a str>,
    copy: Option<&'a str>,
    reload: Option<&'a str>,
) -> Option<&'a str> {
    search.or(copy).or(reload)
}

/// Compute the new scroll offset for the scroll / file-navigation keys, or
/// `None` when `key` is not one of them (the caller then handles it). Pure: all
/// inputs are passed in, so it is unit-testable without a terminal.
///
/// Stepping stops at `max_offset` (last line at the bottom of the view). File and
/// hunk jumps always put their target at the top, even past `max_offset`:
/// the active file is derived from the top row, so a clamped jump could never
/// select the last files of a diff.
fn scroll_offset(
    key: KeyCode,
    offset: usize,
    page: usize,
    max_offset: usize,
    file_starts: &[usize],
    hunk_starts: &[usize],
) -> Option<usize> {
    // Half a page (>= 1) for the `d`/`u` keys.
    let half = (page / 2).max(1);
    // A jump may already be past `max_offset`; stepping down must not pull it back.
    let floor = max_offset.max(offset);
    let new_offset = match key {
        KeyCode::Down | KeyCode::Char('j') => (offset + 1).min(floor),
        KeyCode::Up | KeyCode::Char('k') => offset.saturating_sub(1),
        KeyCode::PageDown | KeyCode::Char(' ') => (offset + page).min(floor),
        KeyCode::PageUp => offset.saturating_sub(page),
        // Half-page steps (vim `Ctrl-D`/`Ctrl-U`, here plain `d`/`u`).
        KeyCode::Char('d') => (offset + half).min(floor),
        KeyCode::Char('u') => offset.saturating_sub(half),
        // `g`/Home jump to the top; pressing `g` twice (vim `gg`) lands there too.
        KeyCode::Home | KeyCode::Char('g') => 0,
        KeyCode::End | KeyCode::Char('G') => max_offset,
        KeyCode::Tab | KeyCode::Char(']') => {
            if file_starts.is_empty() {
                return None;
            }
            let current = file_at_offset(file_starts, offset);
            file_starts[(current + 1).min(file_starts.len() - 1)]
        }
        KeyCode::BackTab | KeyCode::Char('[') => {
            if file_starts.is_empty() {
                return None;
            }
            let current = file_at_offset(file_starts, offset);
            file_starts[current.saturating_sub(1)]
        }
        // `{`/`}` hop between hunks. Unlike files (whose first start is row 0),
        // hunk_starts[0] sits below the file header, so the "current region +/- 1"
        // trick used for files would skip the first hunk when the cursor is above
        // it. Instead pick the first hunk strictly below the cursor (`}`) or the
        // last strictly above it (`{`) via partition_point.
        KeyCode::Char('}') => {
            if hunk_starts.is_empty() {
                return None;
            }
            let target = hunk_starts
                .partition_point(|&s| s <= offset)
                .min(hunk_starts.len() - 1);
            hunk_starts[target]
        }
        KeyCode::Char('{') => {
            if hunk_starts.is_empty() {
                return None;
            }
            let target = hunk_starts
                .partition_point(|&s| s < offset)
                .saturating_sub(1);
            hunk_starts[target]
        }
        _ => return None,
    };
    Some(new_offset)
}

/// New horizontal scroll offset for the left/right arrows, or `None` when `key`
/// isn't one (or wrapping is on, where horizontal scrolling is meaningless).
/// Pure so it is unit-testable. Right advances by `step` up to `max`; left backs
/// off toward 0.
fn h_scroll_offset(key: KeyCode, h: usize, step: usize, max: usize, wrap: bool) -> Option<usize> {
    if wrap {
        return None;
    }
    match key {
        KeyCode::Right => Some((h + step).min(max)),
        KeyCode::Left => Some(h.saturating_sub(step)),
        _ => None,
    }
}

/// Lines the mouse wheel scrolls per notch.
const WHEEL_LINES: usize = 3;

/// New vertical offset for a mouse-wheel event, or `None` when the event isn't a
/// scroll (so the caller ignores it). Pure, mirroring `scroll_offset`, so the
/// wheel mapping is unit-testable without a terminal.
fn wheel_scroll(
    kind: MouseEventKind,
    offset: usize,
    step: usize,
    max_offset: usize,
) -> Option<usize> {
    match kind {
        MouseEventKind::ScrollDown => Some((offset + step).min(max_offset.max(offset))),
        MouseEventKind::ScrollUp => Some(offset.saturating_sub(step)),
        _ => None,
    }
}

/// Write the OSC 52 clipboard-copy escape for `text` straight to the terminal
/// (out of band — ratatui never sees it). Best-effort: a write failure just
/// means the copy didn't take, which the caller already treats as non-fatal.
fn write_osc52_copy(text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut out = std::io::stdout();
    out.write_all(osc::osc52_copy(text).as_bytes())?;
    out.flush()
}

/// Where to run `git blame`, and at which revision (`None`: the working tree).
fn blame_source(context: &ReviewContext) -> (GitAdapter, Option<&str>) {
    let adapter = context.repo_root.as_deref().map(GitAdapter::at);
    let side = match &context.blame {
        Some(BlameSide::Commit(commit)) => Some(commit.as_str()),
        Some(BlameSide::WorkingTree) | None => None,
    };
    (adapter.unwrap_or_default(), side)
}

/// Fetch `git blame` for every file in `summaries`, keyed by file
/// index. A file whose blame fails (e.g. an untracked one) is simply omitted, so its
/// gutter renders blank rather than wrong.
fn fetch_all_blame(
    summaries: &[FileSummary],
    context: &ReviewContext,
) -> HashMap<usize, Vec<crate::blame::BlameLine>> {
    let (adapter, side) = blame_source(context);
    let mut cache = HashMap::new();
    for (idx, summary) in summaries.iter().enumerate() {
        let path = path_from_bytes(&summary.path_bytes, &summary.path);
        if let Ok(porcelain) = adapter.blame(side, &path) {
            cache.insert(idx, crate::blame::parse_blame(&porcelain));
        }
    }
    cache
}

/// Refresh the blame cache after a live rebuild, re-running `git blame` only for
/// files whose diff content changed. A file present in both the old and new
/// model with identical content keeps its cached blame (its working-tree file is
/// unchanged, so the blame is identical); only changed or newly-appeared files
/// are re-blamed. Indices are remapped to the new model, so blame stays correct
/// when files are added/removed between fetches.
fn refresh_blame_scoped(
    old_model: &DiffModel,
    new_model: &DiffModel,
    old_cache: &HashMap<usize, Vec<crate::blame::BlameLine>>,
    context: &ReviewContext,
) -> HashMap<usize, Vec<crate::blame::BlameLine>> {
    let (mut cache, to_fetch) = plan_blame_reuse(old_model, new_model, old_cache);
    let (adapter, side) = blame_source(context);
    for idx in to_fetch {
        let file = &new_model.files[idx];
        let path = path_from_bytes(&file.path_bytes, &file.path);
        if let Ok(porcelain) = adapter.blame(side, &path) {
            cache.insert(idx, crate::blame::parse_blame(&porcelain));
        }
    }
    cache
}

/// Pure planning step behind [`refresh_blame_scoped`]: decide which new-model
/// file indices can REUSE blame carried over from the old cache, and which must
/// be RE-FETCHED. A new file reuses old blame only when a file with the same
/// path existed before, its content is byte-identical (path + hunks unchanged,
/// so its working-tree blame is too), AND that old file had blame cached.
///
/// Returns `(reused, to_fetch)`: `reused` maps each reusing new-model index to
/// its carried-over blame (indices remapped to the new model); `to_fetch` lists
/// the new-model indices needing a fresh `git blame`. Split from the git call so
/// the index-remap logic is testable without a repository.
fn plan_blame_reuse(
    old_model: &DiffModel,
    new_model: &DiffModel,
    old_cache: &HashMap<usize, Vec<crate::blame::BlameLine>>,
) -> (HashMap<usize, Vec<crate::blame::BlameLine>>, Vec<usize>) {
    let old_by_path: HashMap<&str, (usize, &FileDiff)> = old_model
        .files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.path.as_str(), (i, f)))
        .collect();
    let mut reused = HashMap::new();
    let mut to_fetch = Vec::new();
    for (idx, f) in new_model.files.iter().enumerate() {
        let carried = match old_by_path.get(f.path.as_str()) {
            Some(&(old_idx, old_file)) if old_file == f => old_cache.get(&old_idx),
            _ => None,
        };
        match carried {
            Some(blame) => {
                reused.insert(idx, blame.clone());
            }
            None => to_fetch.push(idx),
        }
    }
    (reused, to_fetch)
}

/// One `width`-column blame cell for rendered row `row`: `author age`, dim, or
/// blanks when the row has no new-side line / no blame for that file. Pure given
/// the frame's blame data, so the column logic is unit-testable.
fn blame_cell(v: &ReviewFrame, row: usize, width: usize) -> String {
    let blank = " ".repeat(width);
    let Some(&(file, line)) = v.blame_keys.get(&row) else {
        return blank;
    };
    let Some(bl) = v
        .blame_cache
        .get(&file)
        .and_then(|b| b.get(line.saturating_sub(1)))
    else {
        return blank;
    };
    let age = crate::blame::relative_age(bl.time, v.blame_now);
    format_blame_cell(&bl.author, &age, width)
}

/// Lay out one blame cell as `author age` in exactly `width` columns: the author
/// is left-aligned and truncated to leave room for a space and the age; the
/// whole thing is padded or clamped to `width`. Pure, so it is unit-testable.
fn format_blame_cell(author: &str, age: &str, width: usize) -> String {
    let age_w = Span::raw(age).width();
    let author_w = width.saturating_sub(age_w + 1).max(1);
    let author = take_display_prefix(author, author_w);
    let author_pad = author_w.saturating_sub(Span::raw(&author).width());
    let cell = format!("{author}{} {age}", " ".repeat(author_pad));
    let len = Span::raw(&cell).width();
    if len < width {
        format!("{cell}{}", " ".repeat(width - len))
    } else {
        take_display_prefix(&cell, width)
    }
}

fn take_display_prefix(text: &str, max: usize) -> String {
    let span = Span::raw(text);
    let mut out = String::new();
    let mut used = 0;
    for grapheme in span.styled_graphemes(Style::default()) {
        let width = Span::raw(grapheme.symbol).width();
        if used + width > max {
            break;
        }
        out.push_str(grapheme.symbol);
        used += width;
    }
    out
}

/// The blame gutter as one `Line` per rendered row (parallel to `v.lines`), so a
/// `Paragraph` of the visible `rows` lines up with the diff.
fn blame_gutter_lines(
    v: &ReviewFrame,
    rows: std::ops::Range<usize>,
    width: usize,
) -> Vec<Line<'static>> {
    let dim = Style::default()
        .fg(v.theme.gutter)
        .add_modifier(Modifier::DIM);
    rows.map(|row| Line::from(Span::styled(blame_cell(v, row, width), dim)))
        .collect()
}

/// Flatten a rendered line to its plain text (span contents concatenated), so
/// the search module can scan it without knowing about styling.
fn line_plain_text(line: &Line<'static>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

/// Build the status-line text for the search prompt / counter. `input` is the
/// live-typed buffer (when the prompt is open); `search` carries the matches.
/// Returns `None` when there is nothing to show (no prompt, no active search).
fn search_status_text(input: Option<&str>, search: Option<&Search>) -> Option<String> {
    match (input, search) {
        // Live typing: show the buffer plus a match count.
        (Some(buf), s) => {
            let count = s.map(Search::len).unwrap_or(0);
            Some(if buf.is_empty() {
                "/".to_string()
            } else if count == 0 {
                format!("/{buf}  no matches")
            } else {
                format!("/{buf}  {count} matches")
            })
        }
        // Confirmed search (prompt closed): show current/total or no-match.
        (None, Some(s)) if !s.is_empty() => {
            Some(format!("/{}  {}/{}", s.query, s.current_ordinal(), s.len()))
        }
        (None, Some(s)) => Some(format!("/{}  no matches", s.query)),
        (None, None) => None,
    }
}

/// Rebuild one line with the search highlight overlaid on its matched ranges:
/// the current match is reversed, the rest underlined. Walks chars and coalesces
/// runs of equal style back into spans. Only called for lines that have a match.
fn highlight_line(
    line: &Line<'static>,
    line_matches: &[Match],
    current: Option<Match>,
) -> Line<'static> {
    // Expand to (char, style), inheriting each span's style.
    let mut chars: Vec<(char, Style)> = Vec::new();
    for span in &line.spans {
        for ch in span.content.chars() {
            chars.push((ch, span.style));
        }
    }
    // Overlay the match emphasis on the covered char ranges. Callers pass only
    // the matches that fall on this line, so no per-line filtering is needed.
    for m in line_matches {
        let emphasis = if current == Some(*m) {
            Modifier::REVERSED
        } else {
            Modifier::UNDERLINED
        };
        for (_, st) in chars.iter_mut().take(m.end).skip(m.start) {
            *st = st.add_modifier(emphasis);
        }
    }
    // Coalesce consecutive equal styles into spans.
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut buf = String::new();
    let mut cur: Option<Style> = None;
    for (ch, st) in chars {
        if Some(st) != cur {
            if let Some(s) = cur {
                spans.push(Span::styled(std::mem::take(&mut buf), s));
            }
            cur = Some(st);
        }
        buf.push(ch);
    }
    if let Some(s) = cur {
        spans.push(Span::styled(buf, s));
    }
    Line::from(spans)
}

/// Truncate a path to `max` columns, keeping the tail (the filename is the most
/// useful part) and marking the cut with a leading `..`.
fn truncate_path(path: &str, max: usize) -> String {
    let span = Span::raw(path);
    if span.width() <= max {
        return path.to_string();
    }
    let graphemes: Vec<&str> = span
        .styled_graphemes(Style::default())
        .map(|grapheme| grapheme.symbol)
        .collect();
    if max <= 2 {
        return take_display_prefix(path, max);
    }
    let mut tail_parts = Vec::new();
    let mut used = 0;
    for grapheme in graphemes.into_iter().rev() {
        let width = Span::raw(grapheme).width();
        if used + width > max - 2 {
            break;
        }
        tail_parts.push(grapheme);
        used += width;
    }
    tail_parts.reverse();
    let tail = tail_parts.concat();
    format!("..{tail}")
}

/// Index of the first file listed in a sidebar with room for `visible` rows.
fn sidebar_first(selected: usize, visible: usize, len: usize) -> usize {
    selected
        .saturating_add(1)
        .saturating_sub(visible)
        .min(len.saturating_sub(visible))
}

/// The file listed at terminal row `row` of a sidebar `height` rows tall, or
/// `None` on its border or below the last file.
fn sidebar_file_at(row: u16, height: usize, selected: usize, len: usize) -> Option<usize> {
    let visible = height.saturating_sub(2);
    let listed = (row as usize).checked_sub(1).filter(|r| *r < visible)?;
    let file = sidebar_first(selected, visible, len) + listed;
    (file < len).then_some(file)
}

/// The file sidebar: a bordered list of changed files, each row showing its
/// status letter and (truncated) path with right-aligned `+adds -dels` counts. The selected row
/// is drawn as a reversed/bold bar. Empty diffs render an empty list.
/// The list scrolls to keep the selected file in view.
fn sidebar(
    summaries: &[FileSummary],
    selected: usize,
    theme: &Theme,
    height: u16,
) -> Paragraph<'static> {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" files ")
        .style(Style::default().fg(Color::White));
    // Inner content width = sidebar width minus the two border columns.
    let inner_w = (SIDEBAR_W as usize).saturating_sub(2);

    let visible = height.saturating_sub(2) as usize;
    let start = sidebar_first(selected, visible, summaries.len());
    let mut rows: Vec<Line<'static>> = Vec::new();
    for (i, s) in summaries.iter().enumerate().skip(start).take(visible) {
        let counts = format!("+{} -{}", s.additions, s.deletions);
        // Reserve room for the counts (plus a one-column gap); the rest is the
        // path budget.
        let path_budget = inner_w.saturating_sub(counts.len() + 3).max(1);
        let path = format!(
            "{} {}",
            if s.reviewed { '✓' } else { s.status.letter() },
            truncate_path(&s.path, path_budget)
        );
        let pad = inner_w.saturating_sub(Span::raw(&path).width() + counts.len());

        if i == selected {
            // Selected: one reversed+bold span spanning the inner width.
            let text = format!("{path}{}{counts}", " ".repeat(pad));
            rows.push(Line::from(Span::styled(
                text,
                Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
            )));
        } else {
            rows.push(Line::from(vec![
                Span::raw(path),
                Span::raw(" ".repeat(pad)),
                Span::styled(format!("+{}", s.additions), Style::default().fg(theme.add)),
                Span::raw(" "),
                Span::styled(
                    format!("-{}", s.deletions),
                    Style::default().fg(theme.remove),
                ),
            ]));
        }
    }

    Paragraph::new(rows).block(block)
}

/// The 1-line status bar: file position, scroll position, active toggles, and
/// pointers to the sidebar and help dialog.
#[allow(clippy::too_many_arguments)]
fn status_bar(
    file_count: usize,
    selected_file: usize,
    offset: usize,
    max_offset: usize,
    opts: &RenderOptions,
    wrap: bool,
    theme: &Theme,
    live_on: bool,
    live_toggleable: bool,
    comment_count: usize,
    findings: (usize, bool),
    reviewed_count: usize,
) -> Paragraph<'static> {
    let pct = if max_offset == 0 {
        100
    } else {
        offset
            .saturating_mul(100)
            .checked_div(max_offset)
            .unwrap_or(100)
            .min(100)
    };

    // Show only the toggles that are currently ON, mirroring the help labels.
    // A layout chip is shown for the non-default layouts; the default stack
    // layout stays implicit (no indicator).
    let mut active: Vec<&str> = Vec::new();
    match opts.mode {
        LayoutMode::Split => active.push("SPLIT"),
        LayoutMode::Vertical => active.push("VERT"),
        LayoutMode::Stack => {}
    }
    if opts.line_numbers {
        active.push("LN");
    }
    if wrap {
        active.push("WRAP");
    }
    if opts.hunk_headers {
        active.push("HDR");
    }
    if opts.context_collapsed {
        active.push("COLLAPSE");
    }
    let toggles = if active.is_empty() {
        "-".to_string()
    } else {
        active.join(" ")
    };

    // 1-based file position; an empty diff shows 0/0.
    let pos = if file_count == 0 {
        0
    } else {
        selected_file + 1
    };
    // The key that adds a comment, until there are some to count.
    let comments = match comment_count {
        0 => "a comment".to_string(),
        1 => "1 comment".to_string(),
        n => format!("{n} comments"),
    };
    let findings = match findings {
        (0, _) => String::new(),
        (1, true) => "1 finding hidden (F)  ".to_string(),
        (n, true) => format!("{n} findings hidden (F)  "),
        (1, false) => "1 finding (. go)  ".to_string(),
        (n, false) => format!("{n} findings (. next)  "),
    };
    let reviewed = match reviewed_count {
        0 => String::new(),
        n => format!("  {n} reviewed"),
    };
    let text = format!(
        " file {pos}/{file_count}{reviewed}  {pct}%  [{toggles}]  {findings}{comments}  o fold  s sidebar  e edit  ? help "
    );
    let base = Style::default()
        .fg(theme.status_fg)
        .bg(theme.status_bg)
        .add_modifier(Modifier::BOLD);
    // LIVE indicator: a reversed chip when auto-refresh is polling so it stands
    // out regardless of theme; greyed out otherwise — both when it is off and
    // when the source can never go live (`L` is a no-op there).
    let live_style = if live_on {
        base.add_modifier(Modifier::REVERSED)
    } else if live_toggleable {
        // Off, but `L` can enable it: normal (non-bold) status color.
        base.remove_modifier(Modifier::BOLD)
    } else {
        // Source can never go live (`L` is a no-op): greyed out.
        base.remove_modifier(Modifier::BOLD).fg(Color::DarkGray)
    };
    // The Paragraph-level style fills the rest of the row with the status bg;
    // the spans paint their own styles on top.
    Paragraph::new(Line::from(vec![
        Span::styled(text, base),
        Span::styled(" LIVE ", live_style),
    ]))
    .style(base)
}

/// Render the centered, bordered help overlay listing every keybinding. The
/// active theme name is shown so the user can see what `t` will be switching from.
fn render_help(frame: &mut Frame, area: Rect, active_theme: &str, scroll: u16) {
    let mut lines: Vec<Line<'static>> = HELP.iter().map(|s| Line::from(*s)).collect();
    lines.push(Line::from(format!("  theme: {active_theme}")));

    // Size the box to its content, clamped to the available area.
    let content_width = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let width = (content_width + 4).min(area.width);
    let height = (lines.len() as u16 + 2).min(area.height);
    let popup = centered_rect(width, height, area);

    let title = if help_max_scroll(area.height) > 0 {
        " help (j/k scroll, q close) "
    } else {
        " help (q close) "
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .style(Style::default().fg(Color::White).bg(Color::Black));
    // Clear the cells behind the popup so the diff does not bleed through.
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(block).scroll((scroll, 0)),
        popup,
    );
}

/// How far the help overlay can scroll in a terminal `height` rows tall: its
/// text, the theme line, and two border rows, less what fits.
fn help_max_scroll(height: u16) -> u16 {
    (HELP.len() as u16 + 3).saturating_sub(height)
}

const HELP: &[&str] = &[
    "  q / Ctrl-C    quit   (Esc clears a search first)",
    "  ?             this help",
    "",
    "  j / Down      scroll down",
    "  k / Up        scroll up",
    "  Space / PgDn  page down",
    "  PgUp          page up",
    "  d / u         half page down / up",
    "  Left / Right  scroll horizontally   (‹ and › mark where a line goes on)",
    "  g / Home      jump to top",
    "  G / End       jump to bottom",
    "",
    "  Tab / ]       next file",
    "  Shift-Tab / [ previous file",
    "  } / {         next / prev hunk",
    "  s             toggle sidebar",
    "",
    "  /   search   (n / N next / prev)",
    "  n   toggle line numbers",
    "  w   toggle line wrap",
    "  H   toggle hunk headers",
    "  c   toggle context collapse",
    "  o / Enter   toggle fold",
    "  O   expand all folds",
    "  C   collapse all folds",
    "  m   cycle layout auto/split/stack/vertical",
    "  t   theme selector",
    "",
    "  a   comment on a line   (then j/k move, Enter write)",
    "      Enter / x   edit / delete the comment on this line",
    "      Left / Right   old / new side in split layout",
    "      v   comment on several lines   (then j/k extend)",
    "      E   suggest an edit of these lines, in $EDITOR",
    "      Ctrl-J   start a new line in a comment",
    "  A   comment on the change as a whole",
    "  . / ,   next / previous comment",
    "      f / x   on your agent's finding: have it fixed / dismiss it",
    "  F   hide / show your agent's findings",
    "  S   send the comments to your agent, or a review to GitHub or GitLab",
    "  y   copy all comments (OSC52); quitting sends or prints them",
    "  R   mark the file reviewed (folds it) / not reviewed",
    "",
    "  e   open file in $EDITOR at this line",
    "  r   reload the diff from its source",
    "  L   toggle live auto-refresh",
    "  B   blame gutter (unified layout)",
    "  Ctrl-Z   suspend",
    "",
    "  click   select a file or a line / toggle a fold",
    "  drag    select lines; release copies (OSC52)",
    "",
];

/// Render the centered theme-selector overlay: the curated catalog with the
/// cursor row highlighted and the currently-active theme marked. Mirrors the
/// help overlay's centered, cleared, bordered popup.
fn render_theme_selector(
    frame: &mut Frame,
    area: Rect,
    catalog: &[Theme],
    cursor: usize,
    active: &str,
) {
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(catalog.len() + 2);
    lines.push(Line::from("  Theme  (Enter apply, Esc cancel)".to_string()));
    lines.push(Line::from(""));
    for (i, t) in catalog.iter().enumerate() {
        // Marker column: `>` cursor row, `*` the active theme, else blank.
        let marker = if i == cursor { '>' } else { ' ' };
        let active_mark = if t.name == active { " *" } else { "" };
        let text = format!("  {marker} {}{active_mark}", t.name);
        if i == cursor {
            lines.push(Line::from(Span::styled(
                text,
                Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
            )));
        } else {
            lines.push(Line::from(text));
        }
    }

    let width = 36.min(area.width);
    let height = (lines.len() as u16 + 2).min(area.height);
    let popup = centered_rect(width, height, area);

    let block = Block::default()
        .borders(Borders::ALL)
        .title(" themes ")
        .style(Style::default().fg(Color::White).bg(Color::Black));
    frame.render_widget(Clear, popup);
    frame.render_widget(Paragraph::new(lines).block(block), popup);
}

/// The menu for where a pull request's comments go.
fn render_send_menu(
    frame: &mut Frame,
    area: Rect,
    forge: Forge,
    choice: usize,
    comment_count: usize,
) {
    let mut lines = vec![
        Line::from(format!("  Send {}", count_label(comment_count))),
        Line::from(""),
    ];
    for (index, &target) in SEND_CHOICES.iter().enumerate() {
        let name = send_choice_label(target, forge);
        let style = if index == choice {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::default()
        };
        lines.push(Line::styled(format!("  {name}  "), style));
    }
    lines.push(Line::from(""));
    lines.push(Line::from("  j/k choose  Enter send  Esc cancel"));
    let popup = centered_rect(40, lines.len() as u16 + 2, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" send review ")
        .style(Style::default().fg(Color::White).bg(Color::Black));
    frame.render_widget(Clear, popup);
    frame.render_widget(Paragraph::new(lines).block(block), popup);
}

/// A `width` x `height` rectangle centered within `area`.
fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    Rect {
        x,
        y,
        width: width.min(area.width),
        height: height.min(area.height),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::render_diff;
    use crate::tui::backend::TestBackend;
    use crate::tui::Terminal;

    // A 3-file diff so the sidebar lists multiple entries with varied counts.
    const MULTI_FILE: &str = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,4 @@
 fn one() {}
-fn two() {}
+fn two() -> u8 { 2 }
+fn three() {}
 fn end() {}
diff --git a/src/main.rs b/src/main.rs
index 3333333..4444444 100644
--- a/src/main.rs
+++ b/src/main.rs
@@ -1 +1,2 @@
 fn main() {}
+// note
diff --git a/README.md b/README.md
index 5555555..6666666 100644
--- a/README.md
+++ b/README.md
@@ -1,2 +1,1 @@
-old title
-old body
+new title
";

    #[test]
    fn editor_command_prefers_visual_over_editor() {
        let (prog, args) = editor_command(Some("nvim"), Some("vi"));
        assert_eq!(prog, "nvim");
        assert!(args.is_empty());
    }

    #[test]
    fn editor_command_falls_back_to_editor_then_vi() {
        let (prog, _) = editor_command(None, Some("emacs"));
        assert_eq!(prog, "emacs");

        let (prog, args) = editor_command(None, None);
        assert_eq!(prog, "vi");
        assert!(args.is_empty());

        // Blank/whitespace specs are ignored, falling through to the next source.
        let (prog, _) = editor_command(Some("   "), Some("nano"));
        assert_eq!(prog, "nano");
        let (prog, _) = editor_command(Some(""), None);
        assert_eq!(prog, "vi");
    }

    #[test]
    fn editor_command_splits_multiword_spec() {
        // A multi-word spec splits into program + base args; the caller appends
        // the file path, so the resolver must NOT include it.
        let (prog, args) = editor_command(Some("code -w --reuse-window"), None);
        assert_eq!(prog, "code");
        assert_eq!(args, vec!["-w".to_string(), "--reuse-window".to_string()]);
    }

    #[test]
    fn editor_argv_places_terminator_before_path() {
        let (program, args) =
            editor_invocation(None, Some("vim -f"), Path::new("+!touch PWN"), None);
        assert_eq!(program, "vim");
        assert_eq!(
            args,
            vec![
                OsString::from("-f"),
                OsString::from("--"),
                OsString::from("+!touch PWN")
            ]
        );
    }

    #[test]
    fn review_path_uses_repo_root_or_authoritative_target() {
        let summary = FileSummary {
            path: "sub/file.rs".to_string(),
            path_bytes: b"sub/file.rs".to_vec(),
            status: FileStatus::Modified,
            additions: 0,
            deletions: 0,
            reviewed: false,
        };
        let rooted = ReviewContext {
            repo_root: Some(PathBuf::from("/repo")),
            ..ReviewContext::default()
        };
        assert_eq!(
            review_path(&rooted, &summary),
            PathBuf::from("/repo/sub/file.rs")
        );

        let direct = ReviewContext {
            repo_root: Some(PathBuf::from("/repo")),
            editor_target: Some(PathBuf::from("/tmp/right.rs")),
            ..ReviewContext::default()
        };
        assert_eq!(
            review_path(&direct, &summary),
            PathBuf::from("/tmp/right.rs")
        );
    }

    #[test]
    fn explicit_cli_view_flags_win_over_saved_state() {
        let mut opts = RenderOptions::default();
        let mut wrap = true;
        let state = ViewState {
            line_numbers: true,
            wrap_lines: false,
            hunk_headers: true,
            context_collapsed: true,
        };
        let overrides = ConfigOverrides {
            line_numbers: Some(false),
            wrap_lines: Some(true),
            hunk_headers: Some(false),
            ..ConfigOverrides::default()
        };
        opts.line_numbers = false;
        opts.hunk_headers = false;
        apply_saved_view_state(
            &mut opts,
            &mut wrap,
            Some(state),
            SetInFile::default(),
            &overrides,
        );
        assert!(!opts.line_numbers);
        assert!(!opts.hunk_headers);
        assert!(wrap);
        assert!(opts.context_collapsed);
    }

    #[test]
    fn settings_from_a_config_file_win_over_saved_state() {
        let state = ViewState {
            line_numbers: false,
            wrap_lines: true,
            hunk_headers: false,
            context_collapsed: true,
        };
        let start = |line_numbers, wrap_lines, hunk_headers| {
            let set_in_file = SetInFile {
                line_numbers,
                wrap_lines,
                hunk_headers,
            };
            // The configuration says the opposite of the saved state.
            let mut opts = RenderOptions {
                line_numbers: true,
                hunk_headers: true,
                ..RenderOptions::default()
            };
            let mut wrap = false;
            let flags = ConfigOverrides::default();
            apply_saved_view_state(&mut opts, &mut wrap, Some(state), set_in_file, &flags);
            assert!(opts.context_collapsed, "no config key sets this");
            (opts.line_numbers, wrap, opts.hunk_headers)
        };
        assert_eq!(start(false, false, false), (false, true, false));
        assert_eq!(start(true, false, false), (true, true, false));
        assert_eq!(start(false, true, false), (false, false, false));
        assert_eq!(start(false, false, true), (false, true, true));
    }

    #[test]
    fn saved_state_wins_over_the_built_in_defaults() {
        let mut opts = RenderOptions::default();
        let mut wrap = false;
        let state = ViewState {
            line_numbers: false,
            wrap_lines: true,
            hunk_headers: false,
            context_collapsed: true,
        };
        apply_saved_view_state(
            &mut opts,
            &mut wrap,
            Some(state),
            SetInFile::default(),
            &ConfigOverrides::default(),
        );
        assert!(!opts.line_numbers);
        assert!(!opts.hunk_headers);
        assert!(wrap);
        assert!(opts.context_collapsed);
    }

    #[test]
    fn live_theme_selection_preserves_transparent_background() {
        let opaque = Theme::default();
        assert_ne!(opaque.add_bg, Color::Reset);
        let transparent = selected_theme(opaque, true);
        assert_eq!(transparent.add_bg, Color::Reset);
        assert_eq!(transparent.remove_bg, Color::Reset);
    }

    #[test]
    fn explicit_live_enables_two_file_source_and_errors_are_visible() {
        assert!(!initial_live_enabled(
            DiffSource::TwoFile,
            true,
            false,
            true
        ));
        assert!(initial_live_enabled(DiffSource::TwoFile, true, true, true));
        assert!(!initial_live_enabled(
            DiffSource::TwoFile,
            false,
            true,
            true
        ));
        assert!(!initial_live_enabled(DiffSource::Fixed, true, true, true));
        assert_eq!(
            status_notice(None, None, Some("reload failed: git diff failed")),
            Some("reload failed: git diff failed")
        );
        assert_eq!(
            status_notice(Some("/query"), None, Some("reload failed")),
            Some("/query")
        );
    }

    #[test]
    fn panic_cleanup_emits_disable_mouse_capture_sequence() {
        let mut bytes = Vec::new();
        write_input_modes_disable(&mut bytes).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(
            text.contains("\x1b[?1000l"),
            "mouse disable missing: {text:?}"
        );
    }

    #[test]
    fn visual_rows_count_wrap_and_reach_past_u16() {
        let lines = vec![Line::from("abcdefghij"), Line::from("x")];
        let wrapped = VisualRows::build(&lines, &[], 5, true);
        assert_eq!(wrapped.starts, vec![0, 2]);
        assert_eq!(wrapped.total, 3);
        assert_eq!(wrapped.logical_at(1), (0, 1));
        assert_eq!(wrapped.logical_at(2), (1, 0));

        let large = vec![Line::from("x"); 70_000];
        let rows = VisualRows::build(&large, &[], 80, false);
        assert_eq!(rows.visual_start(65_536), 65_536);
        assert_eq!(rows.logical_at(69_999), (69_999, 0));
    }

    #[test]
    fn renders_sidebar_and_main_view() {
        let model = parse_unified_diff_colored(MULTI_FILE);
        let highlighter = Highlighter::new();
        let theme = Theme::default();
        let catalog = crate::theme::catalog();
        let opts = RenderOptions::default();
        let rendered = render_diff(&model, &highlighter, &theme, &opts, &HashSet::new(), 80);
        let summaries = file_summaries(&model);

        // Select the second file and scroll the main view to its start.
        let selected_file = 1;
        let offset = rendered.file_starts[selected_file];
        let blame_empty: HashMap<usize, Vec<crate::blame::BlameLine>> = HashMap::new();
        let blame_keys_empty: HashMap<usize, (usize, usize)> = HashMap::new();
        let visual_rows = VisualRows::build(&rendered.lines, &rendered.line_rows, 80, false);
        let view = ReviewFrame {
            lines: &rendered.lines,
            line_rows: &rendered.line_rows,
            summaries: &summaries,
            opts: &opts,
            theme: &theme,
            file_count: model.files.len(),
            selected_file,
            offset,
            h_offset: 0,
            total: rendered.lines.len(),
            visual_rows: &visual_rows,
            wrap: false,
            sidebar_visible: true,
            show_help: false,
            help_scroll: 0,
            show_theme_selector: false,
            catalog: &catalog,
            theme_cursor: 0,
            search_matches: &[],
            search_current: None,
            search_status: None,
            prompt_above: &[],
            selection: None,
            notice: None,
            reload_notice: None,
            cursor: Vec::new(),
            comment_count: 0,
            findings: (0, false),
            reviewed_count: 0,
            agent_waiting: false,
            send_menu: None,
            blame_on: false,
            blame_cache: &blame_empty,
            blame_keys: &blame_keys_empty,
            blame_now: 0,
            live_on: false,
            live_toggleable: false,
        };

        let backend = TestBackend::new(80, 16);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                draw_review(f, &view);
            })
            .unwrap();

        insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn blame_gutter_renders_the_author_when_on() {
        let model = parse_unified_diff_colored(MULTI_FILE);
        let highlighter = Highlighter::new();
        let theme = Theme::default();
        let catalog = crate::theme::catalog();
        let opts = RenderOptions::default(); // stack -> produces blame_keys
        let rendered = render_diff(&model, &highlighter, &theme, &opts, &HashSet::new(), 80);
        assert!(
            !rendered.blame_keys.is_empty(),
            "stack render yields blame keys"
        );

        // Attribute every new-side line of every file to "Grace".
        let blines: Vec<crate::blame::BlameLine> = (0..200)
            .map(|_| crate::blame::BlameLine {
                author: "Grace".to_string(),
                time: 0,
            })
            .collect();
        let mut blame_cache: HashMap<usize, Vec<crate::blame::BlameLine>> = HashMap::new();
        for f in 0..model.files.len() {
            blame_cache.insert(f, blines.clone());
        }
        let summaries = file_summaries(&model);
        let visual_rows = VisualRows::build(&rendered.lines, &rendered.line_rows, 80, false);
        let view = ReviewFrame {
            lines: &rendered.lines,
            line_rows: &rendered.line_rows,
            summaries: &summaries,
            opts: &opts,
            theme: &theme,
            file_count: model.files.len(),
            selected_file: 0,
            offset: 0,
            h_offset: 0,
            total: rendered.lines.len(),
            visual_rows: &visual_rows,
            wrap: false,
            sidebar_visible: false, // full width to the diff + blame column
            show_help: false,
            help_scroll: 0,
            show_theme_selector: false,
            catalog: &catalog,
            theme_cursor: 0,
            search_matches: &[],
            search_current: None,
            search_status: None,
            prompt_above: &[],
            selection: None,
            notice: None,
            reload_notice: None,
            cursor: Vec::new(),
            comment_count: 0,
            findings: (0, false),
            reviewed_count: 0,
            agent_waiting: false,
            send_menu: None,
            blame_on: true,
            blame_cache: &blame_cache,
            blame_keys: &rendered.blame_keys,
            blame_now: 0,
            live_on: false,
            live_toggleable: false,
        };

        let backend = TestBackend::new(80, 16);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                draw_review(f, &view);
            })
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            text.contains("Grace"),
            "the blame author should render in the gutter column"
        );
    }

    #[test]
    fn effective_mode_resolves_explicit_and_auto() {
        // Explicit modes ignore width.
        assert_eq!(effective_mode("split", 1), LayoutMode::Split);
        assert_eq!(effective_mode("stack", 9999), LayoutMode::Stack);
        assert_eq!(effective_mode("unified", 9999), LayoutMode::Stack);
        assert_eq!(effective_mode("vertical", 1), LayoutMode::Vertical);
        // Auto (and unknown values) switch at AUTO_SPLIT_MIN.
        assert_eq!(
            effective_mode("auto", AUTO_SPLIT_MIN - 1),
            LayoutMode::Stack
        );
        assert_eq!(effective_mode("auto", AUTO_SPLIT_MIN), LayoutMode::Split);
        assert_eq!(effective_mode("bogus", AUTO_SPLIT_MIN), LayoutMode::Split);
    }

    #[test]
    fn main_content_width_accounts_for_sidebar() {
        // Wide enough: full width minus the sidebar.
        assert_eq!(main_content_width(160, true), 160 - SIDEBAR_W);
        // Sidebar hidden: full width.
        assert_eq!(main_content_width(160, false), 160);
        // Too narrow for the sidebar: it is dropped, so full width.
        assert_eq!(main_content_width(30, true), 30);
        assert_eq!(diff_content_width(100, true, false, true), 82);
        assert_eq!(diff_content_width(100, false, false, true), 100);
        assert_eq!(diff_content_width(100, true, true, true), 100);
    }

    #[test]
    fn scroll_offset_line_and_page_movement() {
        let fs: &[usize] = &[];
        let hs: &[usize] = &[];
        // Down/j increments and clamps at max_offset (at max, stays).
        assert_eq!(scroll_offset(KeyCode::Char('j'), 0, 10, 5, fs, hs), Some(1));
        assert_eq!(scroll_offset(KeyCode::Down, 5, 10, 5, fs, hs), Some(5));
        // Up/k saturates at 0.
        assert_eq!(scroll_offset(KeyCode::Char('k'), 0, 10, 5, fs, hs), Some(0));
        // Page down/up by `page`, clamped.
        assert_eq!(
            scroll_offset(KeyCode::Char(' '), 0, 4, 100, fs, hs),
            Some(4)
        );
        assert_eq!(scroll_offset(KeyCode::PageUp, 3, 10, 100, fs, hs), Some(0));
        // Half-page d/u move by page/2 (>= 1), clamped.
        assert_eq!(
            scroll_offset(KeyCode::Char('d'), 0, 10, 100, fs, hs),
            Some(5)
        );
        assert_eq!(
            scroll_offset(KeyCode::Char('u'), 4, 10, 100, fs, hs),
            Some(0)
        );
        // page/2 floors to 1 so `d` always advances.
        assert_eq!(
            scroll_offset(KeyCode::Char('d'), 0, 1, 100, fs, hs),
            Some(1)
        );
        // Home/g -> 0 (vim `gg` lands there too), End/G -> max_offset.
        assert_eq!(
            scroll_offset(KeyCode::Char('g'), 50, 10, 80, fs, hs),
            Some(0)
        );
        assert_eq!(
            scroll_offset(KeyCode::Char('G'), 0, 10, 80, fs, hs),
            Some(80)
        );
        // A non-scroll key returns None so the caller handles it.
        assert_eq!(scroll_offset(KeyCode::Char('x'), 0, 10, 80, fs, hs), None);
        assert_eq!(
            scroll_offset(KeyCode::End, 0, 20, 70_000, fs, hs),
            Some(70_000),
            "viewport state must reach rows past u16::MAX"
        );
    }

    #[test]
    fn scroll_offset_file_navigation() {
        // Three files starting at rows 0, 10, 25.
        let fs: &[usize] = &[0, 10, 25];
        let hs: &[usize] = &[];
        // Tab from the first file jumps to the second file's start.
        assert_eq!(scroll_offset(KeyCode::Tab, 0, 10, 100, fs, hs), Some(10));
        // Tab past the last file clamps to the last file's start.
        assert_eq!(
            scroll_offset(KeyCode::Char(']'), 25, 10, 100, fs, hs),
            Some(25)
        );
        // BackTab from the second file goes to the first.
        assert_eq!(
            scroll_offset(KeyCode::BackTab, 10, 10, 100, fs, hs),
            Some(0)
        );
        // A file that starts past max_offset is still put at the top, or it
        // could never become the active file.
        assert_eq!(scroll_offset(KeyCode::Tab, 0, 10, 5, fs, hs), Some(10));
        assert_eq!(scroll_offset(KeyCode::Tab, 10, 10, 5, fs, hs), Some(25));
        // Stepping down from there stays put rather than jumping back up.
        assert_eq!(scroll_offset(KeyCode::Down, 25, 10, 5, fs, hs), Some(25));
        assert_eq!(scroll_offset(KeyCode::Up, 25, 10, 5, fs, hs), Some(24));
        // With no files, Tab/BackTab are not handled here (return None).
        assert_eq!(scroll_offset(KeyCode::Tab, 0, 10, 100, &[], hs), None);
    }

    #[test]
    fn scroll_offset_hunk_navigation() {
        let fs: &[usize] = &[0];
        // Two hunks starting at rows 3 and 12 (the file header occupies rows 0..3).
        let hs: &[usize] = &[3, 12];
        // From the top (above the first hunk) `}` reaches the FIRST hunk, not the
        // second — the file-header region must not be treated as "on hunk 0".
        assert_eq!(
            scroll_offset(KeyCode::Char('}'), 0, 10, 100, fs, hs),
            Some(3)
        );
        // `}` on the first hunk advances to the second.
        assert_eq!(
            scroll_offset(KeyCode::Char('}'), 3, 10, 100, fs, hs),
            Some(12)
        );
        // `}` past the last hunk clamps to it.
        assert_eq!(
            scroll_offset(KeyCode::Char('}'), 12, 10, 100, fs, hs),
            Some(12)
        );
        // `{` steps back to the previous hunk.
        assert_eq!(
            scroll_offset(KeyCode::Char('{'), 12, 10, 100, fs, hs),
            Some(3)
        );
        // `{` from inside a hunk lands on that hunk's own start (vim `{` feel),
        // not the previous hunk: cursor at row 15 inside the hunk at row 12.
        let hs3: &[usize] = &[3, 12, 20];
        assert_eq!(
            scroll_offset(KeyCode::Char('{'), 15, 10, 100, fs, hs3),
            Some(12)
        );
        // With no hunks, `{`/`}` are not handled (return None).
        assert_eq!(scroll_offset(KeyCode::Char('}'), 0, 10, 100, fs, &[]), None);
    }

    #[test]
    fn format_blame_cell_fits_width_padding_and_truncation() {
        // Fits: author left-aligned, age after a space, padded to width.
        assert_eq!(format_blame_cell("Ada", "3d", 10), "Ada     3d");
        // Long author truncated to leave room for " " + age.
        assert_eq!(format_blame_cell("Alexandria", "3d", 10), "Alexand 3d");
        // Tight width clamps the whole cell to `width`.
        assert_eq!(format_blame_cell("Bob", "10mo", 5), "B 10m");
        // Output is always exactly `width` columns.
        assert_eq!(format_blame_cell("x", "1y", 12).chars().count(), 12);
    }

    #[test]
    fn wheel_scroll_maps_scroll_events_and_ignores_others() {
        use crate::tui::crossterm::event::MouseEventKind;
        // Down advances by step, clamped at max; Up backs off toward 0.
        assert_eq!(wheel_scroll(MouseEventKind::ScrollDown, 0, 3, 10), Some(3));
        assert_eq!(wheel_scroll(MouseEventKind::ScrollDown, 9, 3, 10), Some(10));
        assert_eq!(wheel_scroll(MouseEventKind::ScrollUp, 2, 3, 10), Some(0));
        // A non-scroll mouse event (e.g. a move) is not handled here.
        assert_eq!(wheel_scroll(MouseEventKind::Moved, 5, 3, 10), None);
    }

    #[test]
    fn apply_live_fetch_rebuilds_only_on_change() {
        let diff = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n";
        // Unchanged text -> None: nothing to apply, so the live block is skipped
        // and (the point of #76) `git blame` is NOT refetched on an idle poll.
        assert!(apply_live_fetch(diff, diff).is_none());
        // A real change -> Some(model): the caller rebuilds and, if blame is on,
        // refetches blame inside this same branch.
        let changed = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+c\n";
        assert!(apply_live_fetch(diff, changed).is_some());
        // Going from empty to non-empty (and back) both count as changes.
        assert!(apply_live_fetch("", diff).is_some());
        assert!(apply_live_fetch("", "").is_none());
    }

    #[test]
    fn plan_blame_reuse_reuses_unchanged_refetches_changed_and_remaps_indices() {
        use crate::blame::BlameLine;
        let bx = vec![BlameLine {
            author: "ax".into(),
            time: 1,
        }];
        let by = vec![BlameLine {
            author: "ay".into(),
            time: 2,
        }];
        let xy = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n\
                  diff --git a/y b/y\n--- a/y\n+++ b/y\n@@ -1 +1 @@\n-c\n+d\n";
        let old = build_model(xy);
        let cache: HashMap<usize, Vec<BlameLine>> =
            HashMap::from([(0, bx.clone()), (1, by.clone())]);

        // Identical model: both files reused, nothing to fetch.
        let (reused, to_fetch) = plan_blame_reuse(&old, &old, &cache);
        assert!(to_fetch.is_empty());
        assert_eq!(reused.get(&0), Some(&bx));
        assert_eq!(reused.get(&1), Some(&by));

        // y's content changed: only y (index 1) is refetched; x is reused.
        let xy2 = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n\
                   diff --git a/y b/y\n--- a/y\n+++ b/y\n@@ -1 +1 @@\n-c\n+CHANGED\n";
        let (reused, to_fetch) = plan_blame_reuse(&old, &build_model(xy2), &cache);
        assert_eq!(to_fetch, vec![1]);
        assert_eq!(reused.get(&0), Some(&bx));
        assert!(!reused.contains_key(&1));

        // Files reordered to (y, x): carried blame is remapped to the new indices.
        let yx = "diff --git a/y b/y\n--- a/y\n+++ b/y\n@@ -1 +1 @@\n-c\n+d\n\
                  diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n";
        let (reused, to_fetch) = plan_blame_reuse(&old, &build_model(yx), &cache);
        assert!(to_fetch.is_empty());
        assert_eq!(reused.get(&0), Some(&by)); // new index 0 is now y
        assert_eq!(reused.get(&1), Some(&bx)); // new index 1 is now x

        // No prior cache entry -> every file must be fetched.
        let (reused, to_fetch) = plan_blame_reuse(&old, &old, &HashMap::new());
        assert!(reused.is_empty());
        assert_eq!(to_fetch, vec![0, 1]);
    }

    #[test]
    fn next_layout_mode_cycles_auto_split_stack_vertical() {
        assert_eq!(next_layout_mode("auto"), "split");
        assert_eq!(next_layout_mode("split"), "stack");
        assert_eq!(next_layout_mode("stack"), "vertical");
        assert_eq!(next_layout_mode("unified"), "vertical"); // alias for stack
        assert_eq!(next_layout_mode("vertical"), "auto");
        assert_eq!(next_layout_mode("bogus"), "auto");
    }

    #[test]
    fn h_scroll_offset_moves_within_bounds_and_respects_wrap() {
        // Right advances by step, clamped at max; Left backs off toward 0.
        assert_eq!(h_scroll_offset(KeyCode::Right, 0, 8, 512, false), Some(8));
        assert_eq!(
            h_scroll_offset(KeyCode::Right, 510, 8, 512, false),
            Some(512)
        );
        assert_eq!(h_scroll_offset(KeyCode::Left, 4, 8, 512, false), Some(0));
        // Wrapping disables horizontal scroll.
        assert_eq!(h_scroll_offset(KeyCode::Right, 0, 8, 512, true), None);
        // Other keys are not horizontal-scroll keys.
        assert_eq!(h_scroll_offset(KeyCode::Char('j'), 0, 8, 512, false), None);
    }

    #[test]
    fn renders_auto_split_when_wide() {
        // `auto` at a wide main width selects split; render the full frame the
        // way run_loop would (mode resolved, then drawn) so the snapshot covers
        // the split main view + the SPLIT status-bar indicator.
        let model = parse_unified_diff_colored(MULTI_FILE);
        let highlighter = Highlighter::new();
        let theme = Theme::default();
        let catalog = crate::theme::catalog();

        // Sidebar hidden so the whole 130-col width is the main content; auto
        // then resolves to split (130 >= AUTO_SPLIT_MIN).
        let sidebar_visible = false;
        let main_width = main_content_width(130, sidebar_visible);
        let mode = effective_mode("auto", main_width);
        assert_eq!(
            mode,
            LayoutMode::Split,
            "auto should pick split at 130 cols"
        );

        let opts = RenderOptions {
            mode,
            ..RenderOptions::default()
        };
        let rendered = render_diff(
            &model,
            &highlighter,
            &theme,
            &opts,
            &HashSet::new(),
            main_width,
        );
        let summaries = file_summaries(&model);
        let blame_empty: HashMap<usize, Vec<crate::blame::BlameLine>> = HashMap::new();
        let blame_keys_empty: HashMap<usize, (usize, usize)> = HashMap::new();
        let visual_rows =
            VisualRows::build(&rendered.lines, &rendered.line_rows, main_width, false);
        let view = ReviewFrame {
            lines: &rendered.lines,
            line_rows: &rendered.line_rows,
            summaries: &summaries,
            opts: &opts,
            theme: &theme,
            file_count: model.files.len(),
            selected_file: 0,
            offset: 0,
            h_offset: 0,
            total: rendered.lines.len(),
            visual_rows: &visual_rows,
            wrap: false,
            sidebar_visible,
            show_help: false,
            help_scroll: 0,
            show_theme_selector: false,
            catalog: &catalog,
            theme_cursor: 0,
            search_matches: &[],
            search_current: None,
            search_status: None,
            prompt_above: &[],
            selection: None,
            notice: None,
            reload_notice: None,
            cursor: Vec::new(),
            comment_count: 0,
            findings: (0, false),
            reviewed_count: 0,
            agent_waiting: false,
            send_menu: None,
            blame_on: false,
            blame_cache: &blame_empty,
            blame_keys: &blame_keys_empty,
            blame_now: 0,
            live_on: false,
            live_toggleable: false,
        };

        let backend = TestBackend::new(130, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                draw_review(f, &view);
            })
            .unwrap();

        insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn editor_opens_at_the_line_in_each_known_editor_syntax() {
        let argv = |editor: &str, line| {
            let (program, args) = editor_invocation(None, Some(editor), Path::new("/r/a.rs"), line);
            let mut argv = vec![program];
            argv.extend(args.into_iter().map(|arg| arg.into_string().unwrap()));
            argv.join(" ")
        };
        assert_eq!(argv("nvim", Some(42)), "nvim +42 /r/a.rs");
        assert_eq!(
            argv("/usr/bin/vim -f", Some(42)),
            "/usr/bin/vim -f +42 /r/a.rs"
        );
        assert_eq!(argv("code -w", Some(42)), "code -w --goto /r/a.rs:42");
        assert_eq!(argv("hx", Some(42)), "hx /r/a.rs:42");
        // Unknown editor, or no line on screen: just the file.
        assert_eq!(argv("ed", Some(42)), "ed /r/a.rs");
        assert_eq!(argv("nvim", None), "nvim /r/a.rs");
    }

    #[test]
    fn sidebar_click_maps_rows_to_files() {
        // Height 5 leaves 3 listed rows (1..=3) between the borders.
        assert_eq!(sidebar_file_at(0, 5, 0, 10), None);
        assert_eq!(sidebar_file_at(1, 5, 0, 10), Some(0));
        assert_eq!(sidebar_file_at(3, 5, 0, 10), Some(2));
        assert_eq!(sidebar_file_at(4, 5, 0, 10), None);
        // With file 5 selected the list has scrolled to show files 3, 4, 5.
        assert_eq!(sidebar_file_at(1, 5, 5, 10), Some(3));
        // Below the last file of a short list.
        assert_eq!(sidebar_file_at(3, 5, 0, 2), None);
    }

    /// The diff of files given as path, old text, and new text. It has the whole
    /// files, like the diffs of local changes.
    fn local_diff(files: &[(&str, &str, &str)]) -> DiffModel {
        let diff = |(path, old, new): &(&str, &str, &str)| {
            let changes = similar::TextDiff::from_lines(*old, *new);
            let (a, b) = (format!("a/{path}"), format!("b/{path}"));
            let mut hunks = changes.unified_diff();
            let hunks = hunks.context_radius(100_000).header(&a, &b);
            format!("diff --git {a} {b}\n{hunks}")
        };
        build_model(&files.iter().map(diff).collect::<String>())
    }

    /// `line 1` to `line 100`, some of them changed, below `added` new lines.
    fn hundred_lines(added: usize, changed: &[usize]) -> String {
        let line = |n| match changed.contains(&n) {
            true => format!("changed {n}\n"),
            false => format!("line {n}\n"),
        };
        let new = (1..=added).map(|n| format!("new {n}\n"));
        new.chain((1..=100).map(line)).collect()
    }

    /// The fold that a line is in.
    fn fold_over(model: &DiffModel, file: usize, text: &str) -> FoldId {
        let hunks = &model.files[file].hunks;
        let mut folds = file_folds(hunks, file).into_iter();
        let fold = folds.find(|(hunk, fold)| {
            let mut lines = hunks[*hunk].lines[fold.start..fold.end].iter();
            lines.any(|line| line.content == text)
        });
        fold.unwrap_or_else(|| panic!("{text} is in no fold")).1.id
    }

    #[test]
    fn opened_folds_follow_their_lines_across_a_refresh() {
        // A version of the file, as the arguments of `hundred_lines`.
        type Version<'a> = (usize, &'a [usize]);
        // Open the fold of line 45, refresh, and see which of `lines` are open.
        let open = |before: [Version; 2], after: [Version; 2], lines: &[usize]| -> Vec<usize> {
            let [before, after] = [before, after].map(|sides| {
                let [old, new] = sides.map(|(added, changed)| hundred_lines(added, changed));
                local_diff(&[("a", &old, &new)])
            });
            let opened = HashSet::from([fold_over(&before, 0, "line 45")]);
            let folds = remap_folds(&opened, &before, &after);
            let is_open = |n: &usize| folds.contains(&fold_over(&after, 0, &format!("line {n}")));
            lines.iter().copied().filter(is_open).collect()
        };
        let head = (0, &[][..]);
        let before = [head, (0, &[30, 60])];

        // A change above it, which adds a fold there and moves its lines down.
        let after = [head, (20, &[10, 30, 60])];
        assert_eq!(open(before, after, &[5, 20, 45, 80]), [45]);
        // Changes in it: every part of it stays open.
        let after = [head, (0, &[30, 40, 50, 60])];
        assert_eq!(open(before, after, &[20, 35, 45, 55, 80]), [35, 45, 55]);
        // The change above it was undone, so it now reaches up to the top.
        let after = [head, (0, &[60])];
        assert_eq!(open(before, after, &[10, 80]), [10]);

        // The changes above it were staged, so now the old side has them too.
        let before = [head, (20, &[30, 60])];
        let after = [(20, &[30][..]), (20, &[30, 60])];
        assert_eq!(open(before, after, &[45, 80]), [45]);
        // Both sides changed at once.
        let after = [(5, &[20][..]), (10, &[10, 20, 30, 60])];
        assert_eq!(open(before, after, &[4, 45, 80]), [45]);
    }

    #[test]
    fn opened_folds_follow_their_file_across_a_refresh() {
        let (old, new) = (hundred_lines(0, &[]), hundred_lines(0, &[50]));
        let diff = |paths: &[&str]| {
            let files: Vec<_> = paths.iter().map(|path| (*path, &*old, &*new)).collect();
            local_diff(&files)
        };
        let before = diff(&["a", "b", "Cargo.lock"]);
        let opened = HashSet::from([
            fold_over(&before, 0, "line 20"),
            fold_over(&before, 1, "line 80"),
            file_fold_id(2),
        ]);
        // `a` is gone and two files were added above `b`.
        let after = diff(&["n1", "n2", "b", "Cargo.lock"]);
        assert_eq!(
            remap_folds(&opened, &before, &after),
            HashSet::from([fold_over(&after, 2, "line 80"), file_fold_id(3)])
        );
    }

    #[test]
    fn every_help_line_is_readable_on_a_24_row_terminal() {
        let screen_at = |scroll: u16| {
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            terminal
                .draw(|frame| render_help(frame, frame.area(), "nord", scroll))
                .unwrap();
            let buffer = terminal.backend().buffer().clone();
            buffer
                .content()
                .chunks(80)
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let top = screen_at(0);
        let bottom = screen_at(help_max_scroll(24));
        assert!(top.contains("q / Ctrl-C    quit"), "{top}");
        assert!(bottom.contains("theme: nord"), "{bottom}");
        // Scrolling reaches every line, and none is cut off at the border.
        let all: String = (0..=help_max_scroll(24)).map(screen_at).collect();
        for line in HELP {
            assert!(all.contains(line.trim()), "{line}");
        }
        // A terminal tall enough for everything does not scroll.
        assert_eq!(help_max_scroll(100), 0);
    }

    #[test]
    fn an_edited_file_has_a_harmless_name_of_its_language() {
        for (path, name) in [
            (".gitlab-ci.yml", "suggestion.yml"),
            ("infra/main.tf", "suggestion.tf"),
            ("docker/Dockerfile", "Dockerfile"),
            (".exrc", "suggestion.exrc"),
            ("a/.vim rc", "suggestion"),
            ("x.$(id)", "suggestion"),
            ("-c quit", "suggestion"),
            ("", "suggestion"),
        ] {
            assert_eq!(edit_name(path), name, "{path}");
        }
    }

    #[test]
    fn a_window_editor_is_told_to_wait() {
        let path = Path::new("/tmp/x.yml");
        for (editor, expected) in [
            ("code", vec!["--wait", "/tmp/x.yml"]),
            ("/usr/bin/zed", vec!["--wait", "/tmp/x.yml"]),
            ("code -w", vec!["-w", "/tmp/x.yml"]),
            ("subl --wait", vec!["--wait", "/tmp/x.yml"]),
            ("nvim", vec!["/tmp/x.yml"]),
        ] {
            let (_, args) = waiting_editor(None, Some(editor), path);
            assert_eq!(args, expected, "{editor}");
        }
    }

    #[test]
    fn a_comment_of_several_lines_shows_above_the_status_line() {
        let (above, last) = comment_prompt("Comment on", "line 4", "one\n\ntwo", 60);
        assert!(above[0].starts_with(" Comment on line 4 (Enter saves"));
        assert_eq!(above[1..], ["  one", "  "]);
        assert_eq!(last, "  two█");
        let (above, last) = comment_prompt("Comment on", "line 4", "word", 80);
        assert!(above.is_empty() && last.ends_with("): word█"));
        // So does one that is too long for it, in full.
        let long = "a word ".repeat(12);
        let (above, last) = comment_prompt("Comment on", "line 4", &long, 80);
        let typed = format!("{}{last}", above[1]);
        assert_eq!(
            typed.replace("  ", ""),
            format!("{long}█").replace("  ", "")
        );
    }
}
