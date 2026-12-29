//! Saved reviews, and how two revu processes find each other: one JSON file and a
//! few lock files in the git directory. There is no server and no socket.
//!
//! The reviewer's revu and an agent's `revu ask`, `reply`, and `note` all change
//! `reviews.json`. Each change holds `lock`, rereads the file, and replaces it
//! atomically, so readers never need the lock.
//!
//! A process says that it is there by locking a file (`open.KEY` for an open
//! review, `waiting.KEY` for a waiting agent). The system drops the lock when the
//! process ends, however it ends, so there is nothing stale to clean up.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::comments::Comment;

/// Everything saved for one repository (one worktree, when there are several).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reviews {
    /// The last comment id given out.
    #[serde(default)]
    pub last_id: u64,
    /// By what is reviewed, such as `worktree` or `pr 12`.
    #[serde(default)]
    pub reviews: BTreeMap<String, Review>,
}

/// The review of one diff.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    /// The revu arguments that open this diff.
    #[serde(default)]
    pub args: Vec<String>,
    /// How often the reviewer has sent a review. A waiting agent watches this to
    /// notice one without comments.
    #[serde(default)]
    pub rounds: u64,
    #[serde(default)]
    pub comments: Vec<Comment>,
    /// Reviewed files, with the fingerprint of the diff that was reviewed.
    #[serde(default)]
    pub reviewed_files: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

/// The saved reviews, held against other writers until dropped.
pub struct Locked {
    pub reviews: Reviews,
    path: PathBuf,
    _lock: File,
}

/// Held for as long as this process is there.
#[derive(Debug)]
pub struct Presence {
    _lock: File,
}

/// Changes whenever the reviews are saved.
pub type Stamp = (SystemTime, u64);

impl Store {
    /// The store inside `git_dir`, which nothing is written to yet.
    pub fn new(git_dir: &Path) -> Self {
        Self {
            dir: git_dir.join("revu"),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self) -> PathBuf {
        self.dir.join("reviews.json")
    }

    fn open_file(&self, name: &str) -> std::io::Result<File> {
        fs::create_dir_all(&self.dir)?;
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(name))
    }

    pub fn load(&self) -> Result<Reviews> {
        let path = self.path();
        let text = match fs::read_to_string(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Reviews::default()),
            text => text.with_context(|| format!("cannot read {}", path.display()))?,
        };
        serde_json::from_str(&text)
            .with_context(|| format!("{} is damaged; delete it to start over", path.display()))
    }

    /// Read the reviews and keep other writers out until the result is dropped.
    pub fn lock(&self) -> Result<Locked> {
        let failed = || format!("cannot save the review in {}", self.dir.display());
        let lock = self.open_file("lock").with_context(failed)?;
        lock.lock().with_context(failed)?;
        Ok(Locked {
            reviews: self.load()?,
            path: self.path(),
            _lock: lock,
        })
    }

    pub fn stamp(&self) -> Option<Stamp> {
        let meta = fs::metadata(self.path()).ok()?;
        Some((meta.modified().ok()?, meta.len()))
    }

    /// Say that this process is there. `None` when another one already does, or
    /// someone is checking at this very moment, so callers try again later.
    pub fn announce(&self, role: &str, key: &str) -> Option<Presence> {
        let lock = self.open_file(&presence_name(role, key)).ok()?;
        lock.try_lock().ok()?;
        Some(Presence { _lock: lock })
    }

    pub fn is_present(&self, role: &str, key: &str) -> bool {
        // Shared, so that two processes checking at once do not see each other.
        File::open(self.dir.join(presence_name(role, key)))
            .is_ok_and(|file| matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock)))
    }
}

/// A file name for a review key, which may hold any revision name.
fn presence_name(role: &str, key: &str) -> String {
    let safe = |c: char| if c.is_ascii_alphanumeric() { c } else { '-' };
    let key: String = key.chars().map(safe).take(100).collect();
    format!("{role}.{key}")
}

impl Locked {
    pub fn save(&self) -> Result<()> {
        let failed = || format!("cannot save {}", self.path.display());
        let json = serde_json::to_vec_pretty(&self.reviews).with_context(failed)?;
        let dir = self.path.parent().expect("a file in the store");
        let mut temp = tempfile::NamedTempFile::new_in(dir).with_context(failed)?;
        temp.write_all(&json).with_context(failed)?;
        temp.persist(&self.path).with_context(failed)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reviews_survive_a_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        assert_eq!(store.load().unwrap(), Reviews::default());
        assert_eq!(store.stamp(), None);

        let mut locked = store.lock().unwrap();
        locked.reviews.last_id = 4;
        let review = locked.reviews.reviews.entry("pr 7".into()).or_default();
        review.comments.push(Comment::new(4, true, "note".into()));
        locked.save().unwrap();
        assert_eq!(store.load().unwrap(), locked.reviews);
        assert!(store.stamp().is_some());
    }

    #[test]
    fn a_damaged_file_is_an_error_and_stays() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        drop(store.lock().unwrap());
        fs::write(store.path(), "{").unwrap();
        assert!(store.lock().is_err());
        assert_eq!(fs::read_to_string(store.path()).unwrap(), "{");
    }

    #[test]
    fn presence_lasts_as_long_as_it_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        assert!(!store.is_present("open", "range a/b...c"));
        let held = store.announce("open", "range a/b...c").unwrap();
        assert!(store.is_present("open", "range a/b...c"));
        assert!(!store.is_present("waiting", "range a/b...c"));
        assert!(store.announce("open", "range a/b...c").is_none());
        drop(held);
        assert!(!store.is_present("open", "range a/b...c"));
    }
}
