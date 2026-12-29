//! The commands a coding agent runs: `ask` opens the review for the person and
//! waits for their comments, `reply` and `note` answer and explain, `comments`
//! lists, and `setup` teaches installed agents about all of this.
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
use crate::diff::{DiffModel, LineKind};
use crate::open_window;
use crate::render::parse_hunk_new_start;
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

/// `revu note`: explain a line to the reviewer, before or while they read it.
pub fn run_note(place: &str, words: Vec<String>) -> Result<()> {
    let text = message(words)?;
    let (path, line) = place
        .rsplit_once(':')
        .and_then(|(path, line)| Some((path, line.parse::<usize>().ok()?)))
        .context("write the place as PATH:LINE, such as src/main.rs:42")?;
    let store = store()?;
    let reviews = store.load()?;
    let open = open_review(&store, &reviews);
    let args = match open.and_then(|key| Some(reviews.reviews.get(&key)?.args.clone())) {
        Some(args) => args,
        None => default_args()?,
    };
    let (model, target) = load(&args)?;
    let path = path.strip_prefix("./").unwrap_or(path);
    let pos = find_line(&model, path, line)?;

    let mut locked = store.lock()?;
    locked.reviews.last_id += 1;
    let id = locked.reviews.last_id;
    let mut comment = Comment::new(id, true, text);
    comment.attach(&model, None, pos);
    // Its text is for the reviewer, so there is nothing to collect.
    comment.stage = Stage::Delivered;
    let review = locked.reviews.reviews.entry(target.key).or_default();
    review.args = target.args;
    review.comments.push(comment);
    locked.save()?;
    say(&format!("Added note {id} on {path}:{line}.\n"));
    Ok(())
}

/// The line numbered `line` in the new version of `path`.
fn find_line(model: &DiffModel, path: &str, line: usize) -> Result<LinePos> {
    let Some(file) = model.files.iter().position(|f| f.path == path) else {
        let paths: Vec<&str> = model.files.iter().map(|f| f.path.as_str()).collect();
        bail!(
            "`{path}` is not in the diff, which has: {}",
            paths.join(", ")
        );
    };
    for (hunk, lines) in model.files[file].hunks.iter().enumerate() {
        let Some(mut number) = parse_hunk_new_start(&lines.header) else {
            continue;
        };
        for (index, content) in lines.lines.iter().enumerate() {
            if content.kind == LineKind::Remove {
                continue;
            }
            if number == line {
                return Ok(LinePos {
                    file,
                    hunk,
                    line: index,
                });
            }
            number += 1;
        }
    }
    bail!("line {line} of `{path}` is not in the diff")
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
        "\nIn a new agent session, type /revu (Codex: $revu), or just ask to review \
         the changes.\n",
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
    fn a_note_goes_to_the_new_line_with_that_number() {
        let model = parse_unified_diff(DIFF);
        assert_eq!(find_line(&model, "a.rs", 11).unwrap().line, 2);
        assert_eq!(find_line(&model, "a.rs", 13).unwrap().line, 4);
        let error = find_line(&model, "a.rs", 14).unwrap_err().to_string();
        assert!(error.contains("not in the diff"), "{error}");
        let error = find_line(&model, "b.rs", 1).unwrap_err().to_string();
        assert!(error.ends_with("which has: a.rs"), "{error}");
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
