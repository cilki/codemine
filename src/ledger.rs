//! What every (task, repository) pair has yielded so far, and when it last
//! had a turn. Three things in the draw read it: the timed triggers, which
//! are due a period after the pair's last turn; the random draw's weights,
//! so it can weigh its candidates instead of treating them all alike; and
//! the rest a random pair takes after coming up empty.
//!
//! Without the weights the random draw was uniform, which has two failure
//! modes on a quiet pool: the same pair can come up three turns running
//! while others wait, and a task is drawn as readily on a repository where
//! it has skipped ten times as on one where it has never run.
//!
//! A weight only orders the pairs on the table, though, and a draw always
//! takes one of them: with nothing left to do, the least bad pair still got
//! a turn every pass, a minute after the last. The production runner spent
//! 437 of 500 turns that way, `roleplay` on one unchanged commit 42 times in
//! ten hours. So a random pair that comes up empty is also rested — taken
//! off the table for a while, longer each time it does it again — which
//! lets a pool of them go quiet. Nothing else rests: a forge trigger fires
//! once per event, and a timed one waits out its period.
//!
//! The ledger lives in `ledger.json` at the workspace root. It is advisory:
//! losing it costs a few less well chosen draws, and every timed task
//! reading as due.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::config::ForgeKind;
use crate::status::Outcome;
use crate::workspace::JsonStore;

/// How idle a pair can count as, in hours. A pair that has never had a turn,
/// or hasn't had one in a week, is as stale as it gets; beyond that the
/// draw is deciding between pairs on their yield alone.
const IDLE_CAP_HOURS: f64 = 24.0 * 7.0;

/// How long a pair is rested after a turn that came up empty, in seconds:
/// what such a turn found can't have changed much in less.
const REST_SECS: u64 = 3600;

/// The longest a pair is rested however often it has come up empty in a
/// row. The rest doubles with each one, so this is reached at the sixth; a
/// day is how often a release, an advisory, or a fresh idea is worth asking
/// after on a repository where nothing else has happened.
const MAX_REST_SECS: u64 = 24 * 3600;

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
    /// that completed: what its rest is reckoned from. Absent from a ledger
    /// written before pairs were rested, where it reads as none.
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
    /// draw.
    pub fn load(path: PathBuf) -> Ledger {
        Ledger {
            entries: JsonStore::load(path),
        }
    }

    /// Note that the pair had a turn starting at `drawn` that ended in
    /// `outcome`. Only a completed or skipped turn says anything about the
    /// pair's yield; a turn that failed, timed out, or was cancelled never
    /// got to answer, so it moves the pair's clock and nothing else.
    ///
    /// What comes back is how long the pair is rested for, in seconds, when
    /// the turn came up empty: see [`resting`](Self::resting).
    pub fn record(
        &self,
        task: &str,
        forge: ForgeKind,
        repo: &str,
        drawn: u64,
        outcome: Outcome,
    ) -> Option<u64> {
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
        let rest = (outcome == Outcome::Skipped).then(|| rest(entry.streak));
        self.entries.save(&entries);
        rest
    }

    /// Whether the pair is being left alone at `now`: its latest turns came
    /// up empty and the rest that earned hasn't run out. `seen` is when a
    /// person last did something on the repository (`humans::last_seen`),
    /// asked for only when the pair would otherwise be resting: anything
    /// since the pair's last turn started ends the rest early, since a push,
    /// a merge or a comment is the likeliest reason for there to be work
    /// that turn didn't find.
    pub fn resting(
        &self,
        task: &str,
        forge: ForgeKind,
        repo: &str,
        now: u64,
        seen: impl FnOnce() -> Option<u64>,
    ) -> bool {
        let key = key(task, forge, repo);
        let Some(entry) = self.entries.lock().get(&key).cloned() else {
            return false;
        };
        entry.streak > 0
            && now < entry.drawn.saturating_add(rest(entry.streak))
            && seen().is_none_or(|seen| seen <= entry.drawn)
    }

    /// How far past due the pair is at `now`, in seconds, for a trigger that
    /// fires every `period`; None while its last turn is more recent than
    /// that. A pair that has never had a turn is as overdue as it gets. Any
    /// turn counts as the period's, whatever became of it: one that failed
    /// isn't tried again until the next period, rather than ahead of every
    /// other draw until it stops failing.
    pub fn overdue(
        &self,
        task: &str,
        forge: ForgeKind,
        repo: &str,
        now: u64,
        period: u64,
    ) -> Option<u64> {
        match self.entries.lock().get(&key(task, forge, repo)) {
            None => Some(u64::MAX),
            Some(entry) => now.saturating_sub(entry.drawn).checked_sub(period),
        }
    }

    /// How much the draw should favour the pair at `now`, relative to the
    /// others on the table. Positive, and larger for a pair that has waited
    /// longer and paid off more often.
    pub fn weight(&self, task: &str, forge: ForgeKind, repo: &str, now: u64) -> f64 {
        let key = key(task, forge, repo);
        weigh(self.entries.lock().get(&key), now)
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

/// How long a pair is rested after `streak` turns in a row that came up
/// empty: `REST_SECS` after the first, doubling up to `MAX_REST_SECS`.
fn rest(streak: u32) -> u64 {
    // Clamped before the shift, which is undefined past the width of the
    // integer; anything past the fifth doubling is over the cap already.
    let doublings = streak.saturating_sub(1).min(16);
    (REST_SECS << doublings).min(MAX_REST_SECS)
}

/// The weight of a pair with history `entry`, or none, at `now`: the hours
/// it has sat idle (plus one, so a pair drawn this very hour still has a
/// weight) capped at a week, times its hit rate with a Laplace prior. A
/// never-drawn pair counts as fully idle and at even odds, so it outranks
/// everything that has run recently and everything that has mostly skipped,
/// but not a long-idle pair that has usually completed. A pair that always
/// skips sinks toward — but never reaches — zero, so it is still drawn once
/// everything else has had its turn.
fn weigh(entry: Option<&Entry>, now: u64) -> f64 {
    let (idle_hours, completed, skipped) = match entry {
        None => (IDLE_CAP_HOURS, 0, 0),
        Some(entry) => {
            let idle = now.saturating_sub(entry.drawn) as f64 / 3600.0;
            (
                (idle + 1.0).min(IDLE_CAP_HOURS),
                entry.completed,
                entry.skipped,
            )
        }
    };
    let hit_rate = (f64::from(completed) + 1.0) / (f64::from(completed + skipped) + 2.0);
    idle_hours * hit_rate
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: u64 = 3600;
    const NOW: u64 = 1_700_000_000;

    fn ledger(root: &tempfile::TempDir) -> Ledger {
        Ledger::load(root.path().join("ledger.json"))
    }

    fn weight_of(ledger: &Ledger, task: &str, repo: &str) -> f64 {
        ledger.weight(task, ForgeKind::Github, repo, NOW)
    }

    /// A pair that has never had a turn outranks one that just had one, and
    /// the longer a pair has waited the better its odds, up to the cap.
    #[test]
    fn an_idle_pair_outranks_a_recent_one() {
        let root = tempfile::tempdir().unwrap();
        let ledger = ledger(&root);
        let never = weight_of(&ledger, "docs", "me/never");
        ledger.record("docs", ForgeKind::Github, "me/now", NOW, Outcome::Completed);
        ledger.record(
            "docs",
            ForgeKind::Github,
            "me/day",
            NOW - 24 * HOUR,
            Outcome::Completed,
        );
        ledger.record(
            "docs",
            ForgeKind::Github,
            "me/month",
            NOW - 30 * 24 * HOUR,
            Outcome::Completed,
        );
        let now = weight_of(&ledger, "docs", "me/now");
        let day = weight_of(&ledger, "docs", "me/day");
        let month = weight_of(&ledger, "docs", "me/month");
        assert!(now > 0.0);
        assert!(now < day, "{now} vs {day}");
        assert!(day < month, "{day} vs {month}");
        // A month idle is capped at a week, which with one completion is
        // better odds than never having run at all.
        assert!(never < month, "{never} vs {month}");
        assert!(never > day, "{never} vs {day}");
    }

    /// A pair that keeps skipping sinks below one that keeps delivering, and
    /// below one that has never run, without ever reaching zero.
    #[test]
    fn a_pair_that_always_skips_sinks() {
        let root = tempfile::tempdir().unwrap();
        let ledger = ledger(&root);
        let drawn = NOW - 30 * 24 * HOUR;
        for _ in 0..5 {
            ledger.record("bump", ForgeKind::Github, "me/dry", drawn, Outcome::Skipped);
            ledger.record(
                "bump",
                ForgeKind::Github,
                "me/rich",
                drawn,
                Outcome::Completed,
            );
        }
        let dry = weight_of(&ledger, "bump", "me/dry");
        let rich = weight_of(&ledger, "bump", "me/rich");
        let never = weight_of(&ledger, "bump", "me/never");
        assert!(dry > 0.0);
        assert!(dry < never, "{dry} vs {never}");
        assert!(never < rich, "{never} vs {rich}");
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
        assert_eq!(
            weight_of(&ledger, "docs", "me/repo"),
            weigh(Some(&entry), NOW)
        );
    }

    /// The same pair under another forge, repository, or task is its own
    /// entry.
    #[test]
    fn entries_are_per_forge_repository_and_task() {
        let root = tempfile::tempdir().unwrap();
        let ledger = ledger(&root);
        ledger.record("docs", ForgeKind::Github, "me/repo", NOW, Outcome::Skipped);
        let drawn = weight_of(&ledger, "docs", "me/repo");
        let untouched = weight_of(&ledger, "docs", "me/never");
        assert!(drawn < untouched);
        assert_eq!(weight_of(&ledger, "coverage", "me/repo"), untouched);
        assert_eq!(weight_of(&ledger, "docs", "me/other"), untouched);
        assert_eq!(
            ledger.weight("docs", ForgeKind::Gitea, "me/repo", NOW),
            untouched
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

    /// A pair that comes up empty is taken off the table for an hour, and
    /// for twice as long each time it does so again, up to a day: weighing
    /// alone still drew the least bad of a pool of such pairs on every pass.
    /// A turn that completes clears the count, and one that never got to
    /// answer leaves it where it was.
    #[test]
    fn a_pair_that_came_up_empty_is_rested_longer_each_time() {
        let root = tempfile::tempdir().unwrap();
        let ledger = ledger(&root);
        let nobody = || None;
        let resting = |at: u64| ledger.resting("bump", ForgeKind::Github, "me/repo", at, nobody);
        let record =
            |at: u64, outcome| ledger.record("bump", ForgeKind::Github, "me/repo", at, outcome);
        // A pair with no history, or whose last turn completed, isn't.
        assert!(!resting(NOW));
        assert_eq!(record(NOW, Outcome::Completed), None);
        assert!(!resting(NOW));

        let mut at = NOW;
        for hours in [1, 2, 4, 8, 16, 24, 24] {
            assert_eq!(record(at, Outcome::Skipped), Some(hours * HOUR), "{hours}h");
            assert!(resting(at));
            assert!(resting(at + hours * HOUR - 1), "{hours}h");
            assert!(!resting(at + hours * HOUR), "{hours}h");
            at += hours * HOUR;
        }

        // A turn that failed moves the clock the rest is counted from, and
        // not how long the rest is.
        assert_eq!(record(at, Outcome::Failed), None);
        assert!(resting(at + 24 * HOUR - 1));
        assert!(!resting(at + 24 * HOUR));

        assert_eq!(record(at, Outcome::Completed), None);
        assert!(!resting(at));
        assert_eq!(record(at, Outcome::Skipped), Some(HOUR));

        // Another pair on the same repository has a history of its own.
        assert!(!ledger.resting("todo", ForgeKind::Github, "me/repo", at, nobody));
    }

    /// Someone doing something on the repository after the pair's last turn
    /// started ends its rest: that is when a turn is likeliest to find what
    /// the last one didn't. What they did before it the turn already saw.
    /// The feed is only asked about a pair that would otherwise be resting.
    #[test]
    fn a_person_on_the_repository_ends_the_rest() {
        let root = tempfile::tempdir().unwrap();
        let ledger = ledger(&root);
        let asked = std::cell::Cell::new(0);
        let resting = |seen: Option<u64>, at: u64| {
            ledger.resting("roleplay", ForgeKind::Github, "me/repo", at, || {
                asked.set(asked.get() + 1);
                seen
            })
        };
        assert!(!resting(Some(NOW), NOW));
        assert_eq!(asked.get(), 0, "asked about a pair with no history");

        ledger.record(
            "roleplay",
            ForgeKind::Github,
            "me/repo",
            NOW,
            Outcome::Skipped,
        );
        assert!(resting(None, NOW + 60));
        assert!(resting(Some(NOW - HOUR), NOW + 60));
        assert!(resting(Some(NOW), NOW + 60));
        assert!(!resting(Some(NOW + 30), NOW + 60));
        assert_eq!(asked.get(), 4);

        // Past the rest nobody needs asking.
        assert!(!resting(Some(NOW - HOUR), NOW + HOUR));
        assert_eq!(asked.get(), 4);
    }

    /// A timed pair is due once its period has passed since its last turn
    /// started, whatever that turn came to, and from the start when it has
    /// never had one.
    #[test]
    fn a_timed_pair_is_due_a_period_after_its_last_turn() {
        let root = tempfile::tempdir().unwrap();
        let ledger = ledger(&root);
        let day = 24 * HOUR;
        let overdue = |at: u64, period: u64| {
            ledger.overdue("audit", ForgeKind::Github, "me/repo", at, period)
        };
        assert_eq!(overdue(NOW, day), Some(u64::MAX));

        for outcome in [Outcome::Completed, Outcome::Skipped, Outcome::Failed] {
            ledger.record("audit", ForgeKind::Github, "me/repo", NOW, outcome);
            assert_eq!(overdue(NOW, day), None, "{outcome:?}");
            assert_eq!(overdue(NOW + day - 1, day), None, "{outcome:?}");
            assert_eq!(overdue(NOW + day, day), Some(0), "{outcome:?}");
            assert_eq!(overdue(NOW + day + HOUR, day), Some(HOUR), "{outcome:?}");
            // The same turn is a week's as much as a day's.
            assert_eq!(overdue(NOW + day, 7 * day), None, "{outcome:?}");
        }
        // A clock that ran backward leaves the pair not due, not overdue.
        assert_eq!(overdue(NOW - HOUR, day), None);
        // Another pair has a clock of its own.
        let other = ledger.overdue("audit", ForgeKind::Github, "me/other", NOW, day);
        assert_eq!(other, Some(u64::MAX));
    }

    /// A ledger written before pairs were rested has no streaks in it, and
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
        assert!(!ledger.resting("bump", ForgeKind::Github, "me/repo", NOW, || None));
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
