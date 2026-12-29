//! View-state persistence (`state.json`).
//!
//! The interactive toggles survive across runs by being saved to
//! `~/.config/revu/state.json` (XDG-honored) on quit and reloaded on startup.
//!
//! Precedence: what a config file or a flag sets wins; `state.json` decides the
//! rest, over the built-in defaults. A setting from a config file is not saved
//! either ([`SetInFile`]). A missing or malformed file is not an error: startup
//! falls back to the defaults rather than crashing.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{config_dir, SetInFile};

/// The persisted display toggles. Defaults mirror the config defaults so a
/// fresh install (no `state.json`) behaves identically whether or not the file
/// exists yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewState {
    pub line_numbers: bool,
    pub wrap_lines: bool,
    pub hunk_headers: bool,
    pub context_collapsed: bool,
}

impl Default for ViewState {
    fn default() -> Self {
        Self {
            line_numbers: true,
            wrap_lines: false,
            hunk_headers: true,
            context_collapsed: false,
        }
    }
}

impl ViewState {
    /// Parse view-state from JSON text, falling back to defaults on malformed
    /// input (no panic). Pure, so the missing/malformed behavior is testable
    /// without the filesystem.
    #[cfg(test)]
    fn from_json(s: &str) -> ViewState {
        serde_json::from_str(s).unwrap_or_default()
    }

    fn parse_json(s: &str) -> Option<ViewState> {
        serde_json::from_str(s).ok()
    }

    /// Load the persisted state if a `state.json` exists and is readable. Returns
    /// `None` when the file is absent or malformed, so the caller can keep the
    /// config-derived defaults.
    pub fn load() -> Option<ViewState> {
        let text = fs::read_to_string(state_path()?).ok()?;
        ViewState::parse_json(&text)
    }

    /// Write the state to `state.json`, creating the config directory if needed.
    /// Best-effort: a write failure is reported to the caller but never aborts
    /// the review session.
    pub fn save(self, set_in_file: SetInFile) -> std::io::Result<()> {
        let Some(path) = state_path() else {
            return Ok(());
        };
        let saved = ViewState::load().unwrap_or_default();
        self.keep_saved(saved, set_in_file).save_to(&path)
    }

    /// Leave what a config file sets as it is in `saved`. Otherwise one
    /// repository's `.revu/config.toml` would change the view of all the others.
    fn keep_saved(mut self, saved: ViewState, set_in_file: SetInFile) -> ViewState {
        if set_in_file.line_numbers {
            self.line_numbers = saved.line_numbers;
        }
        if set_in_file.wrap_lines {
            self.wrap_lines = saved.wrap_lines;
        }
        if set_in_file.hunk_headers {
            self.hunk_headers = saved.hunk_headers;
        }
        self
    }

    fn save_to(&self, path: &Path) -> std::io::Result<()> {
        let Some(parent) = path.parent() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "state path has no parent directory",
            ));
        };
        fs::create_dir_all(parent)?;
        let json = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.write_all(&json)?;
        temp.as_file_mut().sync_all()?;
        temp.persist(path).map_err(|error| error.error)?;
        Ok(())
    }
}

fn state_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("state.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_json() {
        let state = ViewState {
            line_numbers: false,
            wrap_lines: true,
            hunk_headers: false,
            context_collapsed: true,
        };
        let json = serde_json::to_string(&state).unwrap();
        let back = ViewState::from_json(&json);
        assert_eq!(state, back);
    }

    #[test]
    fn malformed_json_falls_back_to_default() {
        assert_eq!(
            ViewState::from_json("not json at all"),
            ViewState::default()
        );
        assert_eq!(ViewState::from_json(""), ViewState::default());
        // Partial/garbage object also degrades to default rather than panicking.
        assert_eq!(
            ViewState::from_json("{\"line_numbers\":"),
            ViewState::default()
        );
        assert!(ViewState::parse_json("not json at all").is_none());
    }

    #[test]
    fn what_a_config_file_sets_is_not_saved() {
        let saved = ViewState {
            line_numbers: false,
            wrap_lines: false,
            hunk_headers: false,
            context_collapsed: false,
        };
        let shown = ViewState {
            line_numbers: true,
            wrap_lines: true,
            hunk_headers: true,
            context_collapsed: true,
        };
        let save = |line_numbers, wrap_lines, hunk_headers| {
            let set_in_file = SetInFile {
                line_numbers,
                wrap_lines,
                hunk_headers,
            };
            let state = shown.keep_saved(saved, set_in_file);
            assert!(state.context_collapsed, "no config key sets this");
            (state.line_numbers, state.wrap_lines, state.hunk_headers)
        };
        assert_eq!(save(false, false, false), (true, true, true));
        assert_eq!(save(true, false, false), (false, true, true));
        assert_eq!(save(false, true, false), (true, false, true));
        assert_eq!(save(false, false, true), (true, true, false));
    }

    #[test]
    fn save_atomically_replaces_existing_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        fs::write(&path, "old").unwrap();
        let state = ViewState {
            line_numbers: false,
            wrap_lines: true,
            hunk_headers: false,
            context_collapsed: true,
        };
        state.save_to(&path).unwrap();
        assert_eq!(
            ViewState::parse_json(&fs::read_to_string(&path).unwrap()),
            Some(state)
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
