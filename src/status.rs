//! Shared runtime state for the optional web UI. The main loop and turn
//! runner write into it; the web server only reads, and is woken on every
//! write so it can push updates instead of polling.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::sync::watch;
use tracing::debug;

use crate::settings::{MAX_WINDOW_HOURS, RateLimit};

/// A handle on the status plus its change signal. Cloning is cheap and every
/// clone shares both.
#[derive(Clone)]
pub struct Shared {
    status: Arc<Mutex<Status>>,
    /// Bumped on every update, which wakes each subscribed SSE stream. The
    /// revision number itself is never read — only the wakeup matters.
    changes: watch::Sender<u64>,
}

impl Shared {
    pub fn lock(&self) -> MutexGuard<'_, Status> {
        crate::sync::lock(&self.status)
    }

    /// A receiver whose `changed()` resolves on every later update.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }
}

#[derive(Serialize, Clone, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub input: u64,
    pub output: u64,
    pub reasoning: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl TokenUsage {
    pub fn add(&mut self, other: &TokenUsage) {
        self.input += other.input;
        self.output += other.output;
        self.reasoning += other.reasoning;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
    }

    /// Every token of every kind.
    pub fn total(&self) -> u64 {
        self.input + self.output + self.reasoning + self.cache_read + self.cache_write
    }
}

/// What rtk trimmed off the command output the agent read, as rtk recorded
/// it: `input` is the raw output and `output` what the agent got instead,
/// both in rtk's bytes/4 estimate, so the ratio between them is reliable
/// and the absolute figures approximate.
#[derive(Serialize, Clone, Default, PartialEq, Eq, Debug)]
pub struct Savings {
    pub commands: u64,
    pub input: u64,
    pub output: u64,
}

impl Savings {
    pub fn add(&mut self, other: &Savings) {
        self.commands += other.commands;
        self.input += other.input;
        self.output += other.output;
    }
}

/// How a finished turn went: what its record shows, and what the main loop
/// acts on — only a completed turn counts toward the rate limit.
#[derive(Serialize, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    Skipped,
    Failed,
    Timeout,
    /// Cut short from the web UI; the runner went straight to the next turn.
    Canceled,
}

#[derive(Serialize, Clone)]
pub struct TurnRecord {
    pub task: String,
    pub repo: String,
    pub forge: String,
    /// The turn's identifier, unique within the process: what the page asks
    /// for the turn's log by.
    pub id: u64,
    /// Epoch seconds.
    pub started: u64,
    pub duration_secs: u64,
    pub outcome: Outcome,
    /// None when opencode's session storage couldn't be read.
    pub tokens: Option<TokenUsage>,
    /// The PRs and issues the turn opened, which the page links to and
    /// colors by what has since become of them; empty for any turn that
    /// didn't complete.
    pub deliveries: Vec<crate::deliveries::Opened>,
    /// The turn's full log on disk, kept until the record ages out.
    #[serde(skip)]
    pub log_path: PathBuf,
}

/// How many finished turns are remembered. The list is the whole of the
/// runner's history — nothing survives a restart — but it is also carried in
/// full by every status event, rebuilt as DOM rows by every page that
/// receives one, and backed by one log file per record in the workspace, so
/// an unbounded one grows all three for as long as the process runs. This
/// runner takes a turn every twenty minutes or so and is meant to be left
/// alone for weeks, which is where that stops being theoretical: measured on
/// the Pi this runs on, 2000 records (about a month) serialize to 398 KB in
/// 845µs, pushed to each open page every two seconds.
///
/// Set where a few days of turns still fit, since that is as far back as the
/// list is any use: the page shows it as one scrolling column with no way to
/// search or filter it.
const HISTORY: usize = 200;

#[derive(Serialize, Clone, Default)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Activity {
    #[default]
    Starting,
    /// The settings aren't runnable yet; the web UI marks the fields that
    /// need filling in.
    Unconfigured {
        problems: Vec<crate::settings::Problem>,
    },
    /// `opencode --version` gave no answer, so there is no knowing which
    /// flags a turn would start it with; nothing in the settings fixes that,
    /// only the install does. `reason` is what went wrong asking.
    IncompleteInstall {
        reason: String,
    },
    /// Never stored: the running turns live in `Status::running`, and this is
    /// how the oldest of them is shown in `activity`, for a page that draws a
    /// single running turn — see `Status`'s serialization.
    Running(Running),
    Sleeping {
        until: u64,
    },
    /// Nothing in the pool is worth a turn: every enabled task has already
    /// answered for the state the repositories are in. Kept apart from
    /// `Sleeping`, which is the ordinary gap after a turn that did run — the
    /// two look identical on the page otherwise, and one of them means the
    /// runner has been doing nothing since it started.
    Idle {
        until: u64,
    },
    UsageLimit {
        until: u64,
    },
    /// The rate limit's window is full of completed tasks; the next turn may
    /// start at this epoch, when the oldest of them ages out.
    RateLimited {
        until: u64,
    },
    /// The clock is outside the configured daily window; the next automatic
    /// turn may start at this epoch, though forge activity starts one sooner.
    OffHours {
        until: u64,
    },
    /// Paused from the web UI (`Status::paused`): no turn starts, whoever
    /// asked for it, until the page resumes the runner.
    Paused,
}

/// One turn under way, as the page shows it and the web UI cancels it.
#[derive(Serialize, Clone)]
pub struct Running {
    pub task: String,
    pub repo: String,
    pub forge: String,
    #[serde(skip)]
    pub log_path: PathBuf,
    /// The web UI asked for the turn to be cancelled; the turn runner
    /// notices at its next wait hop and kills the agent's tree. It lives
    /// and dies with this entry, so it needs no reset.
    #[serde(skip)]
    pub cancel_requested: bool,
    /// The id the turn's record will carry once it is over.
    pub id: u64,
    pub started: u64,
    /// What the turn has spent so far, resampled while it runs; None until
    /// opencode has recorded its first message.
    pub tokens: Option<TokenUsage>,
    /// What rtk has trimmed for the turn so far; None while its history
    /// can't be read.
    pub rtk: Option<Savings>,
}

/// The rate limit's sliding window: when the recent completed tasks
/// finished, checked against "at most N in any W hours". A turn may start
/// while fewer than N completions fall inside the last W hours; once N do,
/// the next one waits for the oldest of them to age out. There is no burst
/// to bank and no refill rate: what the page shows is just what happened.
///
/// It lives in the shared status rather than in the main loop because the
/// loop sits inside a turn for hours at a time: a limit edited in the web UI
/// has to land there and then, not at the next turn boundary. Since the
/// window only ever reads the completion times against whatever limit is
/// current, an edit is nothing more than swapping the limit.
///
/// The default is no completions and no limit; a restart starts there, so
/// nothing that ran before it counts.
#[derive(Default)]
pub struct Window {
    /// Completion epochs, oldest first, kept as far back as the widest
    /// window a limit may span — recorded under no limit too, so a limit set
    /// later applies to what actually ran inside it.
    completions: VecDeque<u64>,
    /// The limit the completions are checked against; None means turns run
    /// back to back.
    limit: Option<RateLimit>,
}

/// The window as the page reads it: the limit, and the completions still
/// inside it — the newest `tasks` at most, since no older one can decide
/// anything. The page counts them against its own clock, so "used" and the
/// next slot tick down between server events.
#[derive(Serialize)]
struct WindowView<'a> {
    tasks: u32,
    hours: u32,
    completions: Vec<&'a u64>,
}

/// Serialized as the `allowance` the page reads: the window while a limit
/// applies, `null` while none does.
impl Serialize for Window {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.limit
            .map(|limit| WindowView {
                tasks: limit.tasks,
                hours: limit.hours,
                completions: self.deciding(limit, epoch_now()).collect(),
            })
            .serialize(serializer)
    }
}

impl Window {
    /// Check against `limit` from now on. Nothing is carried over or handed
    /// out: a raised limit or a narrowed window lets turns through as soon
    /// as the completions on record allow it, a lowered one holds them.
    pub fn set_limit(&mut self, limit: Option<RateLimit>) {
        self.limit = limit;
    }

    /// Note a task completed at `now`, and forget the ones too old for any
    /// window to reach.
    pub fn record(&mut self, now: u64) {
        self.completions.push_back(now);
        let horizon = u64::from(MAX_WINDOW_HOURS) * 3600;
        while let Some(&oldest) = self.completions.front() {
            if oldest + horizon > now {
                break;
            }
            self.completions.pop_front();
        }
    }

    /// The completions inside `limit`'s window at `now`, oldest first.
    fn inside(&self, limit: RateLimit, now: u64) -> impl Iterator<Item = &u64> {
        let window = limit.window_secs();
        self.completions.iter().filter(move |&&t| t + window > now)
    }

    /// The newest `tasks` completions inside the window, oldest first: the
    /// only ones that can decide when the next turn may start.
    fn deciding(&self, limit: RateLimit, now: u64) -> impl Iterator<Item = &u64> {
        let inside = self.inside(limit, now).count();
        self.inside(limit, now)
            .skip(inside.saturating_sub(limit.tasks as usize))
    }

    /// How many completions the window holds at `now`, against the limit;
    /// None while no limit applies.
    pub fn used(&self, now: u64) -> Option<(usize, RateLimit)> {
        self.limit
            .map(|limit| (self.inside(limit, now).count(), limit))
    }

    /// How many turns the limit lets run at once, before any of them has
    /// completed; None while no limit applies. With that many running, each
    /// may yet complete inside the window, so another may not start until
    /// one of them is over.
    pub fn slots(&self) -> Option<usize> {
        self.limit.map(|limit| limit.tasks as usize)
    }

    /// How long until a turn may start alongside the `running` ones, in
    /// whole seconds; None when one may start right now. Each running turn
    /// is counted as a completion still to come, so turns started in
    /// parallel can never add up to more than the limit promises. With the
    /// window full, that is when the completion that frees a place ages out
    /// — always at least a second off, since a completion still inside the
    /// window hasn't aged out yet. Only asked with fewer turns running than
    /// `slots`; with as many, no completion aging out makes room.
    pub fn hold(&self, now: u64, running: usize) -> Option<u64> {
        let limit = self.limit?;
        let free = (limit.tasks as usize).saturating_sub(running).max(1);
        let inside: Vec<_> = self.inside(limit, now).collect();
        (inside.len() >= free).then(|| inside[inside.len() - free] + limit.window_secs() - now)
    }
}

/// What the page's counters add up, across every turn including the ones
/// that have aged out of `Status::turns`. A cancelled turn counts in none of
/// them: the page shows completed, skipped, and failed, and a turn somebody
/// stopped by hand is none of those.
#[derive(Serialize, Clone, Default)]
pub struct Totals {
    pub completed: u64,
    pub skipped: u64,
    /// A turn that timed out counts as failed: the page has one tally for
    /// both.
    pub failed: u64,
    pub tokens: TokenUsage,
    pub rtk: Savings,
}

#[derive(Default)]
pub struct Status {
    /// What the runner is doing about starting turns: waiting out a gap, a
    /// hold, a blocker. Never `Activity::Running`; the turns under way are
    /// `running`.
    pub activity: Activity,
    /// Set from the web UI: the running turns are left to finish, and no
    /// turn starts after them — drawn, queued, or asked for from the forge —
    /// until it is cleared. Not persisted, so a restart always starts
    /// running.
    pub paused: bool,
    /// The turns under way, oldest first, each on a repository of its own.
    pub running: Vec<Running>,
    /// The rate limit's window, which the main loop records completions in
    /// and the web UI sets the limit of; serialized as what the page shows,
    /// or null when no limit is configured and turns run back to back.
    pub allowance: Window,
    pub totals: Totals,
    /// The last `HISTORY` turns to finish, newest first; the process owns no
    /// history across restarts, so this is the whole list the UI shows.
    /// `totals` counts every turn, including the ones that have aged out.
    ///
    /// Left out of the serialization (see `View`), because the list is two orders
    /// of magnitude bigger than everything else here put together and moves
    /// only when a turn finishes, where the rest of the status moves every
    /// few seconds while one runs. Both of its readers serialize it
    /// separately — the event stream as an event of its own, `/api/status`
    /// spliced back in — so neither pays for it on a status that didn't
    /// touch it. See `webui::turns_json`.
    pub turns: VecDeque<TurnRecord>,
    /// Tail of the last finished turn's log. Left out of the serialization:
    /// the page is sent it as a `log` event, and carrying up to 100 lines of
    /// it on every status event as well sent it again with each token sample.
    pub log_tail: String,
    /// When set, turns are held after one died on proxy auth: the epoch at
    /// which the main loop will try again even without a fresh login.
    pub oauth_gated_until: Option<u64>,
}

/// The status as the page reads it. `activity` is the oldest running turn
/// while any is under way, and what the runner is doing otherwise: the page
/// draws one running turn, and a runner with one under way is doing that
/// whatever its loop is waiting on in the meantime. Every running turn is
/// listed in `running` as well.
#[derive(Serialize)]
struct View<'a> {
    activity: std::borrow::Cow<'a, Activity>,
    paused: bool,
    running: &'a [Running],
    allowance: &'a Window,
    totals: &'a Totals,
    oauth_gated_until: Option<u64>,
}

impl Serialize for Status {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use std::borrow::Cow;
        View {
            activity: match self.running.first() {
                Some(oldest) => Cow::Owned(Activity::Running(oldest.clone())),
                None => Cow::Borrowed(&self.activity),
            },
            paused: self.paused,
            running: &self.running,
            allowance: &self.allowance,
            totals: &self.totals,
            oauth_gated_until: self.oauth_gated_until,
        }
        .serialize(serializer)
    }
}

impl Shared {
    /// A fresh status, with no subscribers yet.
    pub fn new() -> Shared {
        Shared {
            status: Arc::default(),
            changes: watch::channel(0).0,
        }
    }
}

impl Status {
    /// Lock and mutate, then wake the web UI, handing back whatever the
    /// mutation worked out — the rate limit's remaining hold, say, which the
    /// caller would otherwise have to take the lock a second time to read.
    /// The lock is released before the wakeup so a subscriber can read the
    /// new state immediately.
    pub fn update<T>(shared: &Shared, f: impl FnOnce(&mut Status) -> T) -> T {
        let value = f(&mut shared.lock());
        shared.changes.send_modify(|revision| *revision += 1);
        value
    }

    /// The running turn with this id, or the oldest one when `id` is None —
    /// the one a page that draws a single running turn is showing.
    pub fn running_mut(&mut self, id: Option<u64>) -> Option<&mut Running> {
        match id {
            Some(id) => self.running.iter_mut().find(|turn| turn.id == id),
            None => self.running.first_mut(),
        }
    }

    /// Add a finished turn to the list and the totals. What rtk saved it goes
    /// into the totals alone: the page shows savings as one running sum,
    /// never per turn.
    pub fn record_turn(&mut self, record: TurnRecord, rtk: Option<&Savings>) {
        match record.outcome {
            Outcome::Completed => self.totals.completed += 1,
            Outcome::Skipped => self.totals.skipped += 1,
            Outcome::Failed | Outcome::Timeout => self.totals.failed += 1,
            Outcome::Canceled => {}
        }
        if let Some(tokens) = &record.tokens {
            self.totals.tokens.add(tokens);
        }
        if let Some(rtk) = rtk {
            self.totals.rtk.add(rtk);
        }
        self.turns.push_front(record);
        // A record is the only way to reach a turn's log — the web UI asks
        // for one by the turn id this list is keyed on — so the file
        // behind an aged-out record is unreachable bytes from here on, and
        // goes with it. Already gone is the ordinary case for a log the
        // runner never got to write, so a failed unlink is not worth a line
        // at info.
        while self.turns.len() > HISTORY {
            let Some(aged) = self.turns.pop_back() else {
                break;
            };
            if let Err(err) = std::fs::remove_file(&aged.log_path) {
                debug!("failed to remove {}: {err}", aged.log_path.display());
            }
        }
    }
}

pub fn epoch_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(outcome: Outcome) -> TurnRecord {
        TurnRecord {
            task: "todo".into(),
            repo: "owner/repo".into(),
            forge: "gitea".into(),
            id: 1,
            started: 1,
            duration_secs: 2,
            outcome,
            tokens: Some(TokenUsage {
                input: 10,
                output: 5,
                ..Default::default()
            }),
            deliveries: Vec::new(),
            log_path: PathBuf::new(),
        }
    }

    #[test]
    fn record_turn_keeps_recent_turns_and_counts_them_all() {
        let shared = Shared::new();
        Status::update(&shared, |status| {
            for _ in 0..60 {
                status.record_turn(record(Outcome::Completed), None);
            }
            status.record_turn(record(Outcome::Failed), None);
            let saved = Savings {
                commands: 1,
                input: 100,
                output: 20,
            };
            status.record_turn(record(Outcome::Timeout), Some(&saved));
            status.record_turn(record(Outcome::Skipped), Some(&saved));
        });

        let status = shared.lock();
        assert_eq!(status.turns.len(), 63);
        assert_eq!(status.turns[0].outcome, Outcome::Skipped);
        assert_eq!(status.totals.completed, 60);
        assert_eq!(status.totals.skipped, 1);
        // The page has one tally for a turn that failed and one that ran out
        // of time.
        assert_eq!(status.totals.failed, 2);
        assert_eq!(status.totals.tokens.input, 63 * 10);
        assert_eq!(
            status.totals.rtk,
            Savings {
                commands: 2,
                input: 200,
                output: 40,
            }
        );
    }

    /// The history is bounded, and the log files behind it with it: every
    /// status event carries the whole list and every page rebuilds it, so a
    /// runner left alone for weeks must not grow either without end. The
    /// totals still count the turns that aged out, since they are what the
    /// page's tallies are read from.
    #[test]
    fn an_aged_out_turn_takes_its_log_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let shared = Shared::new();
        let log = |started: u64| dir.path().join(format!("{started}.log"));
        let turns = HISTORY as u64 + 10;
        Status::update(&shared, |status| {
            for started in 0..turns {
                std::fs::write(log(started), b"agent output").unwrap();
                let mut record = record(Outcome::Completed);
                record.started = started;
                record.log_path = log(started);
                status.record_turn(record, None);
            }
        });

        let status = shared.lock();
        assert_eq!(status.turns.len(), HISTORY);
        assert_eq!(status.totals.completed, turns);
        assert_eq!(status.totals.tokens.input, turns * 10);
        // Newest first, and the oldest ten are gone from both the list and
        // the disk.
        assert_eq!(status.turns.front().unwrap().started, turns - 1);
        assert_eq!(status.turns.back().unwrap().started, turns - HISTORY as u64);
        for started in 0..turns {
            let kept = started >= turns - HISTORY as u64;
            assert_eq!(log(started).exists(), kept, "{started}");
        }
    }

    /// A record whose log the runner never wrote — a turn that failed before
    /// the file existed, or one removed under the process — ages out like any
    /// other rather than wedging the pruning.
    #[test]
    fn a_missing_log_does_not_stop_a_turn_aging_out() {
        let shared = Shared::new();
        Status::update(&shared, |status| {
            for _ in 0..HISTORY + 5 {
                status.record_turn(record(Outcome::Failed), None);
            }
        });
        assert_eq!(shared.lock().turns.len(), HISTORY);
    }

    const HOUR: u64 = 3600;

    fn limited(tasks: u32, hours: u32) -> Window {
        let mut window = Window::default();
        window.set_limit(Some(RateLimit { tasks, hours }));
        window
    }

    fn used(window: &Window, now: u64) -> usize {
        window.used(now).expect("a limited window counts").0
    }

    #[test]
    fn a_full_window_holds_until_its_oldest_completion_ages_out() {
        // Two an hour: two turns may go back to back, and the third waits
        // for the first of them to be an hour old — not half an hour, the
        // way a refilling bucket would have let it.
        let mut window = limited(2, 1);
        assert_eq!(window.hold(0, 0), None);
        window.record(0);
        assert_eq!(window.hold(0, 0), None);
        window.record(600);
        assert_eq!(used(&window, 600), 2);
        assert_eq!(window.hold(600, 0), Some(HOUR - 600));
        assert_eq!(window.hold(1800, 0), Some(HOUR - 1800));
        // The first ages out at the hour, and the second ten minutes later.
        assert_eq!(window.hold(HOUR, 0), None);
        assert_eq!(used(&window, HOUR), 1);
        window.record(HOUR);
        assert_eq!(window.hold(HOUR, 0), Some(600));
        assert_eq!(window.hold(HOUR + 600, 0), None);
    }

    #[test]
    fn a_wide_window_spaces_out_a_slow_rate() {
        // One every two hours, which used to be written as half an hour's
        // worth of a turn.
        let mut window = limited(1, 2);
        window.record(100);
        assert_eq!(window.hold(100, 0), Some(2 * HOUR));
        assert_eq!(window.hold(HOUR + 100, 0), Some(HOUR));
        assert_eq!(window.hold(2 * HOUR + 100, 0), None);
    }

    #[test]
    fn an_edited_limit_applies_to_the_completions_on_record() {
        let mut window = limited(1, 1);
        window.record(0);
        assert_eq!(window.hold(60, 0), Some(HOUR - 60));
        // Raised: the second slot is free at once.
        window.set_limit(Some(RateLimit { tasks: 2, hours: 1 }));
        assert_eq!(window.hold(60, 0), None);
        // Widened: the completion now holds for three hours, not one.
        window.set_limit(Some(RateLimit { tasks: 1, hours: 3 }));
        assert_eq!(window.hold(60, 0), Some(3 * HOUR - 60));
        // Lifted: no hold at all, and no figures to show.
        window.set_limit(None);
        assert_eq!(window.hold(60, 0), None);
        assert!(window.used(60).is_none());
    }

    /// Completions are recorded under no limit too, so a limit set after an
    /// unlimited stretch holds for what actually ran inside its window.
    #[test]
    fn completions_without_a_limit_still_count_once_one_is_set() {
        let mut window = Window::default();
        for at in [0, 60, 120] {
            window.record(at);
        }
        window.set_limit(Some(RateLimit { tasks: 2, hours: 1 }));
        assert_eq!(used(&window, 120), 3);
        // The newest two decide: the next slot opens when the one at 60 is
        // an hour old.
        assert_eq!(window.hold(120, 0), Some(HOUR + 60 - 120));
    }

    /// Turns running in parallel count as completions still to come: three a
    /// day with two running leaves room for one more start, not three, so
    /// the turns under way can never add up to more than the limit allows.
    #[test]
    fn running_turns_count_against_the_window() {
        let mut window = limited(3, 1);
        assert_eq!(window.slots(), Some(3));
        assert_eq!(window.hold(0, 2), None);
        window.record(0);
        // One completed and two running: the window is spoken for until the
        // completion ages out.
        assert_eq!(window.hold(600, 2), Some(HOUR - 600));
        // With one running, the completion leaves a place free.
        assert_eq!(window.hold(600, 1), None);
        window.record(900);
        // Two completed, one running: the older completion frees the place.
        assert_eq!(window.hold(1200, 1), Some(HOUR - 1200));
        assert_eq!(Window::default().slots(), None);
    }

    /// The page draws one running turn, read off `activity`: while any is
    /// under way that is the oldest, whatever the loop is waiting on, and
    /// every one of them is listed under `running`.
    #[test]
    fn the_oldest_running_turn_is_the_activity_shown() {
        let running = |id: u64, repo: &str| Running {
            task: "todo".into(),
            repo: repo.into(),
            forge: "gitea".into(),
            log_path: PathBuf::new(),
            cancel_requested: false,
            id,
            started: id,
            tokens: None,
            rtk: None,
        };
        let mut status = Status {
            activity: Activity::Sleeping { until: 5 },
            ..Status::default()
        };
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["activity"]["state"], "sleeping");
        assert_eq!(value["running"], serde_json::json!([]));

        status.running = vec![running(1, "o/a"), running(2, "o/b")];
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["activity"]["state"], "running");
        assert_eq!(value["activity"]["id"], 1);
        assert_eq!(value["activity"]["repo"], "o/a");
        assert_eq!(value["running"][1]["repo"], "o/b");
        assert_eq!(value["paused"], false);
        // A pause is the runner's: it rides beside the turns still running
        // rather than replacing them as what the page shows.
        status.paused = true;
        status.activity = Activity::Paused;
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["paused"], true);
        assert_eq!(value["activity"]["state"], "running");
        status.running.clear();
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["activity"]["state"], "paused");
        status.running = vec![running(1, "o/a"), running(2, "o/b")];
        assert_eq!(status.running_mut(Some(2)).unwrap().repo, "o/b");
        assert_eq!(status.running_mut(None).unwrap().id, 1);
        assert!(status.running_mut(Some(3)).is_none());
    }

    /// Nothing older than the widest window is kept, so a runner left
    /// alone for weeks doesn't grow the list without end.
    #[test]
    fn completions_older_than_any_window_are_forgotten() {
        let mut window = Window::default();
        let horizon = u64::from(MAX_WINDOW_HOURS) * HOUR;
        for at in 0..100 {
            window.record(at * HOUR);
        }
        assert_eq!(window.completions.len(), MAX_WINDOW_HOURS as usize);
        assert!(window.completions.iter().all(|&t| t + horizon > 99 * HOUR));
    }

    /// The page reads the window under the name the bucket used to carry:
    /// the limit and the completions that decide it while one applies, null
    /// while none does.
    #[test]
    fn the_window_serializes_as_the_pages_allowance() {
        let shared = Shared::new();
        let idle = serde_json::to_value(&*shared.lock()).unwrap();
        assert!(idle["allowance"].is_null());

        let now = epoch_now();
        Status::update(&shared, |s| {
            // Out of the window, then three inside it: only the newest two
            // can decide anything at two an hour.
            for at in [now - 2 * HOUR, now - 300, now - 200, now - 100] {
                s.allowance.record(at);
            }
            s.allowance
                .set_limit(Some(RateLimit { tasks: 2, hours: 1 }));
        });
        let limited = serde_json::to_value(&*shared.lock()).unwrap();
        assert_eq!(limited["allowance"]["tasks"], 2);
        assert_eq!(limited["allowance"]["hours"], 1);
        assert_eq!(
            limited["allowance"]["completions"],
            serde_json::json!([now - 200, now - 100])
        );
    }
}
