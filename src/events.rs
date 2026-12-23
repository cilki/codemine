//! Forge activity watching: a background thread polls the configured
//! forge's account-wide feed and queues repositories with fresh activity —
//! a comment, a review request, an assignment — which wakes the chooser:
//! immediately when the runner is between turns (the sleep cuts itself
//! short), or for the very next turn when one is already running. Off hours
//! it is the only thing that does.
//!
//! Polling rather than webhooks on purpose: webhooks would need the runner
//! to be reachable from the forge and a hook registered on every
//! repository, while the feed is readable with the token the runner
//! already holds. The queue only says that something happened; which task
//! answers it is the chooser's to say, from the same feed read afresh (see
//! `probe`).
//!
//! A thread that only reports a PR or an issue as merged or closed has
//! nothing to answer. Where the feed says so it is marked read as it is
//! read, before it can queue a repository or be shown to the chooser; see
//! [`drop_settled`].
//!
//! With forge commands on, the same feed is also read for comments that ask
//! the bot for a task by name; see `commands`.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::Result;
use reqwest::Method;
use tracing::{info, warn};

use crate::chooser::Chosen;
use crate::config::{Forge, ForgeKind};
use crate::precheck::{forge_call, forge_json};
use crate::settings::SharedSettings;

/// How often the forge's feed is polled. GitHub asks notification pollers
/// for at most one request a minute, and the others are in no hurry either.
const POLL_INTERVAL: Duration = Duration::from_secs(60);

/// Work queued for the next pass: repositories with fresh forge activity,
/// which wake the chooser, the (task, repository) pairs the user asked to run
/// now, and the turns the chooser picked. The watcher and the web UI push,
/// the turn runner pops, and the between-turn sleep checks `is_empty` so
/// either of the first two ends it early. Each entry
/// names its forge: the settings can switch forge between the push and the
/// pop, and a repository queued under the old one must not be drawn on the
/// new one just because the name is the same.
pub struct Pending {
    inner: Mutex<Queues>,
}

#[derive(Default)]
struct Queues {
    activity: VecDeque<(ForgeKind, String)>,
    requested: VecDeque<Request>,
    picked: Picked,
    /// When the user last took a pair off the chooser's queue, by forge,
    /// task and repository: the chooser is told, so it doesn't queue the
    /// pair straight back.
    removed: BTreeMap<(ForgeKind, String, String), u64>,
}

/// The turns the chooser queued, in the order they run.
#[derive(Default)]
struct Picked {
    /// The forge they were picked on: under another one they are nobody's.
    kind: ForgeKind,
    /// Whether they were picked off hours, for someone waiting, and so run
    /// outside the schedule's window too.
    off_hours: bool,
    turns: VecDeque<Chosen>,
}

/// A turn the user asked for by name: this task on this repository, next.
/// The task is the slug of one the runner defines, which whoever queues the
/// request has looked up; the pool is fixed once read, so it stays defined.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Request {
    #[serde(rename = "forge")]
    pub kind: ForgeKind,
    pub repo: String,
    pub task: &'static str,
    /// What the user wants the turn to look at, when the request came from a
    /// comment on the forge rather than from the web UI. Part of the
    /// request's identity, so two different asks for the same pair both run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus: Option<Focus>,
}

/// The comment a forge command came from: who wrote it, where, and what it
/// asked the turn to look at.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Focus {
    pub author: String,
    pub url: String,
    pub text: String,
}

pub type SharedPending = Arc<Pending>;

impl Pending {
    pub fn new() -> SharedPending {
        Arc::new(Pending {
            inner: Mutex::new(Queues::default()),
        })
    }

    /// Queue a repository, once: a second comment on a repository already
    /// waiting changes nothing.
    pub fn push(&self, kind: ForgeKind, repo: String) {
        let queue = &mut self.lock().activity;
        if !queue.iter().any(|(k, r)| *k == kind && *r == repo) {
            queue.push_back((kind, repo));
        }
    }

    pub fn pop(&self) -> Option<(ForgeKind, String)> {
        self.lock().activity.pop_front()
    }

    /// The repositories with fresh activity still waiting, oldest first, for
    /// the page.
    pub fn activity(&self) -> Vec<(ForgeKind, String)> {
        self.lock().activity.iter().cloned().collect()
    }

    /// Queue a run-now request, once: asking twice for the same pair while
    /// it waits changes nothing.
    pub fn request(&self, request: Request) {
        let queue = &mut self.lock().requested;
        if !queue.contains(&request) {
            queue.push_back(request);
        }
    }

    pub fn pop_request(&self) -> Option<Request> {
        self.lock().requested.pop_front()
    }

    /// Hand back a request that was popped but not run, to the front of the
    /// queue it came off, so it is still the next one taken.
    pub fn return_request(&self, request: Request) {
        let queue = &mut self.lock().requested;
        if !queue.contains(&request) {
            queue.push_front(request);
        }
    }

    /// The run-now requests still waiting, oldest first, for the page.
    pub fn requests(&self) -> Vec<Request> {
        self.lock().requested.iter().cloned().collect()
    }

    /// Take a run-now request off the queue before it gets its turn, as the
    /// page's cancel asks. Whether it was still waiting: one the runner has
    /// already taken is a running turn by now, with a cancel of its own.
    pub fn cancel_request(
        &self,
        kind: ForgeKind,
        repo: &str,
        task: &str,
        focus: Option<&Focus>,
    ) -> bool {
        let queue = &mut self.lock().requested;
        let waiting = queue.iter().position(|request| {
            request.kind == kind
                && request.repo == repo
                && request.task == task
                && request.focus.as_ref() == focus
        });
        waiting.is_some_and(|at| queue.remove(at).is_some())
    }

    /// Take a repository with fresh activity off the queue, likewise.
    pub fn cancel_activity(&self, kind: ForgeKind, repo: &str) -> bool {
        let queue = &mut self.lock().activity;
        let waiting = queue.iter().position(|(k, r)| *k == kind && r == repo);
        waiting.is_some_and(|at| queue.remove(at).is_some())
    }

    /// Replace the chooser's queue with `turns`, the answer to an ask made at
    /// `asked`. A pair the user took off the queue since then stays off.
    pub fn set_picked(&self, kind: ForgeKind, off_hours: bool, turns: Vec<Chosen>, asked: u64) {
        let queues = &mut *self.lock();
        let removed = &queues.removed;
        let kept = turns.into_iter().filter(|turn| {
            let pair = (kind, turn.task.clone(), turn.repo.clone());
            removed.get(&pair).is_none_or(|at| *at < asked)
        });
        queues.picked = Picked {
            kind,
            off_hours,
            turns: kept.collect(),
        };
    }

    pub fn pop_picked(&self, kind: ForgeKind) -> Option<Chosen> {
        let picked = &mut self.lock().picked;
        match picked.kind == kind {
            true => picked.turns.pop_front(),
            false => None,
        }
    }

    /// Hand back a pick that was popped but not run, to the front of the
    /// chooser's queue.
    pub fn return_picked(&self, chosen: Chosen) {
        self.lock().picked.turns.push_front(chosen);
    }

    /// The turns the chooser queued on the forge, next first.
    pub fn picked(&self, kind: ForgeKind) -> Vec<Chosen> {
        let picked = &self.lock().picked;
        match picked.kind == kind {
            true => picked.turns.iter().cloned().collect(),
            false => Vec::new(),
        }
    }

    /// The chooser's queue with the forge it was made on, for the page.
    pub fn all_picked(&self) -> (ForgeKind, Vec<Chosen>) {
        let picked = &self.lock().picked;
        (picked.kind, picked.turns.iter().cloned().collect())
    }

    /// Whether the chooser's queue holds turns it picked off hours, which
    /// the schedule's window doesn't hold back.
    pub fn picked_off_hours(&self, kind: ForgeKind) -> bool {
        let picked = &self.lock().picked;
        picked.kind == kind && picked.off_hours && !picked.turns.is_empty()
    }

    /// Take a pair off the chooser's queue, as the page's cancel asks, and
    /// remember that the user did. Whether it was still waiting.
    pub fn cancel_picked(&self, kind: ForgeKind, repo: &str, task: &str, now: u64) -> bool {
        let queues = &mut *self.lock();
        if queues.picked.kind != kind {
            return false;
        }
        let turns = &mut queues.picked.turns;
        let waiting = turns
            .iter()
            .position(|turn| turn.repo == repo && turn.task == task);
        let Some(at) = waiting else {
            return false;
        };
        turns.remove(at);
        let pair = (kind, task.to_owned(), repo.to_owned());
        queues.removed.insert(pair, now);
        true
    }

    /// When the user last took the pair off the chooser's queue.
    pub fn removed(&self, kind: ForgeKind, repo: &str, task: &str) -> Option<u64> {
        let pair = (kind, task.to_owned(), repo.to_owned());
        self.lock().removed.get(&pair).copied()
    }

    /// Whether nothing waits that should cut a sleep short. The chooser's
    /// queue doesn't: its turns keep the ordinary gap between them.
    pub fn is_empty(&self) -> bool {
        let queues = self.lock();
        queues.activity.is_empty() && queues.requested.is_empty()
    }

    fn lock(&self) -> MutexGuard<'_, Queues> {
        crate::sync::lock(&self.inner)
    }
}

/// Start the watcher thread. It reads the settings fresh every poll, so the
/// forge comes and goes with them; a forge that stops being configured
/// simply stops being polled.
pub fn spawn(store: SharedSettings, pending: SharedPending) -> Result<()> {
    std::thread::Builder::new()
        .name("events".into())
        .spawn(move || watch(store, pending))?;
    Ok(())
}

fn watch(store: SharedSettings, pending: SharedPending) -> ! {
    // What the previous poll saw, so only movement queues work; and whether
    // the poll is currently failing, so a persistent failure logs once
    // instead of every minute.
    let mut seen: BTreeMap<(ForgeKind, String), String> = BTreeMap::new();
    // The same, per notification thread, for forge commands.
    let mut thread_stamps: BTreeMap<String, String> = BTreeMap::new();
    let mut failing = false;
    loop {
        std::thread::sleep(POLL_INTERVAL);
        let (settings, _) = store.snapshot();
        let Some(mut forge) = settings.runtime_forge() else {
            continue;
        };
        // Activity only ever wakes the chooser to pick a turn on one of the
        // enabled repositories; with no task on for any of them there is
        // nothing for it to pick.
        let queue_activity = forge.repos.values().any(|tasks| !tasks.is_empty());
        if !queue_activity && !settings.forge_commands {
            continue;
        }
        let kind = forge.kind;
        // The login is what a command has to mention, and what tells the
        // bot's own comments apart.
        let polled = crate::identity::resolve(&mut forge).and_then(|()| feed(&forge));
        let mut feed = match polled {
            Ok(feed) => {
                if std::mem::replace(&mut failing, false) {
                    info!("polling {} activity works again", kind.name());
                }
                feed
            }
            Err(err) => {
                if !std::mem::replace(&mut failing, true) {
                    warn!("failed to poll {} activity: {err:#}", kind.name());
                }
                // Keep the last poll, so old notifications don't read as
                // fresh when the forge comes back.
                continue;
            }
        };
        // Commands first: a thread that carried one is cleared and taken off
        // the feed, so it doesn't also queue its repository for feedback.
        if settings.forge_commands {
            crate::commands::take(&forge, &mut feed, &mut thread_stamps, &pending);
        }
        if !queue_activity {
            continue;
        }
        // Before anything is queued off it: a merge with nothing said is
        // not activity to wake up for.
        drop_settled(&forge, &mut feed);
        // Each repository by its newest stamp. The stamps are RFC 3339
        // strings from one server and only ever compared to each other, so
        // string order is time order; they are never parsed.
        let current: BTreeMap<(ForgeKind, String), String> = threads(kind, &feed)
            .into_iter()
            .filter(|(repo, _)| forge.repos.contains_key(repo))
            .filter_map(|(repo, threads)| {
                let newest = threads.into_iter().map(|thread| thread.stamp).max()?;
                Some(((kind, repo), newest))
            })
            .collect();
        for (kind, repo) in fresh(&seen, &current) {
            info!(
                "activity on {} {repo}; waking the chooser for it",
                kind.name()
            );
            pending.push(kind, repo);
        }
        seen = current;
    }
}

/// The feed entries that are news since the last poll: repositories (or, for
/// `commands`, threads) not seen before, and seen ones whose newest stamp
/// moved forward. A stamp moving backward is a notification being read or
/// cleared, not news.
pub fn fresh<K: Ord + Clone>(seen: &BTreeMap<K, String>, current: &BTreeMap<K, String>) -> Vec<K> {
    current
        .iter()
        .filter(|(key, stamp)| seen.get(*key).is_none_or(|old| old < *stamp))
        .map(|(key, _)| key.clone())
        .collect()
}

/// What an unread thread is about: the chooser is shown the threads about
/// PRs and issues, and nothing else the feed carries.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Subject {
    Pr,
    Issue,
    /// A commit, a release, the repository itself: nothing a turn answers.
    Other,
}

/// One unread thread on the forge's feed.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Thread {
    pub id: String,
    /// When the thread last moved. A new comment moves it, which is what
    /// makes a thread already answered for news again.
    pub stamp: String,
    pub subject: Subject,
    /// The number of the PR or issue it is about, where the feed says.
    pub number: Option<u64>,
    /// Its title, where the feed says.
    pub title: String,
}

/// The unread threads on the forge, by repository. One request — every feed
/// is account-scoped — over notification threads on Gitea and GitHub, todos
/// on GitLab (which fire on mentions and assignments rather than every
/// comment; that is all GitLab offers across projects).
///
/// The single reading of "this repository has feedback waiting" in the
/// runner: the watcher polls the same feed for repositories to queue, and
/// `probe::Probe` shows it to the chooser.
pub fn unread(forge: &Forge) -> Result<BTreeMap<String, Vec<Thread>>> {
    let mut feed = feed(forge)?;
    drop_settled(forge, &mut feed);
    Ok(threads(forge.kind, &feed))
}

/// Mark read every unread thread about a PR or an issue on the repository,
/// and say how many there were: what cancelling its queued notification
/// from the page comes to, since the threads are what would give the
/// repository a turn again at the next pass. A review request is not
/// withdrawn by this — the forge still lists the bot as a reviewer.
pub fn dismiss(forge: &Forge, repo: &str) -> Result<usize> {
    let unread = unread(forge)?;
    let threads: Vec<&Thread> = unread
        .get(repo)
        .into_iter()
        .flatten()
        .filter(|thread| thread.subject != Subject::Other)
        .collect();
    for thread in &threads {
        mark_read(forge, repo, &thread.id);
    }
    Ok(threads.len())
}

/// Take off `feed` the entries with nothing to answer, marking each read so
/// it is gone from the forge's feed too: a thread that only reports its PR
/// or issue as merged or closed, on an enabled repository, where the
/// chooser would otherwise have been shown it as something waiting. Merging one of the
/// bot's PRs is the commonest thing that happens to it, and each one used to
/// cost a `respond` turn that read its notes, listed the open PRs, and
/// skipped.
///
/// Threads nothing here answers for are left exactly as they are, read or
/// unread: the account's feed is not the runner's to tidy beyond the threads
/// it would have spent a turn on.
fn drop_settled(forge: &Forge, feed: &mut serde_json::Value) {
    let Some(entries) = feed.as_array_mut() else {
        return;
    };
    entries.retain(|entry| {
        let (Some(repo), Some(id)) = (repo_of(forge.kind, entry), thread_id(entry)) else {
            return true;
        };
        if !answered(forge, repo, subject(forge.kind, entry)) || !settled(forge, repo, entry) {
            return true;
        }
        info!(
            "nothing to answer on {repo}'s {} \"{}\"; marking its notification read",
            entry["subject"]["state"].as_str().unwrap_or_default(),
            entry["subject"]["title"].as_str().unwrap_or_default()
        );
        mark_read(forge, repo, &id);
        false
    });
}

/// Whether a thread about `subject` on the repository is one the chooser
/// would be shown: one about a PR or an issue, on a repository with a task
/// on.
fn answered(forge: &Forge, repo: &str, subject: Subject) -> bool {
    subject != Subject::Other && forge.repos.get(repo).is_some_and(|tasks| !tasks.is_empty())
}

/// What a feed entry says about its PR or issue being over.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Closing {
    /// Still open, or the feed doesn't say: only Gitea's names the state of
    /// what a thread is about. A thread like any other.
    No,
    /// Merged or closed, with no comment on it.
    Silent,
    /// Merged or closed, and this comment is the newest on it.
    After(u64),
}

fn closing(entry: &serde_json::Value) -> Closing {
    let subject = &entry["subject"];
    if !matches!(subject["state"].as_str(), Some("closed" | "merged")) {
        return Closing::No;
    }
    match subject["latest_comment_url"].as_str().unwrap_or_default() {
        "" => Closing::Silent,
        // Something other than an issue comment is something to read.
        url => crate::commands::comment_id(url).map_or(Closing::No, Closing::After),
    }
}

/// Whether a thread has nothing left to answer: its PR or issue is merged or
/// closed, and nobody but the bot had the last word on it. A comment made
/// while closing — "merged, but please follow up on X" — is someone else's
/// last word, and keeps the thread. Costs one request for a thread with
/// comments, none otherwise; a comment that can't be read keeps the thread
/// too.
fn settled(forge: &Forge, repo: &str, entry: &serde_json::Value) -> bool {
    match closing(entry) {
        Closing::No => false,
        Closing::Silent => true,
        Closing::After(id) => {
            let path = format!("repos/{repo}/issues/comments/{id}");
            forge_json(forge, &path, &path, "").is_ok_and(|comment| {
                comment["user"]["login"]
                    .as_str()
                    .is_some_and(|author| author.eq_ignore_ascii_case(&forge.login))
            })
        }
    }
}

/// Mark read the threads a turn was shown, now that it has answered for
/// them, so they don't give the next turn the same work. A thread that moved
/// while the turn ran is left unread: the comment that moved it arrived too
/// late for the turn to have seen, and is the next turn's. Best-effort: a
/// thread that stays unread costs at most one more turn.
pub fn mark_shown_read(forge: &Forge, repo: &str, shown: &[Thread]) {
    if shown.is_empty() {
        return;
    }
    let unread = match unread(forge) {
        Ok(unread) => unread,
        Err(err) => {
            warn!("failed to re-read the feed, so leaving {repo}'s threads unread: {err:#}");
            return;
        }
    };
    let current = unread.get(repo).map(Vec::as_slice).unwrap_or_default();
    for thread in unmoved(shown, current) {
        mark_read(forge, repo, &thread.id);
    }
}

/// The threads of `shown` that are still unread at the stamp they were shown
/// at.
fn unmoved<'a>(shown: &'a [Thread], current: &[Thread]) -> Vec<&'a Thread> {
    shown
        .iter()
        .filter(|thread| current.contains(thread))
        .collect()
}

/// Mark one notification thread (GitLab: todo) read. Best-effort: a failure
/// is logged and nothing else.
pub fn mark_read(forge: &Forge, repo: &str, thread: &str) {
    let threads = format!("notifications/threads/{thread}");
    if let Err(err) = match forge.kind {
        ForgeKind::Gitlab => {
            let todo = format!("todos/{thread}/mark_as_done");
            forge_call(forge, Method::POST, "", "", &todo, &[])
        }
        _ => forge_call(forge, Method::PATCH, &threads, &threads, "", &[]),
    } {
        warn!("failed to mark a notification read on {repo}: {err:#}");
    }
}

/// The forge's unread feed as it answers it: notification threads on Gitea
/// and GitHub, pending todos on GitLab.
fn feed(forge: &Forge) -> Result<serde_json::Value> {
    crate::precheck::forge_json(forge, "notifications", "notifications", "todos")
}

/// Sort a feed's entries into unread threads by repository. An entry that
/// names no repository or no thread is nobody's.
fn threads(kind: ForgeKind, feed: &serde_json::Value) -> BTreeMap<String, Vec<Thread>> {
    let mut repos: BTreeMap<String, Vec<Thread>> = BTreeMap::new();
    for item in feed.as_array().map(Vec::as_slice).unwrap_or_default() {
        let (Some(repo), Some(id)) = (repo_of(kind, item), thread_id(item)) else {
            continue;
        };
        let (number, title) = about(kind, item);
        repos.entry(repo.to_owned()).or_default().push(Thread {
            id,
            stamp: stamp(kind, item).to_owned(),
            subject: subject(kind, item),
            number,
            title: title.to_owned(),
        });
    }
    repos
}

/// What a feed entry is about, under its forge's spelling: `subject.type`
/// is `Pull` on Gitea and `PullRequest` on GitHub, and a GitLab todo names
/// its `target_type`.
fn subject(kind: ForgeKind, entry: &serde_json::Value) -> Subject {
    let name = match kind {
        ForgeKind::Gitlab => &entry["target_type"],
        _ => &entry["subject"]["type"],
    };
    match name.as_str() {
        Some("Pull" | "PullRequest" | "MergeRequest") => Subject::Pr,
        Some("Issue") => Subject::Issue,
        _ => Subject::Other,
    }
}

/// The number and title of what a feed entry is about, under its forge's
/// spelling: a GitLab todo names its `target`, and the others' `subject`
/// carries its API URL, which ends in the number.
fn about(kind: ForgeKind, entry: &serde_json::Value) -> (Option<u64>, &str) {
    match kind {
        ForgeKind::Gitlab => (
            entry["target"]["iid"].as_u64(),
            entry["target"]["title"].as_str().unwrap_or_default(),
        ),
        _ => {
            let subject = &entry["subject"];
            let number = subject["url"]
                .as_str()
                .and_then(|url| url.rsplit('/').next())
                .and_then(|last| last.parse().ok());
            (number, subject["title"].as_str().unwrap_or_default())
        }
    }
}

/// A feed entry's thread id: a number on Gitea and GitLab, a string on
/// GitHub.
pub fn thread_id(entry: &serde_json::Value) -> Option<String> {
    let id = &entry["id"];
    id.as_u64()
        .map(|id| id.to_string())
        .or_else(|| id.as_str().map(str::to_owned))
}

/// A feed entry's repository, under its forge's spelling.
pub fn repo_of(kind: ForgeKind, entry: &serde_json::Value) -> Option<&str> {
    match kind {
        ForgeKind::Gitlab => entry["project"]["path_with_namespace"].as_str(),
        _ => entry["repository"]["full_name"].as_str(),
    }
}

/// A feed entry's stamp, under its forge's spelling.
pub fn stamp(kind: ForgeKind, entry: &serde_json::Value) -> &str {
    let key = match kind {
        ForgeKind::Gitlab => "created_at",
        _ => "updated_at",
    };
    entry[key].as_str().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pending_dedups_and_pops_in_order() {
        let pending = Pending::new();
        assert!(pending.is_empty());
        pending.push(ForgeKind::Github, "me/a".into());
        pending.push(ForgeKind::Gitea, "me/a".into());
        pending.push(ForgeKind::Github, "me/a".into());
        assert!(!pending.is_empty());
        assert_eq!(
            pending.activity(),
            [
                (ForgeKind::Github, "me/a".to_owned()),
                (ForgeKind::Gitea, "me/a".to_owned())
            ]
        );
        assert_eq!(pending.pop(), Some((ForgeKind::Github, "me/a".into())));
        assert_eq!(pending.pop(), Some((ForgeKind::Gitea, "me/a".into())));
        assert_eq!(pending.pop(), None);
    }

    /// Requests queue apart from activity, deduplicated per pair, and wake
    /// the sleep the same way.
    #[test]
    fn requests_dedup_and_count_as_pending() {
        let pending = Pending::new();
        let request = |task: &'static str| Request {
            kind: ForgeKind::Github,
            repo: "me/a".into(),
            task,
            focus: None,
        };
        pending.request(request("docs"));
        pending.request(request("docs"));
        pending.request(request("bump"));
        assert!(!pending.is_empty());
        assert_eq!(pending.pop(), None);
        assert_eq!(pending.requests(), [request("docs"), request("bump")]);
        assert_eq!(pending.pop_request(), Some(request("docs")));
        // A popped request that didn't get its turn goes back to the front.
        pending.return_request(request("docs"));
        assert_eq!(pending.requests(), [request("docs"), request("bump")]);
        assert_eq!(pending.pop_request(), Some(request("docs")));
        assert_eq!(pending.pop_request(), Some(request("bump")));
        assert!(pending.is_empty());

        // Two different comments asking for the same pair both run.
        let asked = |url: &str| Request {
            focus: Some(Focus {
                author: "me".into(),
                url: url.into(),
                text: String::new(),
            }),
            ..request("docs")
        };
        pending.request(asked("#1"));
        pending.request(asked("#2"));
        pending.request(asked("#1"));
        assert_eq!(pending.requests(), [asked("#1"), asked("#2")]);
    }

    /// A waiting turn is taken off its queue by what the page shows of it,
    /// and only that one: the same pair asked for by another comment stays,
    /// and one the runner already took is not there to cancel.
    #[test]
    fn a_waiting_turn_can_be_cancelled() {
        let pending = Pending::new();
        let asked = |url: &str| Focus {
            author: "me".into(),
            url: url.into(),
            text: String::new(),
        };
        let request = |task: &'static str, focus: Option<Focus>| Request {
            kind: ForgeKind::Github,
            repo: "me/a".into(),
            task,
            focus,
        };
        pending.request(request("docs", None));
        pending.request(request("docs", Some(asked("#1"))));
        pending.request(request("bump", None));
        assert!(!pending.cancel_request(ForgeKind::Gitea, "me/a", "docs", None));
        assert!(!pending.cancel_request(ForgeKind::Github, "me/b", "docs", None));
        assert!(!pending.cancel_request(ForgeKind::Github, "me/a", "docs", Some(&asked("#2"))));
        assert!(pending.cancel_request(ForgeKind::Github, "me/a", "docs", None));
        assert!(!pending.cancel_request(ForgeKind::Github, "me/a", "docs", None));
        assert_eq!(
            pending.requests(),
            [request("docs", Some(asked("#1"))), request("bump", None)]
        );
        assert!(pending.cancel_request(ForgeKind::Github, "me/a", "docs", Some(&asked("#1"))));

        pending.push(ForgeKind::Github, "me/a".into());
        pending.push(ForgeKind::Github, "me/b".into());
        assert!(!pending.cancel_activity(ForgeKind::Gitea, "me/a"));
        assert!(pending.cancel_activity(ForgeKind::Github, "me/a"));
        assert!(!pending.cancel_activity(ForgeKind::Github, "me/a"));
        assert_eq!(pending.activity(), [(ForgeKind::Github, "me/b".to_owned())]);
    }

    /// Only a feed that names the state of what a thread is about can say
    /// the thread is over, and a newest event that isn't an issue comment
    /// (a review, say) is still something to read.
    #[test]
    fn a_thread_is_closing_only_when_the_feed_says_so() {
        let entry = |state: &str, comment: &str| json!({"subject": {"type": "Pull", "state": state, "latest_comment_url": comment}});
        let comment = "https://git.example.com/api/v1/repos/me/a/issues/comments/41";
        assert_eq!(closing(&entry("merged", "")), Closing::Silent);
        assert_eq!(closing(&entry("closed", "")), Closing::Silent);
        assert_eq!(closing(&entry("closed", comment)), Closing::After(41));
        assert_eq!(closing(&entry("open", "")), Closing::No);
        assert_eq!(closing(&entry("open", comment)), Closing::No);
        let review = "https://git.example.com/api/v1/repos/me/a/pulls/3/reviews/9";
        assert_eq!(closing(&entry("merged", review)), Closing::No);
        // GitHub's subject carries no state, and a GitLab todo no subject.
        assert_eq!(
            closing(&json!({"subject": {"type": "PullRequest"}})),
            Closing::No
        );
        assert_eq!(
            closing(&json!({"target_type": "MergeRequest"})),
            Closing::No
        );
    }

    /// A merge or a close with nothing said — or nothing since the bot's own
    /// last comment — is marked read off the feed instead of costing a turn.
    /// Someone else's last word keeps the thread, as does a repository with
    /// no task on: those threads aren't the runner's.
    #[test]
    fn a_thread_with_nothing_to_answer_is_marked_read_unasked() {
        let comment =
            |id: u64| format!("https://git.example.com/api/v1/repos/me/a/issues/comments/{id}");
        let entry = |id: u64, repo: &str, kind: &str, state: &str, comment: String| {
            json!({"id": id, "repository": {"full_name": repo}, "updated_at": "t1",
                "subject": {"type": kind, "state": state, "title": "x",
                    "latest_comment_url": comment}})
        };
        let mut feed = json!([
            entry(1, "me/a", "Pull", "merged", String::new()),
            entry(2, "me/a", "Issue", "closed", comment(20)),
            entry(3, "me/a", "Pull", "merged", comment(30)),
            entry(4, "me/a", "Pull", "open", String::new()),
            entry(5, "me/off", "Pull", "merged", String::new()),
            entry(7, "me/elsewhere", "Pull", "merged", String::new()),
            entry(6, "me/a", "Commit", "closed", String::new()),
        ]);
        let (url, requests) = crate::precheck::tests::serve(vec![
            ("200 OK", "{}"),
            ("200 OK", r#"{"user": {"login": "Bot"}}"#),
            ("200 OK", "{}"),
            ("200 OK", r#"{"user": {"login": "someone"}}"#),
        ]);
        let tasks = |tasks: &[&str]| tasks.iter().map(|task| (*task).to_owned()).collect();
        let forge = Forge {
            login: "bot".into(),
            repos: BTreeMap::from([
                ("me/a".to_owned(), tasks(&["respond"])),
                ("me/off".to_owned(), tasks(&[])),
            ]),
            ..Forge::test(ForgeKind::Gitea, &url)
        };
        drop_settled(&forge, &mut feed);

        let left: Vec<u64> = feed
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["id"].as_u64())
            .collect();
        assert_eq!(left, [3, 4, 5, 7, 6]);
        let requests: Vec<String> = requests
            .join()
            .unwrap()
            .iter()
            .map(|request| request.lines().next().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(
            requests,
            [
                "PATCH /api/v1/notifications/threads/1 HTTP/1.1",
                "GET /api/v1/repos/me/a/issues/comments/20 HTTP/1.1",
                "PATCH /api/v1/notifications/threads/2 HTTP/1.1",
                "GET /api/v1/repos/me/a/issues/comments/30 HTTP/1.1",
            ]
        );
    }

    /// Each forge names what a thread is about its own way: whether it is a
    /// PR, an issue or something else, and its number and title.
    #[test]
    fn threads_are_sorted_by_repository_and_subject() {
        let feed = json!([
            {"id": 7, "repository": {"full_name": "me/a"}, "updated_at": "t1",
             "subject": {"type": "Pull", "title": "Fix it",
                         "url": "https://git.example.com/api/v1/repos/me/a/pulls/12"}},
            {"id": 8, "repository": {"full_name": "me/a"}, "updated_at": "t2",
             "subject": {"type": "Issue"}},
            {"id": 9, "repository": {"full_name": "me/b"}, "updated_at": "t3",
             "subject": {"type": "Commit"}},
            {"repository": {"full_name": "me/b"}, "updated_at": "t4"},
            {"id": 10, "updated_at": "t5"},
        ]);
        let thread = |id: &str, stamp: &str, subject| Thread {
            id: id.into(),
            stamp: stamp.into(),
            subject,
            number: None,
            title: String::new(),
        };
        let repos = threads(ForgeKind::Gitea, &feed);
        assert_eq!(
            repos["me/a"],
            [
                Thread {
                    number: Some(12),
                    title: "Fix it".into(),
                    ..thread("7", "t1", Subject::Pr)
                },
                thread("8", "t2", Subject::Issue)
            ]
        );
        assert_eq!(repos["me/b"], [thread("9", "t3", Subject::Other)]);
        assert_eq!(repos.len(), 2);

        let github = json!([{"id": "12", "repository": {"full_name": "me/a"},
            "updated_at": "t1", "subject": {"type": "PullRequest"}}]);
        assert_eq!(
            threads(ForgeKind::Github, &github)["me/a"],
            [thread("12", "t1", Subject::Pr)]
        );
        let todos = json!([
            {"id": 3, "project": {"path_with_namespace": "me/c"}, "created_at": "t1",
             "target_type": "MergeRequest", "target": {"iid": 5, "title": "Port"}},
            {"id": 4, "project": {"path_with_namespace": "me/c"}, "created_at": "t2",
             "target_type": "Issue"},
            {"id": 5, "project": {"path_with_namespace": "me/c"}, "created_at": "t3",
             "target_type": "Epic"},
        ]);
        let subjects: Vec<Subject> = threads(ForgeKind::Gitlab, &todos)["me/c"]
            .iter()
            .map(|thread| thread.subject)
            .collect();
        assert_eq!(subjects, [Subject::Pr, Subject::Issue, Subject::Other]);
        let first = &threads(ForgeKind::Gitlab, &todos)["me/c"][0];
        assert_eq!((first.number, first.title.as_str()), (Some(5), "Port"));

        // An error payload instead of an array is no threads.
        assert!(threads(ForgeKind::Github, &json!({"message": "bad credentials"})).is_empty());
    }

    /// The chooser's queue belongs to the forge it was made on, cuts no
    /// sleep short, and forgets nothing the user took off it: not even when
    /// the answer that would put it back was already being made.
    #[test]
    fn a_pick_the_user_took_off_the_queue_stays_off() {
        let chosen = |task: &str| Chosen {
            task: task.into(),
            repo: "me/a".into(),
            lesser: false,
            threads: Vec::new(),
            why: String::new(),
        };
        let (kind, other) = (ForgeKind::Github, ForgeKind::Gitea);
        let turns = || vec![chosen("docs"), chosen("bump")];
        let pending = Pending::new();
        pending.set_picked(kind, true, turns(), 100);
        assert!(pending.is_empty());
        assert!(pending.picked_off_hours(kind));
        assert!(!pending.picked_off_hours(other));
        assert_eq!(pending.pop_picked(other), None);
        assert!(!pending.cancel_picked(other, "me/a", "docs", 150));

        assert!(pending.cancel_picked(kind, "me/a", "docs", 150));
        assert!(!pending.cancel_picked(kind, "me/a", "docs", 151));
        assert_eq!(pending.picked(kind), [chosen("bump")]);
        assert_eq!(pending.removed(kind, "me/a", "docs"), Some(150));
        assert_eq!(pending.removed(kind, "me/a", "bump"), None);

        // Asked before the removal, then after it.
        pending.set_picked(kind, false, turns(), 140);
        assert_eq!(pending.picked(kind), [chosen("bump")]);
        pending.set_picked(kind, false, turns(), 200);
        assert_eq!(pending.picked(kind), turns());
        assert!(!pending.picked_off_hours(kind));
    }

    /// Only a thread still unread at the stamp the turn saw is the turn's to
    /// clear: one that moved meanwhile carries a comment it never read, and
    /// one already read needs nothing.
    #[test]
    fn only_threads_that_sat_still_are_marked_read() {
        let thread = |id: &str, stamp: &str| Thread {
            id: id.into(),
            stamp: stamp.into(),
            subject: Subject::Pr,
            number: None,
            title: String::new(),
        };
        let shown = [thread("1", "t1"), thread("2", "t1"), thread("3", "t1")];
        let current = [thread("1", "t1"), thread("2", "t2"), thread("4", "t1")];
        assert_eq!(unmoved(&shown, &current), [&thread("1", "t1")]);
        assert!(unmoved(&shown, &[]).is_empty());
    }

    #[test]
    fn fresh_flags_new_repos_and_advanced_stamps() {
        let kind = ForgeKind::Github;
        let entry = |repo: &str, stamp: &str| ((kind, repo.to_owned()), stamp.to_owned());
        let seen = BTreeMap::from([entry("me/a", "2"), entry("me/b", "5")]);
        let current = BTreeMap::from([
            entry("me/a", "3"), // advanced: a new notification
            entry("me/b", "4"), // moved back: one was read, nothing new
            entry("me/c", "1"), // not seen before
        ]);
        assert_eq!(
            fresh(&seen, &current),
            [(kind, "me/a".to_owned()), (kind, "me/c".to_owned())]
        );
        assert!(fresh(&current, &current).is_empty());
    }
}
