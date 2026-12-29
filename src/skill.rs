//! The skill that teaches coding agents to use revu (`skill.md`): `revu setup`
//! installs it, and every later run of revu keeps it current, so an upgrade needs
//! no second setup.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::gitlab::sha1_hex;

const SKILL: &str = include_str!("skill.md");

/// Marks a skill file as ours to replace.
const MARK: &str = "<!-- Written by `revu setup`, which replaces this file. -->";

/// The SHA-1 of each skill that was installed without a stamp, up to 0.5.2.
const UNSTAMPED: [&str; 4] = [
    "c70a50d326f3564a2a09dfe845516f431854dbfa",
    "f3e539d2bb89d6e463ad0fbb4c0af33ee62b3df8",
    "f139095da4c067443e797682b35f8c36b8eab881",
    "a42692c9bb2ef394370738e62e7e0d9cd5d40ab7",
];

/// An agent that reads skills: its name, whether it is on this machine, and the
/// file it would read.
struct Agent {
    name: &'static str,
    present: bool,
    skill: PathBuf,
}

fn agents() -> Option<[Agent; 2]> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let home = PathBuf::from(set("HOME")?);
    let claude = set("CLAUDE_CONFIG_DIR").map_or_else(|| home.join(".claude"), PathBuf::from);
    let others = home.join(".agents");
    let file = "skills/revu/SKILL.md";
    Some([
        Agent {
            name: "Claude Code",
            present: claude.is_dir(),
            skill: claude.join(file),
        },
        Agent {
            name: "Codex and others",
            present: others.is_dir() || home.join(".codex").is_dir(),
            skill: others.join(file),
        },
    ])
}

/// `revu setup`: give the coding agents on this machine the revu skill.
pub fn run_setup() -> Result<()> {
    let agents = agents().context("$HOME is not set")?;
    let mut present = agents.iter().filter(|agent| agent.present).peekable();
    if present.peek().is_none() {
        bail!(
            "found no coding agent (looked for {}, ~/.codex, and ~/.agents); \
             any agent can use revu if you tell it to run `revu ask`",
            agents[0]
                .skill
                .ancestors()
                .nth(3)
                .unwrap_or(Path::new("~/.claude"))
                .display()
        );
    }
    for agent in present {
        install(&agent.skill)?;
        println!("{}: wrote {}", agent.name, agent.skill.display());
    }
    println!(
        "\nIn a new agent session, type /revu (Codex: $revu) to review the \
         changes, or /revu check to have the agent review them first."
    );
    Ok(())
}

fn install(path: &Path) -> Result<()> {
    if fs::read_to_string(path).is_ok_and(|text| !text.contains(MARK)) {
        bail!(
            "{} was not written by revu; move it away first",
            path.display()
        );
    }
    let write = || {
        fs::create_dir_all(path.parent().expect("a file in a directory"))?;
        replace(path)
    };
    write().with_context(|| format!("cannot write {}", path.display()))
}

/// Bring the installed skills up to this version of revu. Leaves alone what the
/// user removed, edited, or wrote, and what a newer revu installed. Failing is
/// fine: an agent's sandbox may forbid it, and the next run tries again.
pub fn refresh() {
    for agent in agents().into_iter().flatten() {
        let Ok(installed) = fs::read_to_string(&agent.skill) else {
            continue;
        };
        if !is_outdated(&installed, env!("CARGO_PKG_VERSION")) {
            continue;
        }
        if allows_more(SKILL, &installed) {
            eprintln!(
                "revu: the skill for {} needs new permissions; run `revu setup` to update it",
                agent.name
            );
            continue;
        }
        let _ = replace(&agent.skill);
    }
}

/// Write our skill to `path`. An agent may read it at any time, so never half of it.
fn replace(path: &Path) -> std::io::Result<()> {
    // A dotfiles manager may keep the file elsewhere and link to it.
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(stamped(SKILL, env!("CARGO_PKG_VERSION")).as_bytes())?;
    temp.persist(path)?;
    Ok(())
}

/// Whether the commands that `new` lets an agent run without asking include one
/// that `old` does not. Only the user can allow that, with `revu setup`.
fn allows_more(new: &str, old: &str) -> bool {
    let allowed = |skill: &str| -> Vec<String> {
        let mut lines = skill.lines();
        let line = lines.find_map(|line| line.strip_prefix("allowed-tools: "));
        let tools = line.unwrap_or_default().split(") ");
        let tools = tools.map(|tool| tool.trim_end_matches(')').to_string());
        tools.filter(|tool| !tool.is_empty()).collect()
    };
    let old = allowed(old);
    let covers = |old: &String, tool: &String| {
        let prefix = old.strip_suffix('*');
        old == tool || prefix.is_some_and(|prefix| tool.starts_with(prefix))
    };
    let mut new = allowed(new).into_iter();
    new.any(|tool| !old.iter().any(|old| covers(old, &tool)))
}

/// The skill file: the skill, the mark, and which revu wrote what.
fn stamped(skill: &str, version: &str) -> String {
    let sum = sha1_hex(skill.as_bytes());
    format!("{skill}\n{MARK}\n<!-- revu {version} {sum} -->\n")
}

/// Whether `installed` is an unedited skill from revu `version` or older that is
/// not the one we have.
fn is_outdated(installed: &str, version: &str) -> bool {
    let Some((skill, after)) = installed.split_once(&format!("\n{MARK}\n")) else {
        return false;
    };
    if skill == SKILL {
        return false;
    }
    let sum = sha1_hex(skill.as_bytes());
    if after.trim().is_empty() {
        return UNSTAMPED.contains(&sum.as_str());
    }
    let stamp = after.trim().strip_prefix("<!-- revu ");
    let stamp = stamp.and_then(|stamp| stamp.strip_suffix(" -->")?.split_once(' '));
    stamp.is_some_and(|(by, stamped)| stamped == sum && numbers(by) <= numbers(version))
}

/// `0.5.10` as numbers, so that it comes after `0.5.9`.
fn numbers(version: &str) -> Vec<u64> {
    let parts = version.split(['.', '-']);
    parts.map(|part| part.parse().unwrap_or(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_unedited_older_skill_is_replaced() {
        let old = stamped("old\n", "0.5.9");
        assert!(is_outdated(&old, "0.5.10"));
        assert!(is_outdated(&old, "0.5.9"));
        // Another copy of revu on this machine is newer.
        assert!(!is_outdated(&old, "0.5.8"));
        assert!(!is_outdated(&old.replace("old", "mine"), "0.6.0"));
        assert!(!is_outdated(&format!("{old}\nMy own rule.\n"), "0.6.0"));
        assert!(!is_outdated("Someone's own skill.\n", "0.6.0"));
        assert!(!is_outdated(&stamped(SKILL, "0.5.0"), "0.6.0"));
        // Before stamps there was only the mark.
        assert!(!is_outdated(&format!("edited\n{MARK}\n"), "0.6.0"));
    }

    #[test]
    fn a_skill_that_allows_more_is_not_installed_unasked() {
        let tools = |tools: &str| format!("---\nallowed-tools: {tools}\n---\n");
        let old = tools("Bash(revu ask *) Bash(revu note *)");
        assert!(!allows_more(&old, &old));
        assert!(!allows_more(&tools("Bash(revu ask *)"), &old));
        assert!(!allows_more(&old, &tools("Bash(revu *)")));
        assert!(allows_more(&tools("Bash(revu *)"), &old));
        assert!(allows_more(&tools("Bash(revu ask *) Read"), &old));
        // Ours is written the way this reads it.
        assert!(allows_more(SKILL, ""));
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
        install(&path).unwrap();
        install(&path).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("revu ask"));
        fs::write(&path, "mine").unwrap();
        assert!(install(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine");
    }
}
