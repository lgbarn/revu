//! The commands a coding agent runs: `ask` opens the review for the person and
//! waits for their comments, and `reply` answers them. `changes` prints a diff for
//! the agent to review itself, and `note` leaves what it found on the lines.
//! `comments` lists, and `setup` teaches installed agents about all of this.
//!
//! None of these needs a terminal. They reach the reviewer's revu through
//! `store.rs`.

use std::fs;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::app::build_model;
use crate::cli::DiffArgs;
use crate::comments::{count_label, printable, Comment, Comments, LinePos, Reply, Stage};
use crate::diff::{binary_note, DiffLine, DiffModel, Hunk, LineKind};
use crate::fold::{is_generated, FOLD_MARGIN};
use crate::open_window;
use crate::render::{parse_hunk_new_start, parse_hunk_old_start};
use crate::source::{default_args, load_args, load_diff, Loaded, ReviewTarget};
use crate::store::{Review, Reviews, Store};
use crate::vcs::git::GitAdapter;

const POLL: Duration = Duration::from_millis(150);
/// How long a new window may take to show revu.
const OPEN_TIMEOUT: Duration = Duration::from_secs(20);

fn store() -> Result<Store> {
    Ok(Store::new(&GitAdapter::new().git_dir()?))
}

/// Print to stdout. A reader that went away is not worth a panic.
fn say(text: &str) {
    let _ = std::io::stdout().write_all(text.as_bytes());
}

/// The review that is open now, if any.
fn open_review(store: &Store, reviews: &Reviews) -> Option<String> {
    let mut keys = reviews.reviews.keys();
    keys.find(|key| store.is_present("open", key)).cloned()
}

fn load(args: &[String]) -> Result<(DiffModel, ReviewTarget)> {
    model_of(load_args(args)?)
}

fn model_of(loaded: Loaded) -> Result<(DiffModel, ReviewTarget)> {
    let saved = loaded.context.saved;
    let target = saved.context("only a diff inside a repository can be reviewed with an agent")?;
    Ok((build_model(&loaded.text), target))
}

/// `revu ask`: get the reviewer's comments on a diff, opening it for them if it
/// is not open yet.
pub fn run_ask(what: DiffArgs, wait_only: bool) -> Result<()> {
    let store = store()?;
    let reviews = store.load()?;
    let args = what.to_args();
    let by_hand = by_hand(&args);
    // An open review is the one the person is looking at, whatever has changed
    // since it was opened.
    let open = open_review(&store, &reviews).filter(|_| args.is_empty());
    let (key, target) = match open {
        Some(key) => (key, None),
        None => {
            let (model, target) = if args.is_empty() {
                load(&default_args()?)?
            } else {
                model_of(load_diff(what)?)?
            };
            if model.files.is_empty() {
                say("There are no changes to review.\n");
                return Ok(());
            }
            let key = target.key.clone();
            if !store.is_present("open", &key) {
                // Brings line numbers up to date and drops what was committed.
                let ReviewTarget { args, partial, .. } = target.clone();
                Comments::open(store.clone(), key.clone(), args, partial, &model);
            }
            (key, Some(target))
        }
    };

    let start = store.lock()?;
    let rounds = start.reviews.reviews.get(&key).map_or(0, |r| r.rounds);
    drop(start);
    let mut waiting = None;
    let mut was_open = false;
    let mut opened_at: Option<Instant> = None;
    loop {
        // Checked before the comments: a reviewer who quits sends them first.
        let is_open = store.is_present("open", &key);
        if let Some(outcome) = collect(&store, &key, rounds)? {
            say(&outcome);
            return Ok(());
        }
        waiting = waiting.or_else(|| store.announce("waiting", &key));
        if is_open {
            was_open = true;
        } else if was_open {
            bail!("the review was closed before it was finished; run `revu ask` again");
        } else if !wait_only {
            match (opened_at, &target) {
                (None, Some(target)) => {
                    if !open_window::open(store.dir(), &target.args)? {
                        bail!("{by_hand}");
                    }
                    opened_at = Some(Instant::now());
                }
                (Some(at), _) if at.elapsed() < OPEN_TIMEOUT => {}
                _ => bail!("{by_hand}"),
            }
        }
        std::thread::sleep(POLL);
    }
}

/// What an agent should do when no window can be opened. `args` are those of the
/// `revu diff` it asked for, if any.
fn by_hand(args: &[String]) -> String {
    let shown = |command: &str, args: &[String]| [&[command.to_string()], args].concat().join(" ");
    let review = shown("revu", args);
    let wait = shown("revu ask --wait", args.get(1..).unwrap_or_default());
    format!(
        "cannot open a window from here. Ask the user to run `{review}` in another \
         terminal in this directory, then run `{wait}`"
    )
}

/// What to tell the agent once the reviewer has finished a round, or `None` while
/// they have not. Comments sent before the agent asked count too.
fn collect(store: &Store, key: &str, rounds: u64) -> Result<Option<String>> {
    let finished = |review: &Review| {
        review.rounds != rounds || review.comments.iter().any(|c| c.stage == Stage::Sent)
    };
    if !store.load()?.reviews.get(key).is_some_and(finished) {
        return Ok(None);
    }
    let mut locked = store.lock()?;
    let review = locked.reviews.reviews.entry(key.to_string()).or_default();
    let comments = review.collect();
    if comments.is_empty() {
        let done = "The reviewer finished without comments.\n";
        return Ok(Some(done.to_string()));
    }
    locked.save()?;
    Ok(Some(for_agent(&comments)))
}

/// Comments with their numbers, and what to do about them. The instructions are
/// here so that an agent which has never heard of revu can carry on too.
pub fn for_agent(comments: &[Comment]) -> String {
    let count = count_label(comments.len());
    format!(
        "{count} from the reviewer:\n\n{}\
         For each comment: make the change it asks for, or answer its question \
         without changing code. Then tell the reviewer, in a sentence, with:\n\
         \n  revu reply <number> \"<what you did, or your answer>\"\n\n\
         After the last one, run `revu ask` again so the reviewer can check.\n",
        numbered(comments.iter())
    )
}

fn numbered<'a>(comments: impl Iterator<Item = &'a Comment>) -> String {
    comments
        .map(|comment| format!("#{} {}\n", comment.id, comment.export()))
        .collect()
}

/// `revu comments`: every thread of the review that is open, else of all.
pub fn run_comments() -> Result<()> {
    let store = store()?;
    let reviews = store.load()?;
    let open = open_review(&store, &reviews);
    let shown = reviews
        .reviews
        .iter()
        .filter(|(key, _)| open.as_ref().is_none_or(|open| open == *key))
        .flat_map(|(_, review)| &review.comments);
    let text = numbered(shown);
    match text.trim_end() {
        "" => say("There are no comments.\n"),
        text => say(&format!("{text}\n")),
    }
    Ok(())
}

/// The words of a message: the arguments, or stdin when there are none, which
/// spares an agent from quoting backticks for the shell.
fn message(words: Vec<String>) -> Result<String> {
    let mut text = words.join(" ");
    if text.is_empty() && !std::io::stdin().is_terminal() {
        let mut stdin = std::io::stdin();
        stdin
            .read_to_string(&mut text)
            .context("cannot read stdin")?;
    }
    let text = printable(text.trim());
    if text.is_empty() {
        bail!("the message is empty");
    }
    Ok(text)
}

/// `revu reply`: answer a comment.
pub fn run_reply(id: u64, words: Vec<String>) -> Result<()> {
    let text = message(words)?;
    let mut locked = store()?.lock()?;
    let last_id = locked.reviews.last_id;
    let threads = locked.reviews.reviews.values_mut();
    let found = threads
        .flat_map(|review| &mut review.comments)
        .find(|comment| comment.id == id);
    let Some(comment) = found else {
        if (1..=last_id).contains(&id) {
            say(&format!("Comment {id} was closed by the reviewer.\n"));
            return Ok(());
        }
        bail!("there is no comment {id}; `revu comments` lists them");
    };
    comment.replies.push(Reply {
        from_agent: true,
        text,
    });
    locked.save()?;
    say(&format!("Replied to comment {id}.\n"));
    Ok(())
}

/// The arguments of the diff that `what` names: by default the review that is
/// open, else the one `revu ask` would open.
fn args_for(what: &DiffArgs, store: &Store, reviews: &Reviews) -> Result<Vec<String>> {
    let args = what.to_args();
    if !args.is_empty() {
        return Ok(args);
    }
    let open = open_review(store, reviews);
    match open.and_then(|key| Some(reviews.reviews.get(&key)?.args.clone())) {
        Some(args) => Ok(args),
        None => default_args(),
    }
}

/// `revu changes`: the diff as text for an agent to review, each line with the
/// number that `revu note` takes.
pub fn run_changes(what: DiffArgs) -> Result<()> {
    let store = store()?;
    let args = args_for(&what, &store, &store.load()?)?;
    let (model, _) = load(&args)?;
    if model.files.is_empty() {
        say("There are no changes to review.\n");
        return Ok(());
    }
    say(&format!(
        "# revu {}\n{}",
        args.join(" "),
        numbered_diff(&model)
    ));
    Ok(())
}

/// Every changed line with the lines around it that the reviewer sees too.
fn numbered_diff(model: &DiffModel) -> String {
    let mut text = String::new();
    for file in &model.files {
        text.push_str(&format!("\n== {}\n", printable(&file.path)));
        if let Some(note) = binary_note(file) {
            text.push_str(&format!("{note}\n"));
        }
        if is_generated(&file.path) {
            text.push_str("(generated, not shown; the reviewer sees it folded)\n");
            continue;
        }
        for hunk in &file.hunks {
            let mut skipped = false;
            for (line, number, near) in noted_lines(hunk) {
                if !near {
                    skipped = true;
                    continue;
                }
                if std::mem::take(&mut skipped) {
                    text.push_str("  ...\n");
                }
                let sign = match line.kind {
                    LineKind::Add => '+',
                    LineKind::Remove => '-',
                    LineKind::Context => ' ',
                };
                let number = number.map_or(String::new(), |number| number.to_string());
                text.push_str(&format!("{number:>6} {sign}{}\n", printable(&line.content)));
            }
        }
    }
    text
}

/// The lines of a hunk with the numbers that notes use, negative for removed
/// lines, and whether each is close enough to a change to be shown unfolded.
fn noted_lines(hunk: &Hunk) -> Vec<(&DiffLine, Option<i64>, bool)> {
    let mut old = parse_hunk_old_start(&hunk.header).map(|n| n as i64);
    let mut new = parse_hunk_new_start(&hunk.header).map(|n| n as i64);
    let lines = &hunk.lines;
    let changed = |line: &DiffLine| line.kind != LineKind::Context;
    let mut near = vec![false; lines.len()];
    for (index, _) in lines.iter().enumerate().filter(|(_, line)| changed(line)) {
        let end = (index + FOLD_MARGIN + 1).min(lines.len());
        near[index.saturating_sub(FOLD_MARGIN)..end].fill(true);
    }
    let mut noted = Vec::with_capacity(lines.len());
    for (line, near) in lines.iter().zip(near) {
        let number = match line.kind {
            LineKind::Remove => old.map(|n| -n),
            LineKind::Add | LineKind::Context => new,
        };
        noted.push((line, number, near));
        if line.kind != LineKind::Add {
            old = old.map(|n| n + 1);
        }
        if line.kind != LineKind::Remove {
            new = new.map(|n| n + 1);
        }
    }
    noted
}

/// `revu note`: leave a note on a line, or with no arguments every note of a
/// review from stdin.
pub fn run_note(place: Option<String>, words: Vec<String>, what: DiffArgs) -> Result<()> {
    let whole_review = place.is_none();
    let notes: Vec<(String, String)> = match place {
        Some(place) => vec![(place, message(words)?)],
        None => {
            let mut text = String::new();
            let mut stdin = std::io::stdin();
            if stdin.is_terminal() {
                bail!("write a note as PATH:LINE TEXT, or pipe in one such line for each");
            }
            stdin
                .read_to_string(&mut text)
                .context("cannot read stdin")?;
            let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
            lines.map(split_note).collect()
        }
    };
    if notes.is_empty() {
        bail!("there are no notes on stdin");
    }
    let store = store()?;
    let (model, target) = load(&args_for(&what, &store, &store.load()?)?)?;
    // All or none, so that an agent can correct the list and send it again.
    let mut found = Vec::new();
    let mut problems = Vec::new();
    for (place, text) in notes {
        let text = printable(text.trim());
        match find_line(&model, &place) {
            Ok(_) if text.is_empty() => problems.push(format!("`{place}` has no text")),
            Ok(pos) => found.push((pos, text)),
            Err(error) => problems.push(error.to_string()),
        }
    }
    if !problems.is_empty() {
        bail!("nothing was added:\n{}", problems.join("\n"));
    }

    let mut locked = store.lock()?;
    let Reviews { last_id, reviews } = &mut locked.reviews;
    let review = reviews.entry(target.key).or_default();
    review.args = target.args;
    if whole_review {
        review.comments.retain(|comment| !comment.is_finding());
    }
    let count = found.len();
    for (pos, text) in found {
        *last_id += 1;
        let mut comment = Comment::new(*last_id, true, text);
        comment.attach(&model, None, pos);
        // Its text is for the reviewer, so there is nothing to collect.
        comment.stage = Stage::Delivered;
        review.comments.push(comment);
    }
    locked.save()?;
    let plural = if count == 1 { "" } else { "s" };
    say(&format!(
        "Added {count} note{plural}. Now run `revu ask` so the reviewer can answer.\n"
    ));
    Ok(())
}

/// Split `PATH:LINE TEXT`. The path may hold spaces, so the place ends at the
/// first word that ends in a line number.
fn split_note(line: &str) -> (String, String) {
    let mut ends = line.match_indices(' ').map(|(at, _)| at);
    let end = ends.find(|&at| split_place(&line[..at]).is_some());
    let (place, text) = line.split_at(end.unwrap_or(line.len()));
    (place.to_string(), text.to_string())
}

/// Split `PATH:LINE`. The line is negative for a removed one.
fn split_place(place: &str) -> Option<(&str, i64)> {
    let (path, line) = place.rsplit_once(':')?;
    let line = line.parse().ok().filter(|&line| line != 0)?;
    Some((path.strip_prefix("./").unwrap_or(path), line))
}

/// The line that `place` names. Only lines the reviewer sees without unfolding
/// count: a note elsewhere would go unnoticed.
fn find_line(model: &DiffModel, place: &str) -> Result<LinePos> {
    let Some((path, line)) = split_place(place) else {
        bail!("`{place}` is not a place such as src/main.rs:42");
    };
    let Some(file) = model
        .files
        .iter()
        .position(|f| f.path == path || printable(&f.path) == path)
    else {
        let paths: Vec<&str> = model.files.iter().map(|f| f.path.as_str()).collect();
        bail!(
            "`{path}` is not in the diff, which has: {}",
            paths.join(", ")
        );
    };
    for (hunk, lines) in model.files[file].hunks.iter().enumerate() {
        let mut lines = noted_lines(lines).into_iter();
        if let Some(line) = lines.position(|(_, number, near)| near && number == Some(line)) {
            return Ok(LinePos { file, hunk, line });
        }
    }
    bail!("`{place}` is not a changed line or next to one; `revu changes` prints those")
}

/// Marks a skill file as ours to replace.
const SKILL_MARK: &str = "<!-- Written by `revu setup`, which replaces this file. -->";

const SKILL: &str = include_str!("skill.md");

/// `revu setup`: give the coding agents on this machine the revu skill.
pub fn run_setup() -> Result<()> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let home = PathBuf::from(set("HOME").context("$HOME is not set")?);
    let claude = set("CLAUDE_CONFIG_DIR").map_or_else(|| home.join(".claude"), PathBuf::from);
    let agents = home.join(".agents");
    let mut written = 0;
    // Codex and several others read ~/.agents/skills.
    let others = agents.is_dir() || home.join(".codex").is_dir();
    for (name, dir, installed) in [
        ("Claude Code", &claude, claude.is_dir()),
        ("Codex and others", &agents, others),
    ] {
        if installed {
            let path = dir.join("skills/revu/SKILL.md");
            install_skill(&path)?;
            say(&format!("{name}: wrote {}\n", path.display()));
            written += 1;
        }
    }
    if written == 0 {
        bail!(
            "found no coding agent (looked for {}, ~/.codex, and ~/.agents); \
             any agent can use revu if you tell it to run `revu ask`",
            claude.display()
        );
    }
    say(
        "\nIn a new agent session, type /revu (Codex: $revu) to review the \
         changes, or /revu check to have the agent review them first.\n",
    );
    Ok(())
}

fn install_skill(path: &Path) -> Result<()> {
    if fs::read_to_string(path).is_ok_and(|text| !text.contains(SKILL_MARK)) {
        bail!(
            "{} was not written by revu; move it away first",
            path.display()
        );
    }
    let write = || {
        fs::create_dir_all(path.parent().expect("a file in a directory"))?;
        fs::write(path, format!("{SKILL}\n{SKILL_MARK}\n"))
    };
    write().with_context(|| format!("cannot write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse_unified_diff;

    const DIFF: &str = "\
diff --git a/a.rs b/a.rs
--- a/a.rs
+++ b/a.rs
@@ -10,3 +10,4 @@
 fn one() {
-    old();
+    new();
+    extra();
 }
";

    #[test]
    fn a_note_goes_to_the_line_with_that_number() {
        let model = parse_unified_diff(DIFF);
        assert_eq!(find_line(&model, "a.rs:11").unwrap().line, 2);
        assert_eq!(find_line(&model, "./a.rs:13").unwrap().line, 4);
        assert_eq!(find_line(&model, "a.rs:-11").unwrap().line, 1);
        for (place, problem) in [
            ("a.rs:14", "not a changed line"),
            ("a.rs:-12", "not a changed line"),
            ("a.rs", "not a place"),
            ("b.rs:1", "which has: a.rs"),
        ] {
            let error = find_line(&model, place).unwrap_err().to_string();
            assert!(error.contains(problem), "{place}: {error}");
        }
    }

    #[test]
    fn a_note_far_from_any_change_is_refused() {
        let context = " x\n".repeat(20);
        let diff = format!(
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,20 +1,21 @@\n+new\n{context}"
        );
        let model = parse_unified_diff(&diff);
        assert!(find_line(&model, "a.rs:4").is_ok());
        assert!(find_line(&model, "a.rs:5").is_err());
        let text = numbered_diff(&model);
        assert_eq!(
            text,
            "\n== a.rs\n     1 +new\n     2  x\n     3  x\n     4  x\n"
        );
    }

    #[test]
    fn the_printed_numbers_are_the_ones_notes_take() {
        let text = numbered_diff(&parse_unified_diff(DIFF));
        let expected = "\n== a.rs\n    10  fn one() {\n   -11 -    old();\n    \
                        11 +    new();\n    12 +    extra();\n    13  }\n";
        assert_eq!(text, expected);
    }

    #[test]
    fn a_note_line_splits_after_the_line_number() {
        let split = |line| {
            let (place, text) = split_note(line);
            (place, text.trim().to_string())
        };
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(
            split("a.rs:3 see b.rs:4 too"),
            pair("a.rs:3", "see b.rs:4 too")
        );
        assert_eq!(split("my file.rs:-3 why"), pair("my file.rs:-3", "why"));
        assert_eq!(split("no place"), pair("no place", ""));
    }

    #[test]
    fn the_way_out_without_a_window_names_the_same_diff() {
        let text = by_hand(&[]);
        assert!(text.contains("`revu`") && text.contains("`revu ask --wait`"));
        let text = by_hand(&["diff", "main...HEAD"].map(String::from));
        assert!(text.contains("`revu diff main...HEAD`"), "{text}");
        assert!(text.contains("`revu ask --wait main...HEAD`"), "{text}");
    }

    #[test]
    fn the_skill_has_the_required_front_matter() {
        assert!(SKILL.starts_with("---\nname: revu\ndescription: "));
        assert!(SKILL[4..].contains("\n---\n"));
    }

    #[test]
    fn setup_replaces_its_own_skill_but_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("skills/revu/SKILL.md");
        install_skill(&path).unwrap();
        install_skill(&path).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("revu ask"));
        fs::write(&path, "mine").unwrap();
        assert!(install_skill(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine");
    }
}
