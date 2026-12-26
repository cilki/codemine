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

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use anyhow::{Context, Result};
use tracing::warn;

use crate::config::{Forge, ForgeKind};
use crate::events::{Subject, Thread};
use crate::precheck::{
    conflicting_prs, head_moved, last_word, open_issues, open_prs, review_requests,
    untriaged_issues,
};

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
        let number = crate::precheck::number(issue);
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

/// What the forge shows at one reading. A probe lives for one reading on one
/// thread, and a reading is over one forge.
pub struct Probe<'a> {
    marks: &'a Marks,
    forge: &'a Forge,
    /// The feed is account-wide, so one read answers for every repository.
    unread: OnceCell<BTreeMap<String, Vec<Thread>>>,
}

impl<'a> Probe<'a> {
    pub fn new(marks: &'a Marks, forge: &'a Forge) -> Probe<'a> {
        Probe {
            marks,
            forge,
            unread: OnceCell::new(),
        }
    }

    /// Which of `items`, read off the repository, the task's last empty
    /// turn there was shown too.
    pub fn passed(&self, task: &str, repo: &str, items: &[String]) -> Vec<String> {
        self.marks.passed(task, self.forge.kind, repo, items)
    }

    /// Everything the forge shows about the repository, read now but for the
    /// feed.
    pub fn state(&self, repo: &str) -> State {
        let forge = self.forge;
        // One page answers for both the review requests and the conflicts.
        let prs = logged(open_prs(forge, repo), repo, "open PRs");
        let issues = open_issues(forge, repo).and_then(|open| {
            untriaged_issues(forge, &open, |issue| {
                self.marks
                    .last_word(forge.kind, repo, issue, || last_word(forge, repo, issue))
            })
        });
        State {
            threads: self.threads(repo),
            reviews: logged(review_requests(forge, repo, &prs), repo, "review requests"),
            conflicts: logged(conflicting_prs(forge, repo, &prs), repo, "conflicting PRs"),
            issues: logged(issues, repo, "untriaged issues"),
            moved: logged(head_moved(forge, repo), repo, "default branch"),
        }
    }

    /// The repository's unread threads about a PR or an issue, off a feed
    /// read once per reading; none when the feed couldn't be read.
    pub fn threads(&self, repo: &str) -> Vec<Thread> {
        self.unread
            .get_or_init(|| {
                let feed = crate::events::unread(self.forge);
                logged(feed, self.forge.kind.name(), "activity feed")
            })
            .get(repo)
            .into_iter()
            .flatten()
            .filter(|thread| thread.subject != Subject::Other)
            .cloned()
            .collect()
    }
}

/// A forge read's answer, or nothing with the failure logged.
fn logged<V: Default>(answer: Result<V>, whose: &str, what: &str) -> V {
    answer
        .with_context(|| format!("failed to read {whose}'s {what}"))
        .inspect_err(|err| warn!("{err:#}"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(id: &str, stamp: &str, subject: Subject) -> Thread {
        Thread {
            id: id.into(),
            stamp: stamp.into(),
            subject,
            number: None,
            title: String::new(),
        }
    }

    /// A repository shows its unread threads about PRs and issues, and none
    /// of the rest of what the feed carries, nor another repository's.
    #[test]
    fn a_repository_shows_its_own_pr_and_issue_threads() {
        let (marks, forge) = (
            Marks::default(),
            Forge::test(ForgeKind::Github, "https://github.com"),
        );
        let probe = Probe::new(&marks, &forge);
        let own = [
            thread("1", "t1", Subject::Pr),
            thread("2", "t2", Subject::Issue),
        ];
        let mut listed = own.to_vec();
        listed.push(thread("3", "t3", Subject::Other));
        let feed = [
            ("me/repo".to_owned(), listed),
            ("me/other".to_owned(), vec![thread("4", "t4", Subject::Pr)]),
        ];
        probe.unread.set(feed.into()).unwrap();
        assert_eq!(probe.threads("me/repo"), own);
        assert!(probe.threads("me/quiet").is_empty());
    }

    /// A repository's state costs one page of PRs, one of issues and one
    /// commit, and the feed is read once for all of them. A listing the
    /// forge refuses shows nothing and leaves the others standing.
    #[test]
    fn a_reading_asks_for_each_listing_once_and_survives_a_refusal() {
        let prs = r#"[
            {"number": 4, "user": {"login": "bot"}, "mergeable": false,
             "requested_reviewers": [{"login": "bot"}], "head": {"sha": "abc"}}
        ]"#;
        let issues = r#"[
            {"number": 7, "updated_at": "t7", "comments": 0, "user": {"login": "alice"}}
        ]"#;
        let feed = r#"[
            {"id": 9, "repository": {"full_name": "me/other"}, "updated_at": "t9",
             "subject": {"type": "Pull", "state": "open"}}
        ]"#;
        let (url, requests) = crate::precheck::tests::serve(vec![
            ("200 OK", prs),
            ("200 OK", issues),
            ("200 OK", feed),
            ("200 OK", "[]"),
            ("500 Internal Server Error", "{}"),
            ("200 OK", issues),
            ("500 Internal Server Error", "{}"),
        ]);
        let forge = Forge {
            login: "bot".into(),
            ..Forge::test(ForgeKind::Gitea, &url)
        };
        let marks = Marks::default();
        let probe = Probe::new(&marks, &forge);
        assert_eq!(
            probe.state("me/repo").items(),
            ["review:4@abc", "conflict:4@abc", "issue:7@t7"]
        );
        let other = probe.state("me/other");
        assert_eq!(other.items(), ["thread:9@t9", "issue:7@t7"]);
        assert_eq!(other.moved, None);
        assert_eq!(requests.join().unwrap().len(), 7);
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
