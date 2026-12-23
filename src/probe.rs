//! What the forge shows the chooser about each repository: the unread
//! notification threads on its PRs and issues, the PRs the bot is asked to
//! review, the bot's own PRs that conflict with their base, the issues owed
//! an answer, and when the default branch last moved. Each is read off the
//! forge once per reading and named as an item with a version — a thread
//! and its stamp, a PR and its head commit, an issue and when it last moved
//! — so the chooser can tell what is new from what an earlier turn has
//! already looked at.
//!
//! A turn that found nothing to do has passed on everything its repository
//! showed when it started, so the chooser is told those items were looked
//! at by that task and came to nothing, until they move. A turn that
//! changed something passes on nothing: what it handled leaves the listings
//! on its own. What each pair has passed on is held in memory only, so a
//! restart shows every item as new again.
//!
//! The default branch is shown by when its newest commit was made, which
//! the chooser compares with each pair's last turn in the ledger: nothing
//! about it needs remembering here.

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Mutex;

use anyhow::{Context, Result};
use tracing::warn;

use crate::config::{Forge, ForgeKind};
use crate::events::{Subject, Thread};
use crate::precheck::{conflicting_prs, review_requests};

/// What each pair has passed on, and who had the last word on each issue,
/// for the life of the process.
#[derive(Default)]
pub struct Marks {
    /// The items a task's last empty turn on a repository was shown, keyed
    /// as the ledger keys its pairs.
    passed: Mutex<BTreeMap<String, BTreeSet<String>>>,
    /// Who had the last word on each issue probed, keyed by forge,
    /// repository and issue number, with the `updated_at` the answer was
    /// read at. A comment moves `updated_at`, so an answer for the same
    /// stamp still stands, and a reading pays one request per issue that
    /// moved rather than one per issue with comments every time.
    last_words: Mutex<BTreeMap<String, (String, String)>>,
}

impl Marks {
    /// Note that a turn of the task found nothing to do on the repository
    /// with `items` in front of it. They replace what was noted before: an
    /// item that has since left the forge can't come back unchanged.
    pub fn pass(&self, task: &str, forge: ForgeKind, repo: &str, items: &[String]) {
        let key = crate::ledger::key(task, forge, repo);
        let mut passed = crate::sync::lock(&self.passed);
        match items.is_empty() {
            true => passed.remove(&key),
            false => passed.insert(key, items.iter().cloned().collect()),
        };
    }

    /// Which of `items` the task's last empty turn on the repository was
    /// shown too.
    pub fn passed(
        &self,
        task: &str,
        forge: ForgeKind,
        repo: &str,
        items: &[String],
    ) -> Vec<String> {
        let key = crate::ledger::key(task, forge, repo);
        let passed = crate::sync::lock(&self.passed);
        let Some(passed) = passed.get(&key) else {
            return Vec::new();
        };
        items
            .iter()
            .filter(|item| passed.contains(*item))
            .cloned()
            .collect()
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

/// One repository as the forge shows it at one reading. A listing that
/// couldn't be read shows nothing: the failure is logged where it is
/// fetched, and an event nobody saw is no reason for a turn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    /// The unread notification threads about one of its PRs or issues.
    pub threads: Vec<Thread>,
    /// The open PRs the bot is a pending requested reviewer on, as
    /// `number@head` keys.
    pub reviews: Vec<String>,
    /// The bot's own open PRs that conflict with their base, likewise.
    pub conflicts: Vec<String>,
    /// The open issues whose last word isn't the bot's, not assigned to it,
    /// as `number@updated_at` keys.
    pub issues: Vec<String>,
    /// When the default branch's newest commit was made, in epoch seconds.
    pub moved: Option<u64>,
}

impl State {
    /// Everything the reading shows, each item named by its kind and
    /// versioned by whatever moves when it is news again: what a turn that
    /// comes up empty passes on.
    pub fn items(&self) -> Vec<String> {
        let threads = self
            .threads
            .iter()
            .map(|thread| format!("thread:{}@{}", thread.id, thread.stamp));
        let keyed = [
            ("review", &self.reviews),
            ("conflict", &self.conflicts),
            ("issue", &self.issues),
        ]
        .into_iter()
        .flat_map(|(kind, keys)| keys.iter().map(move |key| format!("{kind}:{key}")));
        threads.chain(keyed).collect()
    }
}

/// One repository's item keys, as `precheck::conflicting_prs`,
/// `precheck::review_requests` and `precheck::untriaged_issues` spell them.
type Keys = Vec<String>;

/// One page of a repository's open PRs, as `precheck::open_prs` fetched it,
/// shared rather than copied out to each set of keys read off it.
type OpenPrs = Rc<Vec<serde_json::Value>>;

/// What the forge shows at one reading: its notification feed, and per
/// repository the open-PR listing with the conflicting PRs and pending
/// review requests read off it, the issues owed an answer, and when the
/// default branch last moved. Each is fetched at most once and answers for
/// everything the reading asks after it. A probe lives for one reading on
/// one thread, and a reading is over one forge.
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
    /// When the default branch's newest commit was made, if it has one.
    moved: RefCell<BTreeMap<String, Option<Option<u64>>>>,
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
            moved: RefCell::default(),
        }
    }

    /// Which of `items`, read off the repository, the task's last empty
    /// turn there was shown too.
    pub fn passed(&self, task: &str, repo: &str, items: &[String]) -> Vec<String> {
        self.marks.passed(task, self.forge.kind, repo, items)
    }

    /// Everything the forge shows about the repository.
    pub fn state(&self, repo: &str) -> State {
        State {
            threads: self.threads(repo),
            reviews: self.pr_keys(true, repo).unwrap_or_default(),
            conflicts: self.pr_keys(false, repo).unwrap_or_default(),
            issues: self.issue_keys(repo).unwrap_or_default(),
            moved: self.moved(repo),
        }
    }

    /// The repository's unread threads about a PR or an issue, off a feed
    /// read once per reading; none when the feed couldn't be read.
    pub fn threads(&self, repo: &str) -> Vec<Thread> {
        self.unread
            .get_or_init(|| {
                logged(crate::events::unread(self.forge).with_context(|| {
                    format!("failed to read {}'s activity feed", self.forge.kind.name())
                }))
            })
            .as_ref()
            .and_then(|feed| feed.get(repo))
            .into_iter()
            .flatten()
            .filter(|thread| thread.subject != Subject::Other)
            .cloned()
            .collect()
    }

    /// The PR keys read off the repository's open-PR page — the ones the
    /// bot is asked to review, or with `reviews` false its own conflicting
    /// PRs —
    /// answered once per repository and remembered for the rest of the
    /// reading. `None` when either the page or the keys couldn't be read.
    ///
    /// The page is read once per repository too, and shared by both sets.
    /// An unreadable page is logged where it is fetched, and only there.
    fn pr_keys(&self, reviews: bool, repo: &str) -> Option<Keys> {
        let (memo, what, read): (_, _, fn(&Forge, &str, &_) -> _) = match reviews {
            true => (&self.reviews, "review requests", review_requests),
            false => (&self.conflicts, "conflicting PRs", conflicting_prs),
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
    /// reading. `None` when the listing or a comment page couldn't be read.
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

    /// When the repository's default branch last moved, read once per
    /// reading. `None` when it couldn't be read, or the repository has no
    /// commit yet.
    fn moved(&self, repo: &str) -> Option<u64> {
        once(&self.moved, repo, || {
            crate::precheck::head_moved(self.forge, repo)
                .with_context(|| format!("failed to read {repo}'s default branch"))
        })
        .flatten()
    }

    /// The repository's page of open PRs, fetched once per reading and
    /// shared by everything read off it.
    fn open_prs(&self, repo: &str) -> Option<OpenPrs> {
        once(&self.listings, repo, || {
            crate::precheck::open_prs(self.forge, repo)
                .map(Rc::new)
                .with_context(|| format!("failed to list {repo}'s open PRs"))
        })
    }
}

/// Ask the forge for one repository's worth of state at most once per
/// reading, handing every later caller the same answer — a failure
/// included, since a listing the forge just refused is not worth re-asking
/// straight away.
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
    use super::*;

    /// The forge every probe below draws on.
    static GITHUB: std::sync::LazyLock<Forge> =
        std::sync::LazyLock::new(|| Forge::test(ForgeKind::Github, "https://github.com"));

    fn thread(id: &str, stamp: &str, subject: Subject) -> Thread {
        Thread {
            id: id.into(),
            stamp: stamp.into(),
            subject,
            number: None,
            title: String::new(),
        }
    }

    /// A probe with every reading of `me/repo` already answered, so the
    /// tests never reach for a forge. `None` is a feed that couldn't be
    /// read.
    fn probe<'a>(marks: &'a Marks, feed: Option<&[(&str, Thread)]>) -> Probe<'a> {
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
        for memo in [&probe.reviews, &probe.conflicts, &probe.issues] {
            memo.borrow_mut().insert("me/repo".into(), None);
        }
        probe.moved.borrow_mut().insert("me/repo".into(), None);
        probe
    }

    /// A repository shows its unread threads about PRs and issues, and none
    /// of the rest of what the feed carries, nor another repository's.
    #[test]
    fn a_repository_shows_its_own_pr_and_issue_threads() {
        let marks = Marks::default();
        let feed = [
            ("me/repo", thread("1", "t1", Subject::Pr)),
            ("me/repo", thread("2", "t2", Subject::Issue)),
            ("me/repo", thread("3", "t3", Subject::Other)),
            ("me/other", thread("4", "t4", Subject::Pr)),
        ];
        let state = probe(&marks, Some(&feed)).state("me/repo");
        assert_eq!(
            state.threads,
            [
                thread("1", "t1", Subject::Pr),
                thread("2", "t2", Subject::Issue)
            ]
        );
        assert_eq!(state.items(), ["thread:1@t1", "thread:2@t2"]);
        // A feed that couldn't be read announced nothing.
        assert_eq!(probe(&marks, None).state("me/repo"), State::default());
    }

    /// Every kind of item is named by its kind and its version, so the
    /// same PR asked about for review and in conflict is two items.
    #[test]
    fn items_name_their_kind_and_version() {
        let state = State {
            threads: vec![thread("9", "t9", Subject::Pr)],
            reviews: vec!["4@abc".into()],
            conflicts: vec!["4@abc".into()],
            issues: vec!["7@t7".into()],
            moved: Some(10),
        };
        assert_eq!(
            state.items(),
            [
                "thread:9@t9",
                "review:4@abc",
                "conflict:4@abc",
                "issue:7@t7"
            ]
        );
    }

    /// What a pair passed on is what its last empty turn was shown, for
    /// that pair alone, and what it was shown since replaces it.
    #[test]
    fn passed_on_items_are_one_pairs_last_empty_reading() {
        let marks = Marks::default();
        let shown = ["review:4@abc".to_owned(), "issue:7@t7".to_owned()];
        marks.pass("review", ForgeKind::Github, "me/repo", &shown);

        let now = ["review:4@abc".to_owned(), "review:5@def".to_owned()];
        assert_eq!(
            marks.passed("review", ForgeKind::Github, "me/repo", &now),
            ["review:4@abc"]
        );
        // A force-push moves the head, which is news.
        let moved = ["review:4@fff".to_owned()];
        assert!(
            marks
                .passed("review", ForgeKind::Github, "me/repo", &moved)
                .is_empty()
        );
        for (task, kind, repo) in [
            ("triage", ForgeKind::Github, "me/repo"),
            ("review", ForgeKind::Github, "me/other"),
            ("review", ForgeKind::Gitea, "me/repo"),
        ] {
            assert!(
                marks.passed(task, kind, repo, &now).is_empty(),
                "{task} {repo}"
            );
        }

        marks.pass("review", ForgeKind::Github, "me/repo", &[]);
        assert!(
            marks
                .passed("review", ForgeKind::Github, "me/repo", &now)
                .is_empty()
        );
    }

    /// A reading asks the forge about each repository once, however often
    /// it is asked after it.
    #[test]
    fn a_reading_is_memoized_per_repository() {
        let marks = Marks::default();
        let probe = probe(&marks, Some(&[]));
        probe
            .reviews
            .borrow_mut()
            .insert("me/repo".into(), Some(vec!["1@a".into()]));
        assert_eq!(probe.state("me/repo").reviews, ["1@a"]);
        assert_eq!(probe.state("me/repo").reviews, ["1@a"]);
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
