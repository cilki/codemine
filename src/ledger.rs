//! What every (task, repository) pair has yielded so far, and when it last
//! had a turn: what the chooser is shown of each pair's history, so it can
//! tell a pair that keeps delivering from one that keeps coming up empty,
//! and a pair that ran a moment ago from one that hasn't in weeks. It also
//! compares each pair's last turn with when the default branch last moved.
//!
//! The ledger lives in `ledger.json` at the workspace root. It is advisory:
//! losing it costs the chooser what it knew of each pair's past turns.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::config::ForgeKind;
use crate::status::Outcome;
use crate::workspace::JsonStore;

/// One pair's history.
#[derive(Serialize, Deserialize, Clone, Default, PartialEq, Eq, Debug)]
struct Entry {
    /// When the pair's most recent turn started, in epoch seconds.
    drawn: u64,
    /// Turns that changed something on the forge.
    completed: u32,
    /// Turns that answered `TASK SKIPPED`.
    skipped: u32,
    /// How many of those the pair's latest turns are, back to the last one
    /// that completed. Absent from a ledger written before it was counted,
    /// where it reads as none.
    #[serde(default)]
    streak: u32,
}

/// The per-pair history, keyed by forge, repository, and task.
pub struct Ledger {
    entries: JsonStore<BTreeMap<String, Entry>>,
}

impl Ledger {
    /// Load the ledger from `path`. An unreadable or malformed file is logged
    /// and dropped rather than failing startup: it is only ever a hint to the
    /// chooser.
    pub fn load(path: PathBuf) -> Ledger {
        Ledger {
            entries: JsonStore::load(path),
        }
    }

    /// Note that the pair had a turn starting at `drawn` that ended in
    /// `outcome`. Only a completed or skipped turn says anything about the
    /// pair's yield; a turn that failed, timed out, or was cancelled never
    /// got to answer, so it moves the pair's clock and nothing else.
    pub fn record(&self, task: &str, forge: ForgeKind, repo: &str, drawn: u64, outcome: Outcome) {
        let mut entries = self.entries.lock();
        let entry = entries.entry(key(task, forge, repo)).or_default();
        entry.drawn = drawn;
        match outcome {
            Outcome::Completed => {
                entry.completed += 1;
                entry.streak = 0;
            }
            Outcome::Skipped => {
                entry.skipped += 1;
                entry.streak = entry.streak.saturating_add(1);
            }
            Outcome::Failed | Outcome::Timeout | Outcome::Canceled => {}
        }
        self.entries.save(&entries);
    }

    /// The pair's history as the chooser is shown it; None for a pair that
    /// has never had a turn.
    pub fn history(&self, task: &str, forge: ForgeKind, repo: &str) -> Option<History> {
        let entries = self.entries.lock();
        let entry = entries.get(&key(task, forge, repo))?;
        Some(History {
            drawn: entry.drawn,
            completed: entry.completed,
            skipped: entry.skipped,
            streak: entry.streak,
        })
    }
}

/// One pair's history, read out of the ledger: when its latest turn
/// started, how many of its turns completed and skipped, and how many of
/// the latest skipped in a row.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct History {
    pub drawn: u64,
    pub completed: u32,
    pub skipped: u32,
    pub streak: u32,
}

/// One task's entry for one repository. None of the three parts can contain a
/// colon — forge and task are fixed slugs, and forge paths are
/// `<owner>/<repo>` — so a flat key stays unambiguous and readable in the
/// file.
pub fn key(task: &str, forge: ForgeKind, repo: &str) -> String {
    format!("{}:{repo}:{task}", forge.name())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: u64 = 3600;
    const NOW: u64 = 1_700_000_000;

    fn ledger(root: &tempfile::TempDir) -> Ledger {
        Ledger::load(root.path().join("ledger.json"))
    }

    /// A turn that never got to answer moves the pair's clock and nothing
    /// else, so an outage neither rewards nor punishes a pair.
    #[test]
    fn a_turn_that_did_not_answer_only_moves_the_clock() {
        let root = tempfile::tempdir().unwrap();
        let ledger = ledger(&root);
        let drawn = NOW - 2 * HOUR;
        for outcome in [Outcome::Failed, Outcome::Timeout, Outcome::Canceled] {
            ledger.record("docs", ForgeKind::Github, "me/repo", drawn, outcome);
        }
        let entry = ledger.entries.lock()["github:me/repo:docs"].clone();
        assert_eq!(
            entry,
            Entry {
                drawn,
                ..Entry::default()
            }
        );
    }

    /// The same pair under another forge, repository, or task is its own
    /// entry, and a completed turn ends a run of skipped ones.
    #[test]
    fn entries_are_per_forge_repository_and_task() {
        let root = tempfile::tempdir().unwrap();
        let ledger = ledger(&root);
        for _ in 0..2 {
            ledger.record("docs", ForgeKind::Github, "me/repo", NOW, Outcome::Skipped);
        }
        let history = |task, kind, repo| ledger.history(task, kind, repo);
        assert_eq!(
            history("docs", ForgeKind::Github, "me/repo"),
            Some(History {
                drawn: NOW,
                completed: 0,
                skipped: 2,
                streak: 2
            })
        );
        assert_eq!(history("coverage", ForgeKind::Github, "me/repo"), None);
        assert_eq!(history("docs", ForgeKind::Github, "me/other"), None);
        assert_eq!(history("docs", ForgeKind::Gitea, "me/repo"), None);

        ledger.record(
            "docs",
            ForgeKind::Github,
            "me/repo",
            NOW + HOUR,
            Outcome::Completed,
        );
        let after = history("docs", ForgeKind::Github, "me/repo").unwrap();
        assert_eq!(
            (after.drawn, after.completed, after.streak),
            (NOW + HOUR, 1, 0)
        );
    }

    #[test]
    fn entries_survive_a_restart() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ledger.json");
        let ledger = Ledger::load(path.clone());
        ledger.record(
            "docs",
            ForgeKind::Github,
            "me/repo",
            NOW,
            Outcome::Completed,
        );
        ledger.record("docs", ForgeKind::Github, "me/repo", NOW, Outcome::Skipped);
        drop(ledger);
        let reloaded = Ledger::load(path);
        let entry = reloaded.entries.lock().get("github:me/repo:docs").cloned();
        assert_eq!(
            entry,
            Some(Entry {
                drawn: NOW,
                completed: 1,
                skipped: 1,
                streak: 1
            })
        );
    }

    /// A ledger written before streaks were counted has none in it, and
    /// still loads: every pair starts with none, rather than the whole
    /// history being dropped as malformed.
    #[test]
    fn a_ledger_without_streaks_still_loads() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ledger.json");
        std::fs::write(
            &path,
            r#"{"github:me/repo:bump":{"drawn":1700000000,"completed":2,"skipped":9}}"#,
        )
        .unwrap();
        let ledger = Ledger::load(path);
        let entry = ledger.entries.lock()["github:me/repo:bump"].clone();
        assert_eq!((entry.completed, entry.skipped, entry.streak), (2, 9, 0));
    }

    /// A ledger that can't be read is dropped, not fatal.
    #[test]
    fn a_malformed_ledger_is_ignored() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ledger.json");
        std::fs::write(&path, "not json").unwrap();
        assert!(Ledger::load(path).entries.lock().is_empty());
    }
}
