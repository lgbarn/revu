//! Line comments: the threads a reviewer and a coding agent leave on diff lines.
//!
//! A comment remembers the line it was written on (its text, number, and
//! neighbors), so it can follow that line when the diff is refreshed. If the line
//! is gone the comment is kept and marked outdated: a refresh never drops one.
//!
//! [`Comments`] is one open review. `store.rs` keeps it in the git directory, so
//! it outlives the session and an agent's `revu reply` shows up while it is open;
//! without a store (a pipe, two files) it lives in memory. The app owns the keys
//! and the clipboard.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::diff::{revealed, DiffLine, DiffModel, FileDiff, Hunk, LineKind};
use crate::expand::leaves_out;
use crate::gitlab::sha1_hex;
use crate::overview::{Overview, Thread};
use crate::render::{parse_hunk_new_start, parse_hunk_old_start};
use crate::store::{Presence, Review, Reviews, Stamp, Store};

/// A line's place in one particular [`DiffModel`]. Orders as the diff reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LinePos {
    pub file: usize,
    pub hunk: usize,
    pub line: usize,
}

/// What identifies a line across refreshes, and what the export says about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

/// The line numbered `number` on one side of a file.
pub fn line_at(model: &DiffModel, path: &str, number: usize, removed: bool) -> Option<LinePos> {
    let file = model.files.iter().position(|file| file.path == path)?;
    let mut hunks = model.files[file].hunks.iter().enumerate();
    hunks.find_map(|(hunk, lines)| {
        let lines = side_lines(lines, removed);
        let line = lines.iter().find(|&&(_, n, _)| n == Some(number))?.0;
        Some(LinePos { file, hunk, line })
    })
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

    /// Whether the line is one that the diff leaves out.
    fn is_left_out(&self, model: &DiffModel) -> bool {
        let mut files = model.files.iter().filter(|file| file.path == self.path);
        let number = self.number;
        number.is_some_and(|number| files.any(|file| leaves_out(file, number, self.removed)))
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

/// Where a comment is in its way to the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// Still being written: the review it belongs to is not finished.
    #[default]
    Draft,
    /// Finished, and waiting for an agent to collect it.
    Sent,
    /// Collected. Only a new reply makes it worth collecting again.
    Delivered,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    #[serde(default)]
    pub from_agent: bool,
    pub text: String,
}

/// An edit that the reviewer proposes for the lines a comment covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suggestion {
    /// The lines it replaces, as they were when it was written.
    pub from: Vec<String>,
    /// None at all deletes them.
    pub to: Vec<String>,
}

/// `lines` as a code block, whose fence nothing in them can close.
fn fenced(info: &str, lines: &[String]) -> String {
    let runs = lines.iter().flat_map(|line| line.split(|c| c != '`'));
    let fence = "`".repeat(runs.map(str::len).max().unwrap_or(0).max(2) + 1);
    let lines: String = lines.iter().map(|line| format!("{line}\n")).collect();
    format!("{fence}{info}\n{lines}{fence}")
}

impl Suggestion {
    /// In words, for readers who cannot apply it with a click.
    fn in_words(&self) -> String {
        match (self.to.is_empty(), self.from.len()) {
            (true, 1) => "Delete this line.".to_string(),
            (true, count) => format!("Delete these {count} lines."),
            (false, 1) => format!("Replace this line with:\n{}", fenced("", &self.to)),
            (false, count) => {
                let code = fenced("", &self.to);
                format!("Replace these {count} lines with:\n{code}")
            }
        }
    }
}

/// The lines from `start` to `end` that the new version has, and what they say.
/// `None` when it has none of them.
pub fn new_lines(
    model: &DiffModel,
    start: Option<LinePos>,
    end: LinePos,
) -> Option<(LinePos, LinePos, Vec<String>)> {
    let hunk = model.files.get(end.file)?.hunks.get(end.hunk)?;
    let first = start.map_or(end.line, |start| start.line.min(end.line));
    let lines = hunk.lines.get(first..=end.line)?.iter().enumerate();
    let kept: Vec<_> = lines
        .filter(|(_, line)| line.kind != LineKind::Remove)
        .map(|(index, line)| (first + index, line.content.clone()))
        .collect();
    let at = |line| LinePos { line, ..end };
    let (first, last) = (kept.first()?.0, kept.last()?.0);
    let contents = kept.into_iter().map(|(_, content)| content).collect();
    Some((at(first), at(last), contents))
}

/// A comment and the replies to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    /// Names the comment in `revu reply`. Never reused within a repository.
    pub id: u64,
    #[serde(default)]
    pub from_agent: bool,
    /// The line it is about, or the last one of several. `None` is a comment on
    /// the change as a whole.
    #[serde(default)]
    pub anchor: Option<Anchor>,
    /// The first line, when it covers several.
    #[serde(default)]
    pub start: Option<Anchor>,
    /// The lines covered, as the diff shows them, when there are several.
    #[serde(default)]
    quote: Vec<String>,
    /// Empty when the suggestion says it all.
    pub text: String,
    #[serde(default)]
    pub suggestion: Option<Suggestion>,
    #[serde(default)]
    pub replies: Vec<Reply>,
    #[serde(default)]
    pub stage: Stage,
    /// The commented line is no longer in the diff.
    #[serde(default)]
    pub outdated: bool,
    /// Where to show it; `None` while its file is not in the diff.
    #[serde(skip)]
    pub pos: Option<LinePos>,
}

/// Longest quote in an export. The agent can read the rest in the file.
const QUOTE_MAX: usize = 12;

impl Comment {
    pub fn new(id: u64, from_agent: bool, text: String) -> Self {
        Self {
            id,
            from_agent,
            anchor: None,
            start: None,
            quote: Vec::new(),
            text,
            suggestion: None,
            replies: Vec::new(),
            stage: Stage::Draft,
            outdated: false,
            pos: None,
        }
    }

    /// Put the comment on the line at `pos`, or on `start` to `pos` when that is
    /// an earlier line of the same hunk.
    pub fn attach(&mut self, model: &DiffModel, start: Option<LinePos>, pos: LinePos) {
        self.anchor = Anchor::new(model, pos);
        self.pos = Some(pos);
        self.start = None;
        self.quote.clear();
        let same_hunk = |s: &LinePos| (s.file, s.hunk) == (pos.file, pos.hunk) && s.line < pos.line;
        if let Some(start) = start.filter(same_hunk) {
            self.start = Anchor::new(model, start);
            self.quote = model.files[pos.file].hunks[pos.hunk].lines[start.line..=pos.line]
                .iter()
                .map(|line| {
                    let sign = match line.kind {
                        LineKind::Add => '+',
                        LineKind::Remove => '-',
                        LineKind::Context => ' ',
                    };
                    format!("{sign}{}", line.content)
                })
                .collect();
        }
    }

    /// Whether the reviewer can still change its text. Once an agent has read or
    /// answered it, only a reply makes sense.
    pub fn is_editable(&self) -> bool {
        !self.from_agent && self.replies.is_empty() && self.stage != Stage::Delivered
    }

    /// Whether the diff itself has its lines, other than those loaded around it.
    pub fn is_in_diff(&self, model: &DiffModel) -> bool {
        let start = self.start.as_ref().and_then(|start| start.locate(model));
        let mut ends = self.pos.into_iter().chain(start.map(|(pos, _)| pos));
        self.pos.is_some()
            && ends.all(|pos| !model.files[pos.file].hunks[pos.hunk].lines[pos.line].loaded)
    }

    /// Whether the agent had the last word.
    pub fn is_answered(&self) -> bool {
        self.replies.last().is_some_and(|reply| reply.from_agent)
    }

    /// What the reviewer wrote in this thread, with the finding it answers, for
    /// readers outside of it.
    pub fn own_text(&self) -> String {
        // An answer such as "Fix this." means nothing without the finding.
        let first = if self.from_agent {
            format!("> {}", self.text.replace('\n', "\n> "))
        } else {
            self.text.clone()
        };
        let replies = self.replies.iter().filter(|reply| !reply.from_agent);
        let texts = std::iter::once(first).chain(replies.map(|r| r.text.clone()));
        let texts = texts.filter(|text| !text.is_empty());
        texts.collect::<Vec<_>>().join("\n\n")
    }

    /// The suggestion as `host` applies it: a code block with the info string that
    /// `info` makes from the number of lines above the commented one. In words when
    /// the lines are not what they were, because it would replace others.
    pub fn suggested(
        &self,
        model: &DiffModel,
        info: impl Fn(usize) -> Option<String>,
    ) -> Option<String> {
        let suggestion = self.suggestion.as_ref()?;
        let fits = || {
            let end = self.pos.filter(|_| !self.outdated)?;
            let start = match &self.start {
                Some(start) => Some(start.locate(model).filter(|&(_, same)| same)?.0),
                None => None,
            };
            let same_hunk = |s: LinePos| (s.file, s.hunk) == (end.file, end.hunk);
            let (_, _, lines) = new_lines(model, start, end)?;
            (start.is_none_or(same_hunk) && lines == suggestion.from).then_some(())
        };
        let block = fits().and_then(|()| info(suggestion.from.len() - 1));
        Some(match block {
            Some(info) => fenced(&info, &suggestion.to),
            None => suggestion.in_words(),
        })
    }

    /// A remark of the agent that the reviewer has not answered.
    pub fn is_finding(&self) -> bool {
        self.from_agent && self.replies.is_empty()
    }

    fn is_from_user(&self) -> bool {
        !self.from_agent || self.replies.iter().any(|reply| !reply.from_agent)
    }

    /// Find its line in `model`. `partial` says the diff shows only part of the
    /// review, so a missing file does not mean the change is gone.
    fn place(&mut self, model: &DiffModel, partial: bool) {
        let Some(anchor) = &self.anchor else { return };
        if anchor.is_left_out(model) {
            // Wait for the app to load the line. A lookalike is not the same.
            (self.pos, self.outdated) = (None, false);
            return;
        }
        let found = anchor.locate(model);
        self.pos = found.map(|(pos, _)| pos);
        if found.is_some() || !partial {
            self.outdated = !found.is_some_and(|(_, same)| same);
        }
        if let Some((pos, true)) = found {
            let start = self.start.as_ref().and_then(|start| start.locate(model));
            match (self.start.is_some(), start) {
                (true, Some((start, true)))
                    if (start.file, start.hunk) == (pos.file, pos.hunk)
                        && start.line < pos.line =>
                {
                    self.attach(model, Some(start), pos);
                }
                // The first line changed: keep quoting what was commented on.
                (true, _) => {}
                (false, _) => self.attach(model, None, pos),
            }
        }
    }

    /// `src/app.rs:42 (removed line)`: the place, for an export.
    fn location(&self) -> String {
        let Some(anchor) = &self.anchor else {
            return "The change as a whole".to_string();
        };
        let mut location = printable(&anchor.path);
        let mut notes = Vec::new();
        let start = self.start.as_ref().filter(|_| !self.outdated);
        match (
            start.map(|start| (start.removed, start.number)),
            anchor.number,
        ) {
            (Some((removed, Some(first))), Some(last)) if removed == anchor.removed => {
                location.push_str(&format!(":{first}-{last}"));
                if removed {
                    notes.push("removed lines".to_string());
                }
            }
            (_, number) => {
                if let Some(number) = number {
                    location.push_str(&format!(":{number}"));
                }
                if anchor.removed {
                    notes.push("removed line".to_string());
                }
            }
        }
        if let Some(commit) = &anchor.commit {
            notes.push(format!("commit {}", printable(commit)));
        }
        if self.outdated {
            notes.push("no longer in the diff".to_string());
        }
        if !notes.is_empty() {
            location.push_str(&format!(" ({})", notes.join(", ")));
        }
        location
    }

    /// The comment as plain text: its place, the code it is about, and the
    /// thread. Control characters are dropped, because this goes straight to a
    /// terminal and paths and lines come from an untrusted diff.
    pub fn export(&self) -> String {
        let mut text = self.location();
        text.push('\n');
        if let (Some(anchor), true) = (&self.anchor, self.quote.is_empty()) {
            text.push_str(&format!("> {}\n", printable(&anchor.content)));
        }
        for line in self.quote.iter().take(QUOTE_MAX) {
            text.push_str(&format!("> {}\n", printable(line)));
        }
        if self.quote.len() > QUOTE_MAX {
            let more = self.quote.len() - QUOTE_MAX;
            text.push_str(&format!("> ... {more} more lines\n"));
        }
        let who = if self.from_agent { "agent: " } else { "" };
        if !self.text.is_empty() {
            text.push_str(&format!("{who}{}\n", printable_lines(&self.text)));
        }
        if let Some(suggestion) = &self.suggestion {
            text.push_str(&format!("{}\n", printable_lines(&suggestion.in_words())));
        }
        for reply in &self.replies {
            let who = if reply.from_agent {
                "agent"
            } else {
                "reviewer"
            };
            text.push_str(&format!("{who}: {}\n", printable_lines(&reply.text)));
        }
        text
    }
}

impl Anchor {
    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn is_removed(&self) -> bool {
        self.removed
    }

    pub fn number(&self) -> Option<usize> {
        self.number
    }
}

/// Every comment, separated by blank lines.
pub fn export<'a>(comments: impl Iterator<Item = &'a Comment>) -> String {
    comments.map(Comment::export).collect::<Vec<_>>().join("\n")
}

/// `3 comments`, for messages.
pub fn count_label(count: usize) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} comment{plural}")
}

/// Identifies a file's diff, to notice when a reviewed file changes. Covers all
/// that the reviewer saw, and takes a hash that nobody can easily find a second
/// diff for: the file's author may want a change to pass as reviewed.
pub fn fingerprint(file: &FileDiff) -> String {
    let mut seen = format!("{:?}", (&file.meta.status, &file.meta.old_path)).into_bytes();
    let modes = (&file.meta.old_mode, &file.meta.new_mode);
    seen.extend(format!("{modes:?}").bytes());
    if file.binary {
        seen.extend(format!("{:?}", file.meta.index).bytes());
    }
    let lines = file.hunks.iter().flat_map(|hunk| &hunk.lines);
    for line in lines.filter(|line| !line.loaded) {
        let kind = match line.kind {
            LineKind::Add => b'+',
            LineKind::Remove => b'-',
            LineKind::Context => b' ',
        };
        seen.extend([b'\n', kind]);
        seen.extend(line.content.as_bytes());
    }
    sha1_hex(&seen)
}

/// The comments and reviewed marks of the open review.
#[derive(Debug)]
pub struct Comments {
    /// Every review of the repository, as last read. Without a store, just ours.
    reviews: Reviews,
    key: String,
    /// The arguments that open this diff again.
    args: Vec<String>,
    partial: bool,
    store: Option<Store>,
    stamp: Option<Stamp>,
    /// Tells `revu ask` that this review is open, for as long as it is held.
    presence: Option<Presence>,
    /// The reviewer hid the agent's findings.
    findings_hidden: bool,
    /// Why the review could not be saved, until the app has said so.
    problem: Option<String>,
    /// What other people say about the pull request under review.
    pub overview: Option<Overview>,
}

impl Default for Comments {
    fn default() -> Self {
        Self {
            reviews: Reviews::default(),
            key: "session".to_string(),
            args: Vec::new(),
            partial: false,
            store: None,
            stamp: None,
            presence: None,
            findings_hidden: false,
            problem: None,
            overview: None,
        }
    }
}

impl Comments {
    /// Open the saved review `key`. Finished comments whose change was made,
    /// committed, or undone are dropped.
    pub fn open(
        store: Store,
        key: String,
        args: Vec<String>,
        partial: bool,
        model: &DiffModel,
    ) -> Self {
        let mut comments = Self {
            key,
            args,
            partial,
            store: Some(store),
            ..Self::default()
        };
        comments.edit(model, |review, _| {
            if !partial {
                review.comments.retain(|c| match c.anchor {
                    _ if c.stage == Stage::Draft && !c.from_agent => true,
                    // Collected, and then its line changed: dealt with. An answer
                    // still has to be read.
                    Some(_) if c.outdated && c.stage == Stage::Delivered => {
                        c.is_answered() && c.pos.is_some()
                    }
                    Some(_) => c.pos.is_some() || !c.outdated,
                    None => c.stage == Stage::Sent,
                });
                let paths: Vec<&str> = model.files.iter().map(|f| f.path.as_str()).collect();
                review
                    .reviewed_files
                    .retain(|path, _| paths.contains(&path.as_str()));
            }
        });
        // Nobody asked to save anything yet, so a read-only repository is fine.
        comments.problem = None;
        comments.announce();
        comments
    }

    fn review(&self) -> Option<&Review> {
        self.reviews.reviews.get(&self.key)
    }

    fn items(&self) -> &[Comment] {
        self.review().map_or(&[], |review| &review.comments)
    }

    /// Apply a change to the newest saved state and save the result. When that
    /// fails the change still applies, and the review goes on in memory.
    fn edit<T>(&mut self, model: &DiffModel, change: impl FnOnce(&mut Review, &mut u64) -> T) -> T {
        let locked = self.store.as_ref().map(Store::lock).transpose();
        let locked = locked.unwrap_or_else(|error| {
            self.problem = Some(format!("{error:#}"));
            self.store = None;
            None
        });
        if let Some(locked) = &locked {
            self.reviews = locked.reviews.clone();
        }
        let review = self.reviews.reviews.entry(self.key.clone()).or_default();
        review.args = self.args.clone();
        review.place(model, self.partial);
        let result = change(review, &mut self.reviews.last_id);
        // Diff order, so an export needs no diff to sort by.
        review
            .comments
            .sort_by_key(|c| (c.anchor.is_some(), c.pos.is_none(), c.pos));
        if let Some(mut locked) = locked {
            locked.reviews = self.reviews.clone();
            if let Err(error) = locked.save() {
                self.problem = Some(format!("{error:#}"));
                self.store = None;
            }
            // Before the lock goes, or another process's change could be missed.
            self.stamp = self.store.as_ref().and_then(Store::stamp);
        }
        result
    }

    /// Pick up what other processes saved, such as an agent's reply. True when
    /// something changed.
    pub fn sync(&mut self, model: &DiffModel) -> bool {
        let Some(store) = &self.store else {
            return false;
        };
        let stamp = store.stamp();
        if stamp == self.stamp {
            return false;
        }
        self.stamp = stamp;
        let Ok(mut reviews) = store.load() else {
            return false;
        };
        if let Some(review) = reviews.reviews.get_mut(&self.key) {
            review.place(model, self.partial);
        }
        self.reviews = reviews;
        true
    }

    /// Keep saying that this review is open. Cheap once it has succeeded.
    pub fn announce(&mut self) {
        if self.presence.is_none() {
            if let Some(store) = &self.store {
                self.presence = store.announce("open", &self.key);
            }
        }
    }

    pub fn agent_is_waiting(&self) -> bool {
        self.store
            .as_ref()
            .is_some_and(|store| store.is_present("waiting", &self.key))
    }

    pub fn is_saved(&self) -> bool {
        self.store.is_some()
    }

    /// Why the review stopped being saved. Says it once.
    pub fn take_problem(&mut self) -> Option<String> {
        self.problem.take()
    }

    /// How many comments the reviewer has written.
    pub fn written(&self) -> usize {
        self.items().iter().filter(|c| c.is_from_user()).count()
    }

    /// Whether there is nothing to show, from anyone.
    pub fn is_empty(&self) -> bool {
        self.items().is_empty() && self.overview.is_none()
    }

    pub fn threads_at(&self, pos: LinePos) -> impl Iterator<Item = &Thread> {
        let overview = self.overview.iter();
        overview.flat_map(move |overview| overview.threads_at(pos))
    }

    pub fn count_label(&self) -> String {
        count_label(self.written())
    }

    /// The comments shown at `pos`. Usually one at most, but a refresh can bring
    /// the comments of vanished lines together on the nearest one left.
    pub fn at(&self, pos: LinePos) -> impl Iterator<Item = &Comment> {
        self.on(Some(pos))
    }

    /// The files to load, because someone commented on a line that the diff
    /// leaves out.
    pub fn files_left_out(&self, model: &DiffModel) -> Vec<String> {
        let own = self.items().iter().filter(|c| c.pos.is_none());
        let own = own.filter_map(|c| {
            let anchor = c.anchor.as_ref()?;
            anchor.is_left_out(model).then_some(&anchor.path)
        });
        let threads = self.overview.iter().flat_map(|o| &o.threads);
        let theirs = threads.filter(|t| t.pos.is_none() && !t.outdated && !t.resolved);
        let theirs = theirs.filter_map(|t| {
            let file = model.files.iter().find(|file| file.path == t.path)?;
            leaves_out(file, t.line?, t.removed).then_some(&t.path)
        });
        let paths: BTreeSet<&String> = own.chain(theirs).collect();
        paths.into_iter().cloned().collect()
    }

    /// Whether someone's open comment is on a line.
    pub fn is_discussed(&self, pos: LinePos) -> bool {
        self.at(pos).next().is_some() || self.threads_at(pos).any(|thread| !thread.resolved)
    }

    /// The comments on the change as a whole.
    pub fn whole(&self) -> impl Iterator<Item = &Comment> {
        self.on(None)
    }

    fn on(&self, pos: Option<LinePos>) -> impl Iterator<Item = &Comment> {
        let hidden = self.findings_hidden;
        self.items()
            .iter()
            .filter(move |c| Self::is_at(c, pos, hidden))
    }

    /// The text to start from when writing at `pos` (`None`: the whole change):
    /// the comment already there if it can still be edited.
    pub fn editable_text(&self, pos: Option<LinePos>) -> Option<&str> {
        let found = self.on(pos).next()?;
        found.is_editable().then_some(found.text.as_str())
    }

    /// Whether a comment is shown at `pos`. A hidden finding is nowhere, so that
    /// nobody answers or deletes one unseen.
    fn is_at(comment: &Comment, pos: Option<LinePos>, findings_hidden: bool) -> bool {
        if findings_hidden && comment.is_finding() {
            return false;
        }
        match pos {
            Some(pos) => comment.pos == Some(pos),
            None => comment.anchor.is_none(),
        }
    }

    /// How many findings of the agent wait for an answer, and whether they are
    /// hidden.
    pub fn findings(&self) -> (usize, bool) {
        let count = self.items().iter().filter(|c| c.is_finding()).count();
        (count, self.findings_hidden)
    }

    pub fn toggle_findings(&mut self) {
        self.findings_hidden = !self.findings_hidden;
    }

    /// Write on a line, on the lines from `start` to it, or on the whole change
    /// (`pos` is `None`). An editable comment there is replaced, and blank text
    /// deletes it unless it suggests an edit; any other gets a reply.
    pub fn write(
        &mut self,
        model: &DiffModel,
        start: Option<LinePos>,
        pos: Option<LinePos>,
        text: &str,
    ) {
        let text = printable_lines(text.trim());
        let hidden = self.findings_hidden;
        self.edit(model, |review, last_id| {
            let mut comments = review.comments.iter();
            let found = comments.position(|c| Self::is_at(c, pos, hidden));
            match found {
                Some(index) if review.comments[index].is_editable() => {
                    let comment = &mut review.comments[index];
                    let suggests = comment.suggestion.is_some();
                    if text.is_empty() && !suggests {
                        review.comments.remove(index);
                        return;
                    }
                    comment.text = text;
                    comment.stage = Stage::Draft;
                    // A suggestion is for the lines it was made from.
                    if let (Some(_), Some(pos), false) = (start, pos, suggests) {
                        comment.attach(model, start, pos);
                    }
                }
                _ if text.is_empty() => {}
                Some(index) => {
                    let comment = &mut review.comments[index];
                    comment.replies.push(Reply {
                        from_agent: false,
                        text,
                    });
                    comment.stage = Stage::Draft;
                }
                None => {
                    *last_id += 1;
                    let mut comment = Comment::new(*last_id, false, text);
                    if let Some(pos) = pos {
                        comment.attach(model, start, pos);
                    }
                    review.comments.push(comment);
                }
            }
        });
    }

    /// Suggest an edit of the lines from `start` to `pos`, or with `None` take the
    /// suggestion back. An editable comment there keeps its words.
    pub fn suggest(
        &mut self,
        model: &DiffModel,
        start: Option<LinePos>,
        pos: LinePos,
        suggestion: Option<Suggestion>,
    ) {
        let hidden = self.findings_hidden;
        self.edit(model, |review, last_id| {
            let mut comments = review.comments.iter();
            let editable = |c: &Comment| Self::is_at(c, Some(pos), hidden) && c.is_editable();
            let index = match comments.position(editable) {
                Some(index) => index,
                None if suggestion.is_none() => return,
                None => {
                    *last_id += 1;
                    let comment = Comment::new(*last_id, false, String::new());
                    review.comments.push(comment);
                    review.comments.len() - 1
                }
            };
            let comment = &mut review.comments[index];
            comment.suggestion = suggestion;
            comment.stage = Stage::Draft;
            if comment.suggestion.is_some() {
                comment.attach(model, start.filter(|&start| start != pos), pos);
            } else if comment.text.is_empty() {
                review.comments.remove(index);
            }
        });
    }

    /// Delete the first comment on a line, with its replies; false when it has
    /// none.
    pub fn remove(&mut self, model: &DiffModel, pos: LinePos) -> bool {
        let hidden = self.findings_hidden;
        self.edit(model, |review, _| {
            let mut comments = review.comments.iter();
            let found = comments.position(|c| Self::is_at(c, Some(pos), hidden));
            found.map(|index| review.comments.remove(index)).is_some()
        })
    }

    /// Follow the commented lines into a refreshed model.
    pub fn relocate(&mut self, model: &DiffModel) {
        if let Some(overview) = &mut self.overview {
            overview.place(model);
        }
        if !self.items().is_empty() {
            self.edit(model, |_, _| {});
        }
    }

    /// Finish a round of the review: everything written goes to the agent.
    /// Returns the comments that were not sent before.
    pub fn send(&mut self, model: &DiffModel) -> Vec<Comment> {
        self.edit(model, |review, _| {
            review.rounds += 1;
            let mut sent = Vec::new();
            for comment in &mut review.comments {
                if comment.stage == Stage::Draft && comment.is_from_user() {
                    comment.stage = Stage::Sent;
                    sent.push(comment.clone());
                }
            }
            sent
        })
    }

    /// Record that the comments sent so far reached their reader another way.
    pub fn mark_delivered(&mut self, model: &DiffModel) {
        self.edit(model, |review, _| review.collect());
    }

    /// Drop the threads the agent has answered. For when the reviewer leaves,
    /// having seen the answers.
    pub fn clear_answered(&mut self, model: &DiffModel) {
        if self.items().iter().any(Comment::is_answered) {
            self.edit(model, |review, _| {
                review.comments.retain(|c| !c.is_answered());
            });
        }
    }

    /// The reviewer's comments that no agent has collected, for submitting them
    /// somewhere else.
    pub fn undelivered(&self) -> Vec<Comment> {
        let waiting = |c: &&Comment| c.is_from_user() && c.stage != Stage::Delivered;
        self.items().iter().filter(waiting).cloned().collect()
    }

    /// Delete the comments with these ids, once they are submitted.
    pub fn remove_ids(&mut self, model: &DiffModel, ids: &[u64]) {
        self.edit(model, |review, _| {
            review.comments.retain(|c| !ids.contains(&c.id));
        });
    }

    /// The reviewer's comments as plain text, in diff order:
    ///
    /// ```text
    /// src/app.rs:42
    /// > let total = 0;
    /// Rename this.
    /// ```
    pub fn export(&self) -> String {
        export(self.items().iter().filter(|c| c.is_from_user()))
    }

    /// Mark the files that are reviewed and have not changed since.
    pub fn flag_reviewed(&self, model: &mut DiffModel) {
        let Some(review) = self.review() else { return };
        for file in &mut model.files {
            let mark = review.reviewed_files.get(&file.path);
            file.reviewed = mark.is_some_and(|mark| *mark == fingerprint(file));
        }
    }

    /// Mark a file reviewed, or take the mark back.
    pub fn toggle_reviewed(&mut self, model: &mut DiffModel, file: usize) {
        let entry = &model.files[file];
        let (path, mark) = (entry.path.clone(), fingerprint(entry));
        let done = entry.reviewed;
        self.edit(model, |review, _| {
            if done {
                review.reviewed_files.remove(&path);
            } else {
                review.reviewed_files.insert(path, mark);
            }
        });
        self.flag_reviewed(model);
    }
}

impl Review {
    fn place(&mut self, model: &DiffModel, partial: bool) {
        for comment in &mut self.comments {
            comment.place(model, partial);
        }
    }

    /// Hand over the comments that were sent, marking them as collected.
    pub fn collect(&mut self) -> Vec<Comment> {
        let mut collected = Vec::new();
        for comment in &mut self.comments {
            if comment.stage == Stage::Sent {
                comment.stage = Stage::Delivered;
                collected.push(comment.clone());
            }
        }
        collected
    }
}

/// `text` without control characters, which could drive the terminal. Tabs stay
/// and line breaks become spaces, so the result is always one line.
pub fn printable(text: &str) -> String {
    let text = text.replace("\r\n", " ").replace(['\n', '\r'], " ");
    let plain = |&c: &char| c == '\t' || !c.is_control();
    revealed(&text.chars().filter(plain).collect::<String>())
}

/// `text` without control characters other than its line breaks.
pub fn printable_lines(text: &str) -> String {
    text.lines().map(printable).collect::<Vec<_>>().join("\n")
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
        comments.write(&parse_unified_diff(DIFF), None, Some(pos(line)), "note");
        comments
    }

    #[test]
    fn export_lists_comments_in_diff_order_with_their_lines() {
        let model = parse_unified_diff(DIFF);
        let mut comments = Comments::default();
        comments.write(&model, None, Some(pos(3)), " Is this needed? ");
        comments.write(&model, None, Some(pos(1)), "Why drop this?");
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
        comments.write(&model, None, Some(pos(2)), "better");
        assert_eq!(comments.written(), 1);
        assert_eq!(comments.at(pos(2)).next().unwrap().text, "better");
        comments.write(&model, None, Some(pos(2)), "  ");
        assert!(comments.is_empty());
        assert!(!comments.remove(&model, pos(2)));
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
            comments.write(&model, None, Some(LinePos { file, ..pos(2) }), "note");
        }
        let text = comments.export();
        assert!(text.starts_with("a.rs:11 (commit 111111111111)\n"));
        assert!(text.contains("a.rs:11 (commit 222222222222)\n"), "{text}");
        // A reload keeps each comment on its own commit.
        comments.relocate(&model);
        assert_eq!(comments.export(), text);
    }

    #[test]
    fn a_reviewed_mark_covers_binary_contents_and_modes() {
        let print = |ids: &str, mode: &str| {
            let text = format!(
                "diff --git a/x b/x\nold mode 100644\nnew mode {mode}\nindex {ids}\n\
                 Binary files a/x and b/x differ\n"
            );
            fingerprint(&parse_unified_diff(&text).files[0])
        };
        let seen = print("aa..bb", "100644");
        assert_eq!(seen, print("aa..bb", "100644"));
        assert_ne!(seen, print("aa..cc", "100644"));
        assert_ne!(seen, print("aa..bb", "100755"));
    }

    #[test]
    fn error_text_keeps_its_lines_but_no_escapes() {
        let text = printable_lines("one\n  two\x1b]52;c;eA==\x07\u{9b}2J");
        assert_eq!(text, "one\n  two]52;c;eA==2J");
    }

    #[test]
    fn export_cannot_drive_the_terminal() {
        let model = parse_unified_diff(&DIFF.replace("extra()", "\x1b]52;c;eA==\x07\u{9b}2J"));
        let mut comments = Comments::default();
        comments.write(&model, None, Some(pos(3)), "pasted\r\ntext\x1b[2J");
        let text = comments.export();
        assert!(!text.contains(|c: char| c.is_control() && c != '\n'));
        assert!(text.ends_with("\npasted\ntext[2J\n"), "{text:?}");
    }

    #[test]
    fn an_answer_to_a_finding_quotes_it_on_github() {
        let mut comment = Comment::new(1, true, "Can panic.".to_string());
        comment.replies.push(Reply {
            from_agent: false,
            text: "Fix this.".to_string(),
        });
        assert_eq!(comment.own_text(), "> Can panic.\n\nFix this.");
    }

    fn edit(from: &[&str], to: &[&str]) -> Option<Suggestion> {
        let lines = |lines: &[&str]| lines.iter().map(|line| line.to_string()).collect();
        let (from, to) = (lines(from), lines(to));
        Some(Suggestion { from, to })
    }

    #[test]
    fn a_suggestion_covers_the_new_lines_of_a_range() {
        let model = parse_unified_diff(DIFF);
        let (first, last, lines) = new_lines(&model, Some(pos(1)), pos(3)).unwrap();
        assert_eq!((first, last), (pos(2), pos(3)));
        assert_eq!(lines, ["    new();", "    extra();"]);
        assert!(new_lines(&model, None, pos(1)).is_none());
    }

    #[test]
    fn a_suggestion_is_exported_and_kept_without_words() {
        let model = parse_unified_diff(DIFF);
        let mut comments = Comments::default();
        let suggestion = edit(&["    new();", "    extra();"], &["    `both`();", ""]);
        comments.suggest(&model, Some(pos(2)), pos(3), suggestion);
        comments.write(&model, None, Some(pos(3)), " ");
        let text = "a.rs:11-12\n> +    new();\n> +    extra();\n\
                    Replace these 2 lines with:\n```\n    `both`();\n\n```\n";
        assert_eq!(comments.export(), text);
        comments.write(&model, None, Some(pos(3)), "Shorter.\n\nAnd faster.");
        assert!(comments
            .export()
            .contains("();\nShorter.\n\nAnd faster.\nReplace"));
        // Taking the edit back leaves the words.
        comments.suggest(&model, Some(pos(2)), pos(3), None);
        assert!(comments.export().ends_with("\nAnd faster.\n"));

        let mut comments = Comments::default();
        comments.suggest(&model, None, pos(3), edit(&["    extra();"], &[]));
        assert!(comments.export().ends_with("\nDelete this line.\n"));
        comments.suggest(&model, None, pos(3), None);
        assert!(comments.is_empty());
    }

    #[test]
    fn a_suggestion_never_replaces_other_lines_than_it_was_made_for() {
        let model = parse_unified_diff(DIFF);
        let mut comments = Comments::default();
        let from = ["    new();", "    extra();", "}"];
        comments.suggest(&model, Some(pos(2)), pos(4), edit(&from, &["}"]));
        let info = |above| Some(format!("above {above}"));
        let suggested = |comments: &Comments, model| {
            let comment = comments.at(pos(4)).next().unwrap();
            comment.suggested(model, info).unwrap()
        };
        assert_eq!(suggested(&comments, &model), "```above 2\n}\n```");
        // Both ends are the same, but not the line between them.
        let changed = parse_unified_diff(&DIFF.replace("extra()", "other()"));
        comments.relocate(&changed);
        let words = "Replace these 3 lines with:\n```\n}\n```";
        assert_eq!(suggested(&comments, &changed), words);
    }

    #[test]
    fn code_cannot_close_the_block_it_is_in() {
        let lines = ["````".to_string(), "x".to_string()];
        assert_eq!(fenced("s", &lines), "`````s\n````\nx\n`````");
        assert_eq!(fenced("s", &[]), "```s\n```");
        assert_eq!(fenced("s", &[String::new()]), "```s\n\n```");
    }
}
