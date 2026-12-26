//! The 👀 reaction: left on a comment whose command was taken (see
//! `commands`), and shown on a PR or issue for as long as a turn that a
//! notification about it set off is running.

use std::collections::BTreeSet;

use anyhow::Result;
use reqwest::Method;
use tracing::warn;

use crate::config::{Forge, ForgeKind};
use crate::events::{Focus, Thread};
use crate::precheck::forge_call;

/// The reaction's name, which every forge spells the same.
pub const EYES: &str = "eyes";

/// Add the reaction at `path`, the API path of a comment's, PR's or issue's
/// reactions (GitLab: award emoji), and hand back the forge's answer.
pub fn react(forge: &Forge, path: &str) -> Result<Vec<u8>> {
    let field = match forge.kind {
        ForgeKind::Gitlab => "name",
        _ => "content",
    };
    forge_call(forge, Method::POST, path, path, path, &[(field, EYES)])
}

/// The reactions that say a turn is working on something, removed when this
/// is dropped, so however the turn ends. Best-effort both ways: a failure is
/// logged and costs the turn nothing.
pub struct Working<'a> {
    forge: &'a Forge,
    /// The API path each reaction is deleted at.
    added: Vec<String>,
}

impl<'a> Working<'a> {
    /// React to what a turn on `repo` was set off by: the PRs and issues its
    /// notification `threads` are about, and the one the comment in `focus`
    /// was made on. A turn with neither reacts to nothing.
    ///
    /// Nor does any turn on GitLab. A reaction there marks the bot's to-do
    /// items on the issue or merge request as done, and the pending to-do is
    /// what gives a turn that fails another try.
    pub fn on(
        forge: &'a Forge,
        repo: &str,
        threads: &[Thread],
        focus: Option<&Focus>,
    ) -> Working<'a> {
        let mut working = Working {
            forge,
            added: Vec::new(),
        };
        if forge.kind == ForgeKind::Gitlab {
            return working;
        }
        let numbers: BTreeSet<u64> = threads
            .iter()
            .filter_map(|thread| thread.number)
            .chain(focus.and_then(|focus| commented_on(&focus.url)))
            .collect();
        for number in numbers {
            // PRs are reacted to as issues on both forges.
            let path = format!("repos/{repo}/issues/{number}/reactions");
            match react(forge, &path) {
                Ok(answer) => working.added.extend(delete_path(forge.kind, path, &answer)),
                Err(err) => warn!("failed to react to {repo}#{number}: {err:#}"),
            }
        }
        working
    }
}

impl Drop for Working<'_> {
    fn drop(&mut self) {
        for path in &self.added {
            // GitHub's path names the reaction and takes no parameter.
            let fields: &[_] = match self.forge.kind {
                ForgeKind::Gitea => &[("content", EYES)],
                _ => &[],
            };
            if let Err(err) = forge_call(self.forge, Method::DELETE, path, path, path, fields) {
                warn!("failed to remove the reaction at {path}: {err:#}");
            }
        }
    }
}

/// Where the reaction just added at `path` is deleted: the same path on
/// Gitea, which goes by the reaction's name, and on GitHub the reaction's
/// own, by the id in the forge's `answer`.
fn delete_path(kind: ForgeKind, path: String, answer: &[u8]) -> Option<String> {
    if kind == ForgeKind::Gitea {
        return Some(path);
    }
    let answer: serde_json::Value = serde_json::from_slice(answer).unwrap_or_default();
    let Some(id) = answer["id"].as_u64() else {
        warn!("the reaction added at {path} has no id, so it will stay");
        return None;
    };
    Some(format!("{path}/{id}"))
}

/// The number of the PR or issue a comment was made on, off the comment's
/// page URL (`…/issues/3#issuecomment-9`).
fn commented_on(url: &str) -> Option<u64> {
    let (page, _) = url.split_once('#')?;
    page.rsplit('/').next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Subject;
    use crate::precheck::tests::serve;

    fn thread(number: Option<u64>) -> Thread {
        Thread {
            id: "1".into(),
            stamp: "t1".into(),
            subject: Subject::Issue,
            number,
            title: String::new(),
        }
    }

    fn focus(url: &str) -> Focus {
        Focus {
            author: "me".into(),
            url: url.into(),
            text: String::new(),
        }
    }

    /// Each PR and issue is reacted to once, and only what was added is
    /// removed when the turn is over: not the one the forge refused.
    #[test]
    fn a_reaction_lasts_as_long_as_the_turn() {
        let (url, requests) = serve(vec![
            ("201 Created", "{}"),
            ("403 Forbidden", "{}"),
            ("200 OK", ""),
        ]);
        let forge = Forge::test(ForgeKind::Gitea, &url);
        let asked = focus("https://git.example.com/me/repo/pulls/7#issuecomment-9");
        let threads = [thread(Some(7)), thread(Some(8)), thread(None)];
        let working = Working::on(&forge, "me/repo", &threads, Some(&asked));
        assert_eq!(working.added, ["repos/me/repo/issues/7/reactions"]);
        drop(working);

        let requests = requests.join().unwrap();
        for (request, line) in requests.iter().zip([
            "POST /api/v1/repos/me/repo/issues/7/reactions HTTP/1.1",
            "POST /api/v1/repos/me/repo/issues/8/reactions HTTP/1.1",
            "DELETE /api/v1/repos/me/repo/issues/7/reactions HTTP/1.1",
        ]) {
            assert!(request.starts_with(line), "{request}");
            assert!(request.ends_with(r#"{"content":"eyes"}"#), "{request}");
        }
    }

    /// Nothing listens at the forge's address, so a request would fail; none
    /// is made for a turn no notification set off, nor on GitLab.
    #[test]
    fn some_turns_react_to_nothing() {
        let gitea = Forge::test(ForgeKind::Gitea, "http://127.0.0.1:1");
        assert!(Working::on(&gitea, "me/repo", &[], None).added.is_empty());
        let gitlab = Forge::test(ForgeKind::Gitlab, "http://127.0.0.1:1");
        let threads = [thread(Some(7))];
        assert!(
            Working::on(&gitlab, "me/repo", &threads, None)
                .added
                .is_empty()
        );
    }

    #[test]
    fn a_github_reaction_is_deleted_by_its_id() {
        let path = || "repos/o/r/issues/7/reactions".to_owned();
        assert_eq!(
            delete_path(ForgeKind::Github, path(), br#"{"id": 42}"#).as_deref(),
            Some("repos/o/r/issues/7/reactions/42")
        );
        assert_eq!(delete_path(ForgeKind::Github, path(), b"{}"), None);
        assert_eq!(delete_path(ForgeKind::Gitea, path(), b""), Some(path()));
    }

    #[test]
    fn a_comments_url_names_what_it_was_made_on() {
        for url in [
            "https://git.example.com/o/r/issues/3#issuecomment-9",
            "https://git.example.com/o/r/pulls/3#issuecomment-9",
            "https://github.com/o/r/pull/3#issuecomment-9",
        ] {
            assert_eq!(commented_on(url), Some(3), "{url}");
        }
        assert_eq!(commented_on("https://github.com/o/r"), None);
        assert_eq!(commented_on(""), None);
    }
}
