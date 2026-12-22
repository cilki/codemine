//! What gives a task a turn. Each task section in the sweep command (or the
//! user's task file) declares its triggers with `<!-- trigger: name -->`
//! lines, and a task that declares none is drawn at random.
//!
//! The forge triggers are events: an unread notification thread, a review
//! request, a conflicting PR, an issue owed an answer, a push to the default
//! branch. Each is read off the forge as a set of items with a version — a
//! thread and its stamp, a PR and its head commit, an issue and when it last
//! moved, the default branch and the commit it is at — and a task fires on a
//! repository when one of its triggers shows an item it hasn't passed on
//! yet. A turn that found nothing to do has passed on everything it was
//! shown, so the same thread, request, conflict or issue doesn't draw it
//! again until it moves. A turn that changed something passes on nothing:
//! what it handled leaves the sets on its own, and whatever is left fires
//! once more.
//!
//! What a task has passed on is held in memory only, so a restart reads
//! every item as new again. The comment triggers need no memory beyond that:
//! the runner marks a thread read once a turn has answered for it, and the
//! forge keeps it read.
//!
//! `push` is the exception on both counts, because its item never leaves:
//! every repository has a default branch at some commit. So a turn answers
//! for the commit whether it changed anything or not — one turn per push,
//! rather than turn after turn on one commit for as long as each finds
//! something — and the commit is written to `heads.json`, or every restart
//! would give every `push` task a turn on every repository.
//!
//! The timed triggers (`daily`, `weekly`, `monthly`) fire on the clock in
//! the draw ledger, and `random` on nothing at all; see `precheck::draw`.

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;

use anyhow::{Context, Result};
use tracing::warn;

use crate::config::{Forge, ForgeKind};
use crate::events::{Subject, Thread};
use crate::precheck::{conflicting_prs, review_requests};
use crate::workspace::JsonStore;

const DAY_SECS: u64 = 24 * 3600;

/// One thing that gives a task a turn, as a `<!-- trigger: name -->` line
/// names it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Trigger {
    /// An unread notification thread on one of the repository's PRs.
    PrComment,
    /// An unread notification thread on one of the repository's issues.
    IssueComment,
    /// An open PR the bot is a pending requested reviewer on.
    PrReview,
    /// One of the bot's own open PRs conflicting with its base branch. No
    /// forge announces that on all three, so it is read off the PR listing.
    PrConflict,
    /// An open issue whose last word isn't the bot's.
    IssueActivity,
    /// The repository's default branch moving: a push, a merge. Its item is
    /// the commit the branch is at.
    Push,
    /// A day, a week, or thirty days since the task's last turn on the
    /// repository.
    Daily,
    Weekly,
    Monthly,
    /// The weighted draw over whatever nothing else has claimed.
    Random,
}

impl Trigger {
    /// Every name a trigger line may carry, for the error an unknown one
    /// gets.
    pub const NAMES: &str = "pr_comment, issue_comment, pr_review, pr_conflict, issue_activity, \
                             push, daily, weekly, monthly, random";

    pub fn from_name(name: &str) -> Option<Trigger> {
        match name {
            "pr_comment" => Some(Trigger::PrComment),
            "issue_comment" => Some(Trigger::IssueComment),
            "pr_review" => Some(Trigger::PrReview),
            "pr_conflict" => Some(Trigger::PrConflict),
            "issue_activity" => Some(Trigger::IssueActivity),
            "push" => Some(Trigger::Push),
            "daily" => Some(Trigger::Daily),
            "weekly" => Some(Trigger::Weekly),
            "monthly" => Some(Trigger::Monthly),
            "random" => Some(Trigger::Random),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Trigger::PrComment => "pr_comment",
            Trigger::IssueComment => "issue_comment",
            Trigger::PrReview => "pr_review",
            Trigger::PrConflict => "pr_conflict",
            Trigger::IssueActivity => "issue_activity",
            Trigger::Push => "push",
            Trigger::Daily => "daily",
            Trigger::Weekly => "weekly",
            Trigger::Monthly => "monthly",
            Trigger::Random => "random",
        }
    }

    /// Whether the trigger is something that happens on the forge, as
    /// opposed to the clock or the draw.
    pub fn event(self) -> bool {
        matches!(
            self,
            Trigger::PrComment
                | Trigger::IssueComment
                | Trigger::PrReview
                | Trigger::PrConflict
                | Trigger::IssueActivity
                | Trigger::Push
        )
    }

    /// How long after a turn a timed trigger fires again, in seconds. The
    /// periods roll from the task's last turn on the repository rather than
    /// following the calendar, so a month is thirty days.
    pub fn period(self) -> Option<u64> {
        match self {
            Trigger::Daily => Some(DAY_SECS),
            Trigger::Weekly => Some(7 * DAY_SECS),
            Trigger::Monthly => Some(30 * DAY_SECS),
            _ => None,
        }
    }
}

/// The triggers the task's section declares; none for a slug no section
/// defines.
pub fn triggers(task: &str) -> &'static [Trigger] {
    match crate::prompts::task(task) {
        Some(task) => task.triggers(),
        None => &[],
    }
}

/// Whether anything on the forge gives the task a turn.
pub fn on_events(task: &str) -> bool {
    triggers(task).iter().any(|trigger| trigger.event())
}

/// The shortest of the task's timed triggers, in seconds.
pub fn period(task: &str) -> Option<u64> {
    triggers(task)
        .iter()
        .filter_map(|trigger| trigger.period())
        .min()
}

/// Whether the task is in the random draw.
pub fn random(task: &str) -> bool {
    triggers(task).contains(&Trigger::Random)
}

/// Whether a review request gives the task a turn.
pub fn reviews(task: &str) -> bool {
    triggers(task).contains(&Trigger::PrReview)
}

/// Whether the task answers something the notification feed announces — a
/// comment or a review request — which is what the activity watcher queues a
/// repository for, and what starts a turn outside the schedule's window.
pub fn queued(task: &str) -> bool {
    triggers(task).iter().any(|trigger| {
        matches!(
            trigger,
            Trigger::PrReview | Trigger::PrComment | Trigger::IssueComment
        )
    })
}

/// What prefixes a `push` trigger's item, ahead of the commit.
const PUSH_ITEM: &str = "push:";

/// What each task has passed on, per repository: for the life of the
/// process, but for the commits the `push` tasks have answered for, which
/// are kept on disk.
#[derive(Default)]
pub struct Marks {
    /// The items a task's last empty turn on a repository was shown, keyed
    /// as the draw ledger keys its pairs. A `push` item is not among them.
    passed: Mutex<BTreeMap<String, BTreeSet<String>>>,
    /// The default-branch commit a task's last turn on a repository started
    /// at, under the same keys, for the tasks a push triggers. Kept in
    /// memory only for marks made from nothing.
    heads: JsonStore<BTreeMap<String, String>>,
    /// Who had the last word on each issue probed, keyed by forge,
    /// repository and issue number, with the `updated_at` the answer was
    /// read at. A comment moves `updated_at`, so an answer for the same
    /// stamp still stands, and the probe pays one request per issue that
    /// moved rather than one per issue with comments on every draw.
    last_words: Mutex<BTreeMap<String, (String, String)>>,
}

impl Marks {
    /// The marks of a fresh process: nothing passed on, and the commits the
    /// `push` tasks answered for as `path` remembers them. Losing the file
    /// costs each of those tasks one turn per repository, so an unreadable
    /// one is logged and read as empty rather than failing startup.
    pub fn load(path: PathBuf) -> Marks {
        Marks {
            heads: JsonStore::load(path),
            ..Marks::default()
        }
    }

    /// Note that a turn of the task found nothing to do on the repository
    /// with `items` in front of it, so none of them fires it again. They
    /// replace what was noted before: an item that has since left the forge
    /// can't come back unchanged.
    pub fn pass(&self, task: &str, forge: ForgeKind, repo: &str, items: &[String]) {
        self.answer(task, forge, repo, items);
        let key = crate::ledger::key(task, forge, repo);
        let items: BTreeSet<String> = items
            .iter()
            .filter(|item| !item.starts_with(PUSH_ITEM))
            .cloned()
            .collect();
        let mut passed = crate::sync::lock(&self.passed);
        match items.is_empty() {
            true => passed.remove(&key),
            false => passed.insert(key, items),
        };
    }

    /// Note that a turn of the task ran to its end on the repository with
    /// `items` in front of it, whatever it found: the commit a `push`
    /// trigger showed it has had its turn. Nothing else among them is passed
    /// on — see [`pass`](Self::pass) for the turn that came up empty.
    pub fn answer(&self, task: &str, forge: ForgeKind, repo: &str, items: &[String]) {
        let Some(head) = items.iter().find_map(|item| item.strip_prefix(PUSH_ITEM)) else {
            return;
        };
        let mut heads = self.heads.lock();
        let key = crate::ledger::key(task, forge, repo);
        if heads.insert(key, head.to_owned()).as_deref() != Some(head) {
            self.heads.save(&heads);
        }
    }

    fn passed(&self, task: &str, forge: ForgeKind, repo: &str, item: &str) -> bool {
        let key = crate::ledger::key(task, forge, repo);
        match item.strip_prefix(PUSH_ITEM) {
            Some(head) => self
                .heads
                .lock()
                .get(&key)
                .is_some_and(|answered| answered == head),
            None => crate::sync::lock(&self.passed)
                .get(&key)
                .is_some_and(|items| items.contains(item)),
        }
    }

    /// Who had the last word on the issue, as `read` answers it, unless an
    /// answer for the issue at its current `updated_at` is remembered.
    fn last_word(
        &self,
        forge: ForgeKind,
        repo: &str,
        issue: &serde_json::Value,
        read: impl FnOnce() -> Result<String>,
    ) -> Result<String> {
        let number = issue["number"].as_u64().or_else(|| issue["iid"].as_u64());
        let stamp = issue["updated_at"].as_str().unwrap_or_default();
        let key = format!("{}:{repo}#{}", forge.name(), number.unwrap_or_default());
        if let Some((at, login)) = crate::sync::lock(&self.last_words).get(&key)
            && at == stamp
        {
            return Ok(login.clone());
        }
        let login = read()?;
        crate::sync::lock(&self.last_words).insert(key, (stamp.to_owned(), login.clone()));
        Ok(login)
    }
}

/// One repository's item keys, as `precheck::conflicting_prs`,
/// `precheck::review_requests` and `precheck::untriaged_issues` spell them.
type Keys = Vec<String>;

/// One page of a repository's open PRs, as `precheck::open_prs` fetched it,
/// shared rather than copied out to each set of keys read off it.
type OpenPrs = Rc<Vec<serde_json::Value>>;

/// What the forge triggers show at one draw: the forge's notification feed,
/// and per repository the open-PR listing with the conflicting PRs and
/// pending review requests read off it, the issues owed an answer, and the
/// commit the default branch is at. Each
/// is fetched at most once and answers for every candidate the rest of the
/// draw asks about. A probe lives for one draw, and a draw is over one
/// forge.
pub struct Probe<'a> {
    marks: &'a Marks,
    forge: &'a Forge,
    /// The feed is account-wide, so one read answers for every repository.
    unread: OnceCell<Option<BTreeMap<String, Vec<Thread>>>>,
    /// The page both PR answers below are read from.
    listings: RefCell<BTreeMap<String, Option<OpenPrs>>>,
    conflicts: RefCell<BTreeMap<String, Option<Keys>>>,
    reviews: RefCell<BTreeMap<String, Option<Keys>>>,
    /// The issues owed an answer, read off a listing of their own.
    issues: RefCell<BTreeMap<String, Option<Keys>>>,
    /// The default branch's commit.
    heads: RefCell<BTreeMap<String, Option<String>>>,
}

impl<'a> Probe<'a> {
    pub fn new(marks: &'a Marks, forge: &'a Forge) -> Probe<'a> {
        Probe {
            marks,
            forge,
            unread: OnceCell::new(),
            listings: RefCell::default(),
            conflicts: RefCell::default(),
            reviews: RefCell::default(),
            issues: RefCell::default(),
            heads: RefCell::default(),
        }
    }

    /// Whether something on the forge gives the task a turn on this
    /// repository: one of its triggers shows an item the task hasn't passed
    /// on.
    pub fn fires(&self, task: &str, repo: &str) -> bool {
        self.items(task, repo)
            .iter()
            .any(|item| !self.marks.passed(task, self.forge.kind, repo, item))
    }

    /// What the task's forge triggers show on the repository, split as the
    /// chooser is shown it: the items the task hasn't passed on, and how
    /// many it has.
    pub fn news(&self, task: &str, repo: &str) -> (Vec<String>, usize) {
        let (passed, news): (Vec<String>, Vec<String>) = self
            .items(task, repo)
            .into_iter()
            .partition(|item| self.marks.passed(task, self.forge.kind, repo, item));
        (news, passed.len())
    }

    /// Whether a turn the user asked for by name has anything to act on,
    /// whatever the task has passed on before. A task the clock or the draw
    /// can start always has; one that only answers the forge needs one of
    /// its triggers to show something.
    pub fn has_work(&self, task: &str, repo: &str) -> bool {
        triggers(task).iter().any(|trigger| !trigger.event()) || !self.items(task, repo).is_empty()
    }

    /// Everything the task's forge triggers show on the repository, each
    /// item named by its trigger and versioned by whatever moves when it is
    /// news again. A trigger whose listing can't be read shows nothing: an
    /// event nobody saw doesn't fire, and the failure is logged where the
    /// listing is fetched.
    pub fn items(&self, task: &str, repo: &str) -> Vec<String> {
        let mut items = Vec::new();
        for trigger in triggers(task).iter().filter(|trigger| trigger.event()) {
            let keys = match trigger {
                Trigger::PrComment => self.thread_keys(Subject::Pr, repo),
                Trigger::IssueComment => self.thread_keys(Subject::Issue, repo),
                Trigger::PrReview | Trigger::PrConflict => {
                    self.pr_keys(*trigger, repo).unwrap_or_default()
                }
                Trigger::IssueActivity => self.issue_keys(repo).unwrap_or_default(),
                Trigger::Push => self.head(repo).into_iter().collect(),
                Trigger::Daily | Trigger::Weekly | Trigger::Monthly | Trigger::Random => {
                    unreachable!("{trigger:?} is not read off the forge")
                }
            };
            items.extend(
                keys.into_iter()
                    .map(|key| format!("{}:{key}", trigger.name())),
            );
        }
        items
    }

    /// The unread threads the task's comment triggers show on the
    /// repository: what the runner marks read once a turn has answered for
    /// them.
    pub fn threads(&self, task: &str, repo: &str) -> Vec<Thread> {
        let wanted = triggers(task);
        self.unread_on(repo)
            .iter()
            .filter(|thread| match thread.subject {
                Subject::Pr => wanted.contains(&Trigger::PrComment),
                Subject::Issue => wanted.contains(&Trigger::IssueComment),
                Subject::Other => false,
            })
            .cloned()
            .collect()
    }

    /// The repository's unread threads about `subject`, as `id@stamp` keys:
    /// a new comment on a thread moves its stamp, which makes it news again.
    fn thread_keys(&self, subject: Subject, repo: &str) -> Keys {
        self.unread_on(repo)
            .iter()
            .filter(|thread| thread.subject == subject)
            .map(|thread| format!("{}@{}", thread.id, thread.stamp))
            .collect()
    }

    /// The repository's unread notification threads, off a feed read once
    /// per draw; none when the feed couldn't be read.
    fn unread_on(&self, repo: &str) -> &[Thread] {
        self.unread
            .get_or_init(|| {
                logged(crate::events::unread(self.forge).with_context(|| {
                    format!("failed to read {}'s activity feed", self.forge.kind.name())
                }))
            })
            .as_ref()
            .and_then(|feed| feed.get(repo))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// The PR keys a `pr_conflict` or `pr_review` trigger reads off the
    /// repository's open-PR page — the bot's own conflicting PRs, or the
    /// ones it is asked to review — answered once per repository and
    /// remembered for the rest of the draw. `None` when either the page or
    /// the keys couldn't be read.
    ///
    /// The page is read once per repository too, and shared by both sets,
    /// since a draw can ask for both. An unreadable page is logged where it
    /// is fetched, and only there.
    fn pr_keys(&self, trigger: Trigger, repo: &str) -> Option<Keys> {
        let (memo, what, read): (_, _, fn(&Forge, &str, &_) -> _) = match trigger {
            Trigger::PrConflict => (&self.conflicts, "conflicting PRs", conflicting_prs),
            Trigger::PrReview => (&self.reviews, "review requests", review_requests),
            _ => unreachable!("{trigger:?} is not read off the PR page"),
        };
        if let Some(keys) = memo.borrow().get(repo) {
            return keys.clone();
        }
        let open = self.open_prs(repo)?;
        once(memo, repo, || {
            read(self.forge, repo, &open).with_context(|| format!("failed to read {repo}'s {what}"))
        })
    }

    /// The open issues owed an answer on the repository, answered once per
    /// draw. `None` when the listing or a comment page couldn't be read.
    fn issue_keys(&self, repo: &str) -> Option<Keys> {
        let read = || {
            let open = crate::precheck::open_issues(self.forge, repo)?;
            crate::precheck::untriaged_issues(self.forge, &open, |issue| {
                self.marks.last_word(self.forge.kind, repo, issue, || {
                    crate::precheck::last_word(self.forge, repo, issue)
                })
            })
        };
        once(&self.issues, repo, || {
            read().with_context(|| format!("failed to read {repo}'s untriaged issues"))
        })
    }

    /// The commit the repository's default branch is at, read once per draw.
    /// `None` when it couldn't be read, or the repository has no commit yet.
    fn head(&self, repo: &str) -> Option<String> {
        once(&self.heads, repo, || {
            crate::precheck::head_sha(self.forge, repo)
                .with_context(|| format!("failed to read {repo}'s default branch"))
        })
    }

    /// The repository's page of open PRs, fetched once per draw and shared
    /// by everything read off it.
    fn open_prs(&self, repo: &str) -> Option<OpenPrs> {
        once(&self.listings, repo, || {
            crate::precheck::open_prs(self.forge, repo)
                .map(Rc::new)
                .with_context(|| format!("failed to list {repo}'s open PRs"))
        })
    }
}

/// Ask the forge for one repository's worth of state at most once per draw,
/// handing every later caller the same answer — a failure included, since a
/// listing the forge just refused is not worth re-asking for the next
/// candidate. One draw asks the same question of the same repository for
/// several tasks.
fn once<V: Clone>(
    memo: &RefCell<BTreeMap<String, Option<V>>>,
    repo: &str,
    read: impl FnOnce() -> Result<V>,
) -> Option<V> {
    if let Some(answer) = memo.borrow().get(repo) {
        return answer.clone();
    }
    let answer = logged(read());
    memo.borrow_mut().insert(repo.to_owned(), answer.clone());
    answer
}

/// A forge read's answer, with a failure logged and dropped.
fn logged<V>(answer: Result<V>) -> Option<V> {
    answer.inspect_err(|err| warn!("{err:#}")).ok()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// The forge every probe below draws on.
    static GITHUB: std::sync::LazyLock<Forge> =
        std::sync::LazyLock::new(|| Forge::test(ForgeKind::Github, "https://github.com"));

    fn thread(id: &str, stamp: &str, subject: Subject) -> Thread {
        Thread {
            id: id.into(),
            stamp: stamp.into(),
            subject,
        }
    }

    /// A probe with the notification feed already answered, so the tests
    /// never reach for a forge. `None` is a feed that couldn't be read.
    fn feed_probe<'a>(marks: &'a Marks, feed: Option<&[(&str, Thread)]>) -> Probe<'a> {
        let probe = Probe::new(marks, &GITHUB);
        let feed = feed.map(|feed| {
            let mut repos: BTreeMap<String, Vec<Thread>> = BTreeMap::new();
            for (repo, thread) in feed {
                repos
                    .entry((*repo).to_owned())
                    .or_default()
                    .push(thread.clone());
            }
            repos
        });
        probe.unread.set(feed).unwrap();
        probe
    }

    /// And for the keys `rebase`, `review` and `triage` are probed out of —
    /// the bot's conflicting PRs, its review requests, and the issues it
    /// owes an answer. `None` is a listing that couldn't be read.
    fn key_probe<'a>(marks: &'a Marks, task: &str, keys: Option<&[&str]>) -> Probe<'a> {
        let probe = Probe::new(marks, &GITHUB);
        let keys = keys.map(|keys| keys.iter().map(|key| (*key).to_owned()).collect());
        match task {
            "rebase" => &probe.conflicts,
            "review" => &probe.reviews,
            "triage" => &probe.issues,
            other => panic!("{other} is not probed out of a listing"),
        }
        .borrow_mut()
        .insert("me/repo".into(), keys);
        probe
    }

    /// A probe with the default branch's commit already answered. `None` is
    /// a repository whose head couldn't be read.
    fn head_probe<'a>(marks: &'a Marks, head: Option<&str>) -> Probe<'a> {
        let probe = Probe::new(marks, &GITHUB);
        probe
            .heads
            .borrow_mut()
            .insert("me/repo".into(), head.map(str::to_owned));
        probe
    }

    /// What each built-in task declares, checked both ways over the whole
    /// pool: a slug that no longer names a section is gone, and a section
    /// nobody listed here has silently defaulted to the random draw, which
    /// is what a new task gets whether or not that is the right answer for
    /// it.
    #[test]
    fn every_builtin_task_declares_its_triggers() {
        use Trigger::*;
        let declared: [(&str, &[Trigger]); 14] = [
            ("respond", &[PrComment, IssueComment]),
            ("rebase", &[PrConflict]),
            ("review", &[PrReview]),
            ("triage", &[IssueActivity]),
            ("bump", &[Weekly]),
            ("audit", &[Weekly]),
            ("simplify", &[Push]),
            ("todo", &[Random]),
            ("roleplay", &[Daily]),
            ("benchmark", &[Random]),
            ("docs", &[Random]),
            ("coverage", &[Random]),
            ("mutation", &[Random]),
            ("feature", &[Random]),
        ];
        for (task, expected) in declared {
            assert!(crate::prompts::defines(task), "{task} is gone");
            assert_eq!(triggers(task), expected, "{task}");
        }
        let listed: BTreeSet<&str> = declared.iter().map(|(task, _)| *task).collect();
        for task in crate::prompts::tasks() {
            assert!(
                listed.contains(task.slug.as_str()),
                "{} is unlisted",
                task.slug
            );
        }
        assert!(triggers("no-such-task").is_empty());
    }

    /// Which tier of the draw a task is in follows from its triggers alone.
    #[test]
    fn a_tasks_triggers_place_it_in_the_draw() {
        for task in ["respond", "rebase", "review", "triage"] {
            assert!(on_events(task), "{task}");
            assert!(!random(task), "{task}");
            assert_eq!(period(task), None, "{task}");
        }
        for task in ["bump", "audit"] {
            assert_eq!(period(task), Some(7 * DAY_SECS), "{task}");
            assert!(!on_events(task) && !random(task), "{task}");
        }
        assert_eq!(period("roleplay"), Some(DAY_SECS));
        assert!(!on_events("roleplay") && !random("roleplay"));
        // A push is something on the forge, but not something its
        // notification feed announces.
        assert!(on_events("simplify") && !random("simplify") && !queued("simplify"));
        assert_eq!(period("simplify"), None);
        assert!(random("docs") && !on_events("docs"));
        assert_eq!(period("docs"), None);

        // Only what the notification feed announces is queued by it.
        assert!(queued("respond") && queued("review"));
        assert!(!queued("rebase") && !queued("triage") && !queued("docs"));
        assert!(reviews("review") && !reviews("respond"));
    }

    #[test]
    fn every_trigger_name_reads_back() {
        for name in Trigger::NAMES.split(", ") {
            let trigger = Trigger::from_name(name).unwrap_or_else(|| panic!("no {name}"));
            assert_eq!(trigger.name(), name);
        }
        assert_eq!(Trigger::from_name("comment"), None);
        assert_eq!(Trigger::Daily.period(), Some(DAY_SECS));
        assert_eq!(Trigger::Monthly.period(), Some(30 * DAY_SECS));
        assert_eq!(Trigger::Random.period(), None);
    }

    /// `respond` fires on an unread thread about a PR or an issue on the
    /// repository asked about, and on nothing else the feed carries.
    #[test]
    fn a_comment_trigger_fires_on_an_unread_thread_of_its_kind() {
        let marks = Marks::default();
        let pr = [("me/repo", thread("1", "t1", Subject::Pr))];
        let issue = [("me/repo", thread("2", "t1", Subject::Issue))];
        let commit = [("me/repo", thread("3", "t1", Subject::Other))];
        assert!(feed_probe(&marks, Some(&pr)).fires("respond", "me/repo"));
        assert!(feed_probe(&marks, Some(&issue)).fires("respond", "me/repo"));
        assert!(!feed_probe(&marks, Some(&commit)).fires("respond", "me/repo"));
        assert!(!feed_probe(&marks, Some(&pr)).fires("respond", "me/other"));
        assert!(!feed_probe(&marks, Some(&[])).fires("respond", "me/repo"));
        // A feed that couldn't be read announced nothing.
        assert!(!feed_probe(&marks, None).fires("respond", "me/repo"));

        let probe = feed_probe(&marks, Some(&pr));
        assert_eq!(probe.items("respond", "me/repo"), ["pr_comment:1@t1"]);
        let probe = feed_probe(&marks, Some(&issue));
        assert_eq!(probe.items("respond", "me/repo"), ["issue_comment:2@t1"]);
    }

    /// The threads a turn is shown are the ones its comment triggers cover,
    /// which is what the runner marks read afterwards.
    #[test]
    fn a_task_is_shown_the_threads_its_triggers_cover() {
        let marks = Marks::default();
        let feed = [
            ("me/repo", thread("1", "t1", Subject::Pr)),
            ("me/repo", thread("2", "t2", Subject::Issue)),
            ("me/repo", thread("3", "t3", Subject::Other)),
            ("me/other", thread("4", "t4", Subject::Pr)),
        ];
        let probe = feed_probe(&marks, Some(&feed));
        assert_eq!(
            probe.threads("respond", "me/repo"),
            [
                thread("1", "t1", Subject::Pr),
                thread("2", "t2", Subject::Issue)
            ]
        );
        // A task with no comment trigger is shown none, and costs no feed.
        let probe = Probe::new(&marks, &GITHUB);
        assert!(probe.threads("review", "me/repo").is_empty());
        assert!(probe.threads("docs", "me/repo").is_empty());
    }

    /// A thread a turn found nothing to do about doesn't fire the task
    /// again until a new comment moves its stamp; another thread does at
    /// once.
    #[test]
    fn a_thread_passed_on_fires_again_only_when_it_moves() {
        let marks = Marks::default();
        let old = [("me/repo", thread("1", "t1", Subject::Pr))];
        let shown = feed_probe(&marks, Some(&old)).items("respond", "me/repo");
        marks.pass("respond", ForgeKind::Github, "me/repo", &shown);
        assert!(!feed_probe(&marks, Some(&old)).fires("respond", "me/repo"));

        let moved = [("me/repo", thread("1", "t2", Subject::Pr))];
        assert!(feed_probe(&marks, Some(&moved)).fires("respond", "me/repo"));
        let both = [
            ("me/repo", thread("1", "t1", Subject::Pr)),
            ("me/repo", thread("5", "t1", Subject::Issue)),
        ];
        assert!(feed_probe(&marks, Some(&both)).fires("respond", "me/repo"));
    }

    /// `rebase` fires on a conflicting PR of the bot's, `review` on a
    /// pending request, `triage` on an issue owed an answer. A listing that
    /// couldn't be read shows nothing, so a probe that stays broken costs no
    /// turns.
    #[test]
    fn a_listing_trigger_fires_only_when_the_listing_names_something() {
        let marks = Marks::default();
        for task in ["rebase", "review", "triage"] {
            let probe = |keys| key_probe(&marks, task, keys);
            assert!(probe(Some(&["12@abc"])).fires(task, "me/repo"), "{task}");
            assert!(!probe(Some(&[])).fires(task, "me/repo"), "{task}");
            assert!(!probe(None).fires(task, "me/repo"), "{task}");
        }
    }

    /// What a turn passed on stays passed on while it sits still, whatever
    /// else leaves the set: one conflict the agent declines to resolve, or
    /// one request it answered without submitting, doesn't win every draw
    /// for as long as the forge reports it. Anything new — a force-push, a
    /// second PR — fires the task again.
    #[test]
    fn an_item_passed_on_fires_again_only_when_it_moves() {
        for task in ["rebase", "review", "triage"] {
            let marks = Marks::default();
            let probe = |keys| key_probe(&marks, task, keys);
            let shown = probe(Some(&["12@abc", "15@eee"])).items(task, "me/repo");
            marks.pass(task, ForgeKind::Github, "me/repo", &shown);

            assert!(
                !probe(Some(&["12@abc", "15@eee"])).fires(task, "me/repo"),
                "{task}"
            );
            // One of the two leaving is no news about the other.
            assert!(!probe(Some(&["12@abc"])).fires(task, "me/repo"), "{task}");
            // A force-push moves the head.
            assert!(probe(Some(&["12@def"])).fires(task, "me/repo"), "{task}");
            // A third joins the set.
            assert!(
                probe(Some(&["12@abc", "15@eee", "20@fff"])).fires(task, "me/repo"),
                "{task}"
            );
        }
    }

    /// A `push` task gets one turn per commit the default branch reaches:
    /// a turn that came up empty has answered for the commit, and so has one
    /// that changed something, which every other trigger would fire again
    /// for. A head that can't be read announces nothing.
    #[test]
    fn a_push_trigger_fires_once_per_commit() {
        let item = |head: &str| vec![format!("push:{head}")];
        for completed in [false, true] {
            let marks = Marks::default();
            let probe = |head| head_probe(&marks, head);
            assert!(probe(Some("abc")).fires("simplify", "me/repo"));
            assert_eq!(probe(Some("abc")).items("simplify", "me/repo"), item("abc"));
            assert!(!probe(None).fires("simplify", "me/repo"));
            assert!(probe(None).items("simplify", "me/repo").is_empty());

            match completed {
                true => marks.answer("simplify", ForgeKind::Github, "me/repo", &item("abc")),
                false => marks.pass("simplify", ForgeKind::Github, "me/repo", &item("abc")),
            }
            assert!(!probe(Some("abc")).fires("simplify", "me/repo"));
            assert!(probe(Some("def")).fires("simplify", "me/repo"));
            // Asked for by name, the commit it already answered for will do.
            assert!(probe(Some("abc")).has_work("simplify", "me/repo"));
            assert!(!probe(None).has_work("simplify", "me/repo"));
            // Another repository's branch is another branch.
            assert!(!marks.passed("simplify", ForgeKind::Github, "me/other", "push:abc"));
        }
    }

    /// Only a `push` item is answered for by a turn that changed something;
    /// the rest of what it was shown fires again.
    #[test]
    fn a_completed_turn_answers_for_the_push_alone() {
        let marks = Marks::default();
        let shown = ["pr_conflict:12@abc".to_owned(), "push:abc".to_owned()];
        marks.answer("rebase", ForgeKind::Github, "me/repo", &shown);
        assert!(marks.passed("rebase", ForgeKind::Github, "me/repo", "push:abc"));
        assert!(!marks.passed("rebase", ForgeKind::Github, "me/repo", "pr_conflict:12@abc"));
        // And a later empty turn that was shown no head leaves it standing.
        marks.pass("rebase", ForgeKind::Github, "me/repo", &shown[..1]);
        assert!(marks.passed("rebase", ForgeKind::Github, "me/repo", "push:abc"));
        assert!(marks.passed("rebase", ForgeKind::Github, "me/repo", "pr_conflict:12@abc"));
    }

    /// The commits answered for outlive the process, since every repository
    /// would otherwise fire every `push` task once per restart. Nothing else
    /// passed on does: what is still on the forge fires once again.
    #[test]
    fn the_commits_answered_for_survive_a_restart() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("heads.json");
        let shown = ["pr_conflict:12@abc".to_owned(), "push:abc".to_owned()];
        let marks = Marks::load(path.clone());
        assert!(!marks.passed("simplify", ForgeKind::Gitea, "me/repo", "push:abc"));
        marks.pass("simplify", ForgeKind::Gitea, "me/repo", &shown);

        let marks = Marks::load(path.clone());
        assert!(marks.passed("simplify", ForgeKind::Gitea, "me/repo", "push:abc"));
        assert!(!marks.passed("simplify", ForgeKind::Gitea, "me/repo", "push:def"));
        assert!(!marks.passed(
            "simplify",
            ForgeKind::Gitea,
            "me/repo",
            "pr_conflict:12@abc"
        ));

        // A file that doesn't parse is an empty one.
        std::fs::write(&path, "not json").unwrap();
        let marks = Marks::load(path);
        assert!(!marks.passed("simplify", ForgeKind::Gitea, "me/repo", "push:abc"));
    }

    /// Nothing is passed on for another task, another repository, or a forge
    /// that merely shares the path.
    #[test]
    fn marks_are_scoped_to_one_task_and_repository() {
        let marks = Marks::default();
        let item = "pr_conflict:12@abc";
        marks.pass("rebase", ForgeKind::Github, "me/repo", &[item.to_owned()]);
        assert!(marks.passed("rebase", ForgeKind::Github, "me/repo", item));
        assert!(!marks.passed("review", ForgeKind::Github, "me/repo", item));
        assert!(!marks.passed("rebase", ForgeKind::Github, "me/other", item));
        assert!(!marks.passed("rebase", ForgeKind::Gitea, "me/repo", item));

        // A later empty turn's items replace the earlier one's.
        marks.pass("rebase", ForgeKind::Github, "me/repo", &[]);
        assert!(!marks.passed("rebase", ForgeKind::Github, "me/repo", item));
    }

    /// A turn asked for by name is held to nothing but there being something
    /// to act on: what the task passed on doesn't come into it, and a task
    /// the clock or the draw can start always has work.
    #[test]
    fn a_named_turn_needs_only_something_to_act_on() {
        let marks = Marks::default();
        let shown = key_probe(&marks, "rebase", Some(&["12@abc"])).items("rebase", "me/repo");
        marks.pass("rebase", ForgeKind::Github, "me/repo", &shown);
        let probe = key_probe(&marks, "rebase", Some(&["12@abc"]));
        assert!(!probe.fires("rebase", "me/repo"));
        assert!(probe.has_work("rebase", "me/repo"));
        assert!(!key_probe(&marks, "rebase", Some(&[])).has_work("rebase", "me/repo"));
        assert!(!key_probe(&marks, "rebase", None).has_work("rebase", "me/repo"));
    }

    /// A task nothing on the forge triggers is answered for without any
    /// forge lookup.
    #[test]
    fn a_task_without_forge_triggers_needs_no_forge_lookup() {
        let marks = Marks::default();
        let probe = Probe::new(&marks, &GITHUB);
        for task in ["docs", "bump", "roleplay"] {
            assert!(!probe.fires(task, "me/repo"), "{task}");
            assert!(probe.has_work(task, "me/repo"), "{task}");
            assert!(probe.items(task, "me/repo").is_empty(), "{task}");
        }
        assert!(probe.unread.get().is_none());
        assert!(probe.listings.borrow().is_empty());
        assert!(probe.conflicts.borrow().is_empty());
        assert!(probe.reviews.borrow().is_empty());
        assert!(probe.issues.borrow().is_empty());
        assert!(probe.heads.borrow().is_empty());
    }

    /// Who had the last word on an issue is asked once per `updated_at`: the
    /// same stamp is answered from memory, a moved one (a new comment) is
    /// asked again, and a failed read is neither remembered nor fatal to the
    /// next attempt.
    #[test]
    fn last_words_are_asked_once_per_issue_revision() {
        let marks = Marks::default();
        let issue = |updated: &str| serde_json::json!({"number": 7, "updated_at": updated});
        let asked = std::cell::Cell::new(0);
        let ask = |who: &str| {
            asked.set(asked.get() + 1);
            Ok(who.to_owned())
        };
        let word = |updated, who| {
            marks
                .last_word(ForgeKind::Gitea, "me/repo", &issue(updated), || ask(who))
                .unwrap()
        };
        assert_eq!(word("t1", "alice"), "alice");
        assert_eq!(word("t1", "bot"), "alice");
        assert_eq!(asked.get(), 1);
        assert_eq!(word("t2", "bot"), "bot");
        assert_eq!(asked.get(), 2);
        // Another repository's issue 7 is another issue.
        let other = marks.last_word(ForgeKind::Gitea, "me/other", &issue("t2"), || ask("carol"));
        assert_eq!(other.unwrap(), "carol");

        let failed = marks.last_word(ForgeKind::Gitea, "me/repo", &issue("t3"), || {
            anyhow::bail!("unreachable forge")
        });
        assert!(failed.is_err());
        assert_eq!(word("t3", "dave"), "dave");
    }
}
