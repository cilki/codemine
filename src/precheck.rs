//! The forge reads behind the chooser's picture of each repository — cheap
//! answers to whether anything is waiting there, so the runner can tell
//! before burning an agent session discovering it — and the rest of what
//! the runner asks the forge directly: what a turn opened, what became of
//! it, its receipt, and the branch it leaves behind.

use std::process::Command;

use anyhow::{Context, Result, bail};
use reqwest::Method;

use crate::config::{Forge, ForgeKind};

/// Open PRs examined per repository; the bot's own open PRs, and the ones it
/// is asked to review, fit well inside one page.
pub const PR_LIMIT: usize = 20;

/// One GET against a forge's API, through whichever CLI speaks it: `tea` has
/// no generic api subcommand so Gitea goes over HTTP, while gh and glab
/// share the same `api` shape. Each forge spells the same question its own
/// way, so the caller gives all three paths and only its forge's is used.
pub fn forge_json(
    forge: &Forge,
    gitea: &str,
    github: &str,
    gitlab: &str,
) -> Result<serde_json::Value> {
    let body = forge_call(forge, Method::GET, gitea, github, gitlab, &[])?;
    serde_json::from_slice(&body)
        .with_context(|| format!("{} api returned unexpected output", forge.kind.name()))
}

/// The body of one request against a forge's API, through whichever
/// transport speaks it; only the forge's own path is used. `fields` are the
/// request's string parameters: a JSON object on Gitea, `-f` fields to gh
/// and glab.
pub fn forge_call(
    forge: &Forge,
    method: Method,
    gitea: &str,
    github: &str,
    gitlab: &str,
    fields: &[(&str, &str)],
) -> Result<Vec<u8>> {
    match forge.kind {
        ForgeKind::Gitea => gitea_call(forge, method, gitea, fields),
        ForgeKind::Github => api_call(forge, "gh", method, github, fields),
        ForgeKind::Gitlab => api_call(forge, "glab", method, gitlab, fields),
    }
}

/// One page of a forge listing, through [`forge_json`]. An answer that isn't
/// an array is an error, so every caller fails closed on it instead of
/// reading it as an empty page.
pub fn forge_rows(
    forge: &Forge,
    gitea: &str,
    github: &str,
    gitlab: &str,
) -> Result<Vec<serde_json::Value>> {
    match forge_json(forge, gitea, github, gitlab)? {
        serde_json::Value::Array(rows) => Ok(rows),
        _ => bail!(
            "{} returned something other than a listing",
            forge.kind.name()
        ),
    }
}

/// GitLab identifies a project by its URL-encoded path.
pub fn project(repo: &str) -> String {
    crate::http::encode(repo, false)
}

/// The resolved login of the bot's account. Unresolved is an error rather
/// than an empty string: it would silently match no author and no reviewer
/// at all, where bailing routes through the callers' fail-closed arm.
fn login(forge: &Forge) -> Result<&str> {
    match forge.login.as_str() {
        "" => bail!("the {} login is unresolved", forge.kind.name()),
        login => Ok(login),
    }
}

/// When the repository's default branch last moved, in epoch seconds: the
/// date its newest commit was committed, which a push, a merge or a rebase
/// sets to when it happened. One request, for one row of the commit
/// listing. None for a repository with no commit yet.
pub fn head_moved(forge: &Forge, repo: &str) -> Result<Option<u64>> {
    let commits = forge_rows(
        forge,
        &format!("repos/{repo}/commits?limit=1&stat=false&verification=false&files=false"),
        &format!("repos/{repo}/commits?per_page=1"),
        &format!("projects/{}/repository/commits?per_page=1", project(repo)),
    )?;
    let Some(first) = commits.first() else {
        return Ok(None);
    };
    commit_date(first)
        .map(Some)
        .context("the newest commit names no date")
}

/// When a commit-listing row was committed, under each forge's spelling:
/// `commit.committer.date` on Gitea and GitHub, `committed_date` on GitLab.
fn commit_date(commit: &serde_json::Value) -> Option<u64> {
    commit["commit"]["committer"]["date"]
        .as_str()
        .or_else(|| commit["committed_date"].as_str())
        .and_then(crate::deliveries::parse_rfc3339)
}

/// One page of the repository's open PRs, as every forge spells that listing.
/// Both PR probes read this same page — `rebase` looks through it for the
/// bot's own conflicting PRs, `review` for the ones it has been asked
/// about — so a reading fetches it once per repository and answers both
/// questions off it rather than making the identical request twice.
///
/// An unresolved login is an error rather than an empty page, as is a
/// listing that isn't an array: a forge that answered with something else
/// never said the bot has nothing waiting.
pub fn open_prs(forge: &Forge, repo: &str) -> Result<Vec<serde_json::Value>> {
    login(forge)?;
    forge_rows(
        forge,
        // Gitea's listing carries `mergeable`, which also reads false while
        // its conflict check is still running and for draft PRs; the worst
        // case is one dispatched turn, which then passes on the PR until its
        // branch moves.
        &format!("repos/{repo}/pulls?state=open&limit={PR_LIMIT}"),
        &format!("repos/{repo}/pulls?state=open&per_page={PR_LIMIT}"),
        // The listing's `has_conflicts` is GitLab's cached merge status; the
        // recheck parameter schedules an async refresh so a stale answer
        // heals by the next probe. GitLab could also narrow the listing to
        // MRs the bot is a reviewer on, but that would be a second page for
        // the same repository: `requested_from` reads the `reviewers` this
        // one already carries.
        &format!(
            "projects/{}/merge_requests?state=opened&per_page={PR_LIMIT}&with_merge_status_recheck=true",
            project(repo)
        ),
    )
}

/// The bot's open PRs that conflict with their base branch, as sorted
/// `number@head-sha` keys, read off the page [`open_prs`] fetched. A branch
/// that is merely behind but merges cleanly doesn't count: there is nothing a
/// rebase turn would have to resolve. The chooser is shown these as the
/// repository's conflicts: a conflict appearing adds a key, and a push to the branch moves
/// one.
pub fn conflicting_prs(
    forge: &Forge,
    repo: &str,
    open: &[serde_json::Value],
) -> Result<Vec<String>> {
    let mut keys = Vec::new();
    for pr in open.iter().filter(|pr| authored_by(pr, &forge.login)) {
        // GitHub's listing is the one that carries no mergeability, so each
        // of the bot's PRs costs a GET of its own. That GET both reads
        // mergeability and triggers GitHub's lazy computation of it, so a
        // null (still computing) answer reads as not conflicting and a later
        // probe sees the computed value. The other two forges answer out of
        // the listing entry itself.
        let fetched = match forge.kind {
            ForgeKind::Github => match pr["number"].as_u64() {
                Some(number) => {
                    let path = format!("repos/{repo}/pulls/{number}");
                    Some(forge_json(forge, &path, &path, &path)?)
                }
                // A listed PR with no number can't be fetched or keyed, so
                // it is dropped here as `pr_key` would have dropped it.
                None => continue,
            },
            _ => None,
        };
        let pr = fetched.as_ref().unwrap_or(pr);
        if conflicting(pr) {
            keys.extend(pr_key(pr));
        }
    }
    // Listing order isn't stable across fetches.
    keys.sort();
    Ok(keys)
}

/// The open PRs on which the bot is a pending requested reviewer, as sorted
/// `number@head-sha` keys, read off the same page [`open_prs`] fetched. Who
/// authored the PR doesn't come into it: a request on one of the bot's own
/// PRs is as much work as any other. The chooser is shown these as the
/// repository's review requests: submitting the review clears the request, and a push to the
/// branch moves the key.
pub fn review_requests(
    forge: &Forge,
    repo: &str,
    open: &[serde_json::Value],
) -> Result<Vec<String>> {
    let mut keys = Vec::new();
    for pr in open.iter().filter(|pr| requested_from(pr, &forge.login)) {
        // Gitea and GitHub drop the bot from `requested_reviewers` once it
        // submits, so the listing alone says whether a review is owed.
        // GitLab keeps the reviewer and tracks a state per reviewer instead,
        // which `/request_review` resets to `unreviewed` and a submitted
        // review moves off it — one GET per candidate reads it.
        if forge.kind == ForgeKind::Gitlab {
            let Some(iid) = pr["iid"].as_u64() else {
                continue;
            };
            let path = format!("projects/{}/merge_requests/{iid}/reviewers", project(repo));
            if !unreviewed_by(&forge_json(forge, &path, &path, &path)?, &forge.login) {
                continue;
            }
        }
        keys.extend(pr_key(pr));
    }
    keys.sort();
    Ok(keys)
}

/// Open issues examined per repository by `triage`'s probe. A backlog past
/// one page is still the agent's to find; the probe only has to tell
/// whether anything is waiting.
pub const ISSUE_LIMIT: usize = 50;

/// One page of the repository's open issues, oldest first where the forge
/// can sort them (Gitea's listing can't, and answers newest first). Gitea's
/// and GitHub's issue listings hold PRs too; those are dropped here.
pub fn open_issues(forge: &Forge, repo: &str) -> Result<Vec<serde_json::Value>> {
    login(forge)?;
    let rows = forge_rows(
        forge,
        &format!("repos/{repo}/issues?state=open&type=issues&limit={ISSUE_LIMIT}"),
        &format!(
            "repos/{repo}/issues?state=open&sort=created&direction=asc&per_page={ISSUE_LIMIT}"
        ),
        &format!(
            "projects/{}/issues?state=opened&order_by=created_at&sort=asc&per_page={ISSUE_LIMIT}",
            project(repo)
        ),
    )?;
    Ok(rows.into_iter().filter(|row| !is_pr(row)).collect())
}

/// Whether an issue-listing row is a PR: Gitea and GitHub mark one with a
/// `pull_request` object, which Gitea writes as null on a plain issue.
fn is_pr(row: &serde_json::Value) -> bool {
    row.get("pull_request").is_some_and(|pr| !pr.is_null())
}

/// The open issues `triage` owes an answer, as sorted `number@updated_at`
/// keys, read off the page [`open_issues`] fetched. An issue is owed one
/// when the last word on it — its newest comment, or the issue itself when
/// nobody has commented — isn't the bot's, whoever filed it. Issues assigned
/// to the bot are left out: those are `respond`'s. `last_word` names who had
/// the last word on an issue; the caller remembers its answers, since each
/// can cost a request.
///
/// The chooser is shown these as the issues owed an answer: a new issue adds a key, a
/// new comment or an edit moves `updated_at`, and the bot's own answer drops
/// the issue out.
pub fn untriaged_issues(
    forge: &Forge,
    open: &[serde_json::Value],
    mut last_word: impl FnMut(&serde_json::Value) -> Result<String>,
) -> Result<Vec<String>> {
    let login = login(forge)?;
    let mut keys = Vec::new();
    for issue in open {
        if assigned_to(issue, login) {
            continue;
        }
        let Some(key) = issue_key(issue) else {
            continue;
        };
        if last_word(issue)? != login {
            keys.push(key);
        }
    }
    keys.sort();
    Ok(keys)
}

/// Who had the last word on one of the repository's issues: the author of
/// its newest comment, or the issue's own author when it has no comments.
/// One request for an issue with comments, none for one without. GitLab's
/// system notes (label changes, mentions) aren't anybody's word and are
/// skipped.
pub fn last_word(forge: &Forge, repo: &str, issue: &serde_json::Value) -> Result<String> {
    let author = issue["user"]["login"]
        .as_str()
        .or_else(|| issue["author"]["username"].as_str())
        .unwrap_or_default()
        .to_owned();
    let count = issue["comments"]
        .as_u64()
        .or_else(|| issue["user_notes_count"].as_u64())
        .unwrap_or(0);
    let number = issue["number"].as_u64().or_else(|| issue["iid"].as_u64());
    if let (1.., Some(number)) = (count, number) {
        // Gitea answers every comment at once, oldest first; GitHub pages
        // them oldest first, so the newest is on the page the count puts
        // last; GitLab can sort its notes newest first.
        let comments = forge_rows(
            forge,
            &format!("repos/{repo}/issues/{number}/comments"),
            &format!(
                "repos/{repo}/issues/{number}/comments?per_page=100&page={}",
                count.div_ceil(100)
            ),
            &format!(
                "projects/{}/issues/{number}/notes?sort=desc&order_by=created_at&per_page=100",
                project(repo)
            ),
        )?;
        let newest_first = forge.kind == ForgeKind::Gitlab;
        return Ok(newest_author(&comments, newest_first).map_or(author, str::to_owned));
    }
    Ok(author)
}

/// The author of the newest comment in a listing that is in time order,
/// newest first or oldest first, under either forge spelling. System notes
/// don't count; None when no comment is left.
fn newest_author(comments: &[serde_json::Value], newest_first: bool) -> Option<&str> {
    match newest_first {
        true => comments.iter().find_map(comment_author),
        false => comments.iter().rev().find_map(comment_author),
    }
}

/// Who wrote a comment, under either forge spelling; None for a GitLab
/// system note or an entry that names nobody.
fn comment_author(comment: &serde_json::Value) -> Option<&str> {
    if comment["system"].as_bool() == Some(true) {
        return None;
    }
    comment["user"]["login"]
        .as_str()
        .or_else(|| comment["author"]["username"].as_str())
}

/// Whether `login` is among the issue's assignees, under either forge
/// spelling (`assignees[].login` on Gitea and GitHub, `assignees[].username`
/// on GitLab).
fn assigned_to(issue: &serde_json::Value, login: &str) -> bool {
    issue["assignees"].as_array().is_some_and(|assignees| {
        assignees
            .iter()
            .any(|a| a["login"].as_str().or_else(|| a["username"].as_str()) == Some(login))
    })
}

/// `number@updated_at` naming the issue's current revision, under either
/// forge spelling (`number` on Gitea and GitHub, `iid` on GitLab). None for
/// a malformed entry, which is dropped rather than failing the whole probe.
pub fn issue_key(issue: &serde_json::Value) -> Option<String> {
    let number = issue["number"].as_u64().or_else(|| issue["iid"].as_u64())?;
    let updated = issue["updated_at"].as_str()?;
    Some(format!("{number}@{updated}"))
}

/// The PRs and issues the bot opened on the repository at or after `since`
/// (epoch seconds): what a completed turn delivered. Asked after the turn
/// rather than diffed against a listing taken before it, so it costs one
/// request (two on GitLab, which lists merge requests and issues apart) and
/// still sees a PR the turn opened and closed again. The forges filter by
/// author and by update time — anything created since was updated since —
/// and the creation time is checked off each row. One page is plenty: a
/// turn opens one PR, or an issue, not fifty.
pub fn opened_since(
    forge: &Forge,
    repo: &str,
    since: u64,
) -> Result<Vec<crate::deliveries::Opened>> {
    use crate::deliveries::{Kind, format_rfc3339, opened_in};
    let (login, after) = (login(forge)?, format_rfc3339(since));
    // Gitea's and GitHub's issue listing holds their PRs too, each marked as
    // one; GitLab keeps one kind per listing.
    let listings: &[_] = match forge.kind {
        ForgeKind::Gitlab => &[
            ("merge_requests", Some(Kind::Pr)),
            ("issues", Some(Kind::Issue)),
        ],
        _ => &[("issues", None)],
    };
    let mut opened = Vec::new();
    for &(listing, kind) in listings {
        let rows = forge_rows(
            forge,
            &format!(
                "repos/{repo}/issues?state=all&created_by={login}&since={after}&limit={PR_LIMIT}"
            ),
            &format!(
                "repos/{repo}/issues?state=all&creator={login}&since={after}&per_page={PR_LIMIT}"
            ),
            &format!(
                "projects/{}/{listing}?state=all&author_username={login}&created_after={after}&per_page={PR_LIMIT}",
                project(repo)
            ),
        )?;
        opened.extend(opened_in(&rows, repo, login, since, kind));
    }
    Ok(opened)
}

/// What became of one PR or issue the bot opened, and for a PR its head
/// branch. Each forge has a PR endpoint that answers both in one request;
/// an issue is asked about on the issue endpoint and has no head.
pub fn delivery_state(
    forge: &Forge,
    repo: &str,
    kind: crate::deliveries::Kind,
    number: u64,
) -> Result<crate::deliveries::Answer> {
    let (pulls, listing) = match kind {
        crate::deliveries::Kind::Pr => ("pulls", "merge_requests"),
        crate::deliveries::Kind::Issue => ("issues", "issues"),
    };
    let item = forge_json(
        forge,
        &format!("repos/{repo}/{pulls}/{number}"),
        &format!("repos/{repo}/{pulls}/{number}"),
        &format!("projects/{}/{listing}/{number}", project(repo)),
    )?;
    Ok(crate::deliveries::Answer {
        state: crate::deliveries::state_of(&item).context("the forge's answer named no state")?,
        head: match kind {
            crate::deliveries::Kind::Pr => crate::deliveries::head_of(&item),
            crate::deliveries::Kind::Issue => None,
        },
    })
}

/// Rewrite the description of one of the repository's PRs or issues as
/// `edit` makes it from the one the forge holds now. Gitea and GitHub keep a
/// PR's description on its issue and call it `body`; GitLab keeps merge
/// requests and issues apart, numbers them apart too, and calls it
/// `description`.
///
/// The description is read immediately before it is written, so an edit
/// made since it was opened is kept. An answer that doesn't state the
/// description is an error and nothing is written: `edit` would be handed an
/// empty one, and what it made of that would replace the real one.
pub fn edit_body(
    forge: &Forge,
    repo: &str,
    kind: crate::deliveries::Kind,
    number: u64,
    edit: impl FnOnce(&str) -> String,
) -> Result<()> {
    let listing = match kind {
        crate::deliveries::Kind::Pr => "merge_requests",
        crate::deliveries::Kind::Issue => "issues",
    };
    let path = format!("repos/{repo}/issues/{number}");
    let gitlab = format!("projects/{}/{listing}/{number}", project(repo));
    let (field, method) = match forge.kind {
        ForgeKind::Gitlab => ("description", Method::PUT),
        _ => ("body", Method::PATCH),
    };
    let item = forge_json(forge, &path, &path, &gitlab)?;
    let body = match item.get(field) {
        Some(serde_json::Value::String(body)) => body.as_str(),
        // What GitHub and GitLab say for a description nobody wrote.
        Some(serde_json::Value::Null) => "",
        _ => bail!("the forge's answer for #{number} stated no {field}"),
    };
    forge_call(
        forge,
        method,
        &path,
        &path,
        &gitlab,
        &[(field, &edit(body))],
    )?;
    Ok(())
}

/// Delete the head branch of one of the bot's settled PRs, unless something
/// says the branch is still somebody's: Ok(None) once it is deleted,
/// Ok(Some(why)) for a branch kept. It is kept when it lives in a fork, is
/// the repository's default branch or a protected one, has moved past the
/// PR's last head commit, or is the head of another open PR. Even a deleted
/// branch's commits stay on the forge under the PR's own ref
/// (`refs/pull/<n>/head`, `refs/merge-requests/<iid>/head`), so the PR page
/// can restore it.
pub fn delete_head_branch(
    forge: &Forge,
    repo: &str,
    head: &crate::deliveries::Head,
) -> Result<Option<String>> {
    if !head.same_repo {
        return Ok(Some("it lives in a fork".into()));
    }
    // GitHub and Gitea route a branch name with its slashes as they are,
    // GitLab wants the whole name as one encoded segment.
    let name = crate::http::encode(&head.branch, true);
    let branch_path = format!("repos/{repo}/branches/{name}");
    let gitlab_path = format!(
        "projects/{}/repository/branches/{}",
        project(repo),
        crate::http::encode(&head.branch, false)
    );
    let branch = forge_json(forge, &branch_path, &branch_path, &gitlab_path)
        .context("failed to look the branch up (already deleted?)")?;
    let meta = forge_json(
        forge,
        &format!("repos/{repo}"),
        &format!("repos/{repo}"),
        &format!("projects/{}", project(repo)),
    )?;
    let open = open_prs(forge, repo)?;
    if let Some(why) = keep_branch(head, &branch, meta["default_branch"].as_str(), &open) {
        return Ok(Some(why));
    }
    // Every forge answers 204 with no body, so there is nothing to parse.
    forge_call(
        forge,
        Method::DELETE,
        &branch_path,
        &format!("repos/{repo}/git/refs/heads/{name}"),
        &gitlab_path,
        &[],
    )?;
    Ok(None)
}

/// Why a settled PR's head branch must stay, read off the forge's answer for
/// the branch, the repository's default branch, and its open PRs; None when
/// nothing does. Fails closed: a branch whose protection or tip the answer
/// doesn't state, or a repository that names no default branch, is kept.
fn keep_branch(
    head: &crate::deliveries::Head,
    branch: &serde_json::Value,
    default_branch: Option<&str>,
    open: &[serde_json::Value],
) -> Option<String> {
    let name = &head.branch;
    match default_branch {
        Some(default) if default == name => return Some("it is the default branch".into()),
        Some(_) => {}
        None => return Some("the repository names no default branch".into()),
    }
    if branch["protected"].as_bool() != Some(false) {
        return Some("it is protected".into());
    }
    // Gitea and GitLab name the tip commit `id`, GitHub `sha`.
    let commit = &branch["commit"];
    let tip = commit["id"].as_str().or_else(|| commit["sha"].as_str());
    if tip != Some(head.sha.as_str()) {
        return Some(format!(
            "it has moved past the PR's head {} to {}",
            head.sha,
            tip.unwrap_or("an unknown commit")
        ));
    }
    let heads = |pr: &serde_json::Value| {
        pr["head"]["ref"]
            .as_str()
            .or_else(|| pr["source_branch"].as_str())
            == Some(name)
    };
    if let Some(pr) = open.iter().find(|pr| heads(pr)) {
        let number = pr["number"].as_u64().or_else(|| pr["iid"].as_u64());
        return Some(format!(
            "it is also the head of open PR #{}",
            number.map_or("?".into(), |n| n.to_string())
        ));
    }
    None
}

/// One request via the gh/glab `api` subcommand, which share the same
/// shape; a refusal is a failed exit.
fn api_call(
    forge: &Forge,
    program: &str,
    method: Method,
    path: &str,
    fields: &[(&str, &str)],
) -> Result<Vec<u8>> {
    let mut command = Command::new(program);
    command.args(["api", "-X", method.as_str(), path]);
    for (key, value) in fields {
        command.arg("-f").arg(format!("{key}={value}"));
    }
    crate::child::output(command.envs(forge.env()))
}

/// How long one Gitea API request may take. Without a cap a forge that
/// accepts the connection and then says nothing hangs the caller forever,
/// and the callers are the activity watcher and the chooser's probes — the
/// runner would stop taking turns at all.
const API_TIMEOUT_SECS: u64 = 30;

/// One request against the Gitea API; `tea` has no generic api subcommand,
/// so it goes over HTTP directly like the proxy's management calls do.
fn gitea_call(
    forge: &Forge,
    method: Method,
    path: &str,
    fields: &[(&str, &str)],
) -> Result<Vec<u8>> {
    let url = format!("{}/api/v1/{path}", forge.url);
    let auth = format!("token {}", forge.token);
    let payload = (!fields.is_empty()).then(|| {
        let object = fields
            .iter()
            .map(|(key, value)| ((*key).to_owned(), serde_json::Value::from(*value)))
            .collect();
        serde_json::Value::Object(object)
    });
    let (status, body) = crate::http::send(
        method,
        &url,
        Some(("Authorization", auth.as_str())),
        payload.as_ref(),
        API_TIMEOUT_SECS,
    )?;
    if !(200..300).contains(&status) {
        bail!("the gitea api answered HTTP {status} for {url}: {body}");
    }
    Ok(body.into_bytes())
}

/// Whether the PR or issue was authored by `login`, under either forge
/// spelling of the author field (`user.login` on Gitea and GitHub,
/// `author.username` on GitLab).
pub fn authored_by(pr: &serde_json::Value, login: &str) -> bool {
    pr["user"]["login"]
        .as_str()
        .or_else(|| pr["author"]["username"].as_str())
        == Some(login)
}

/// Whether `login` is among the PR's requested reviewers, under either forge
/// spelling (`requested_reviewers[].login` on Gitea and GitHub,
/// `reviewers[].username` on GitLab).
fn requested_from(pr: &serde_json::Value, login: &str) -> bool {
    let named = |reviewers: &serde_json::Value, field: &str| {
        reviewers
            .as_array()
            .is_some_and(|rs| rs.iter().any(|r| r[field].as_str() == Some(login)))
    };
    named(&pr["requested_reviewers"], "login") || named(&pr["reviewers"], "username")
}

/// Whether GitLab's per-reviewer listing for an MR has `login` still owing a
/// review: its entry's `state` is `unreviewed`, which is where
/// `/request_review` puts it and a submitted review or approval moves it off.
fn unreviewed_by(reviewers: &serde_json::Value, login: &str) -> bool {
    reviewers.as_array().is_some_and(|rs| {
        rs.iter().any(|r| {
            r["user"]["username"].as_str() == Some(login)
                && r["state"].as_str() == Some("unreviewed")
        })
    })
}

/// Whether the forge reports the PR as unable to merge into its base, under
/// either spelling: `mergeable == false` on Gitea and GitHub,
/// `has_conflicts == true` on GitLab. A missing or null field (GitHub still
/// computing) reads as not conflicting, failing toward skipping the turn.
fn conflicting(pr: &serde_json::Value) -> bool {
    pr["mergeable"].as_bool() == Some(false) || pr["has_conflicts"].as_bool() == Some(true)
}

/// `number@head-sha` naming the PR's current revision, under either forge
/// spelling (`number` plus `head.sha` on Gitea and GitHub, `iid` plus `sha`
/// on GitLab). None for a malformed entry, which is dropped rather than
/// failing the whole probe.
fn pr_key(pr: &serde_json::Value) -> Option<String> {
    let number = pr["number"].as_u64().or_else(|| pr["iid"].as_u64())?;
    let sha = pr["head"]["sha"].as_str().or_else(|| pr["sha"].as_str())?;
    Some(format!("{number}@{sha}"))
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn authored_by_reads_either_author_spelling() {
        assert!(authored_by(&json!({"user": {"login": "bot"}}), "bot"));
        assert!(authored_by(&json!({"author": {"username": "bot"}}), "bot"));
        assert!(!authored_by(&json!({"user": {"login": "someone"}}), "bot"));
        assert!(!authored_by(&json!({}), "bot"));
        // An empty login never matches a missing author field.
        assert!(!authored_by(&json!({}), ""));
    }

    #[test]
    fn conflicting_reads_either_conflict_spelling() {
        assert!(conflicting(&json!({"mergeable": false})));
        assert!(!conflicting(&json!({"mergeable": true})));
        // GitHub still computing mergeability reads as not conflicting.
        assert!(!conflicting(&json!({"mergeable": null})));
        assert!(conflicting(&json!({"has_conflicts": true})));
        assert!(!conflicting(&json!({"has_conflicts": false})));
        assert!(!conflicting(&json!({})));
    }

    /// An unresolved login matches no author and no reviewer, so asking at
    /// all would answer "nothing waiting" for every repository. Both probes
    /// read the one listing, so this is the one place it is checked.
    #[test]
    fn an_unresolved_login_fails_the_listing() {
        assert!(open_prs(&gitea(""), "me/repo").is_err());
    }

    #[test]
    fn requested_from_reads_either_reviewer_spelling() {
        assert!(requested_from(
            &json!({"requested_reviewers": [{"login": "a"}, {"login": "bot"}]}),
            "bot"
        ));
        assert!(requested_from(
            &json!({"reviewers": [{"username": "bot"}]}),
            "bot"
        ));
        assert!(!requested_from(
            &json!({"requested_reviewers": [{"login": "a"}]}),
            "bot"
        ));
        assert!(!requested_from(
            &json!({"requested_reviewers": null}),
            "bot"
        ));
        assert!(!requested_from(&json!({}), "bot"));
    }

    /// GitLab's reviewer state is what tells a fresh request from one the
    /// bot has already answered.
    #[test]
    fn unreviewed_by_reads_the_bots_reviewer_state() {
        let pending = json!([
            {"user": {"username": "a"}, "state": "reviewed"},
            {"user": {"username": "bot"}, "state": "unreviewed"},
        ]);
        assert!(unreviewed_by(&pending, "bot"));
        let done = json!([{"user": {"username": "bot"}, "state": "approved"}]);
        assert!(!unreviewed_by(&done, "bot"));
        assert!(!unreviewed_by(&json!([]), "bot"));
        assert!(!unreviewed_by(&json!({"message": "oops"}), "bot"));
    }

    /// A PR that names the bot as a requested reviewer is a review candidate
    /// whoever authored it — the bot's own included, when someone asks it
    /// to — and a PR nobody asked it about is left alone.
    #[test]
    fn requested_prs_keeps_every_pr_the_bot_is_asked_about() {
        let prs = json!([
            {"number": 1, "user": {"login": "someone"}, "requested_reviewers": [{"login": "bot"}], "head": {"sha": "aaa"}},
            {"number": 2, "user": {"login": "bot"}, "requested_reviewers": [{"login": "bot"}], "head": {"sha": "bbb"}},
            {"number": 3, "user": {"login": "someone"}, "requested_reviewers": [], "head": {"sha": "ccc"}},
            {"number": 5, "user": {"login": "bot"}, "requested_reviewers": [{"login": "someone"}], "head": {"sha": "eee"}},
            // Keyless, and the bot's to review: dropped rather than keyed
            // or made to fail the whole probe.
            {"requested_reviewers": [{"login": "bot"}], "head": {"sha": "fff"}},
            {"iid": 4, "author": {"username": "someone"}, "reviewers": [{"username": "bot"}], "sha": "ddd"},
        ]);
        assert_eq!(
            review_requests(&gitea("bot"), "me/repo", prs.as_array().unwrap()).unwrap(),
            ["1@aaa", "2@bbb", "4@ddd"]
        );
        assert!(
            review_requests(&gitea("bot"), "me/repo", &[])
                .unwrap()
                .is_empty()
        );
    }

    /// A PR's key names its number and current head revision, under either
    /// forge spelling, and a malformed entry yields nothing instead of a
    /// bogus key.
    #[test]
    fn pr_key_reads_either_forge_spelling() {
        assert_eq!(
            pr_key(&json!({"number": 12, "head": {"sha": "abc"}})),
            Some("12@abc".to_owned())
        );
        assert_eq!(
            pr_key(&json!({"iid": 7, "sha": "def"})),
            Some("7@def".to_owned())
        );
        assert_eq!(pr_key(&json!({"head": {"sha": "abc"}})), None);
        assert_eq!(pr_key(&json!({"number": 12})), None);
    }

    /// What `conflicting_prs` makes of a listing that carries mergeability
    /// itself (Gitea and GitLab): only a PR that is both the bot's and
    /// conflicting gets a key, a keyless entry is dropped rather than
    /// failing the whole probe, and the keys come back sorted, since listing
    /// order isn't stable across fetches.
    #[test]
    fn only_the_bots_conflicting_prs_are_keyed() {
        let prs = json!([
            {"number": 15, "user": {"login": "bot"}, "mergeable": false, "head": {"sha": "eee"}},
            {"number": 1, "user": {"login": "bot"}, "mergeable": true, "head": {"sha": "aaa"}},
            {"number": 2, "user": {"login": "someone"}, "mergeable": false, "head": {"sha": "bbb"}},
            {"user": {"login": "bot"}, "mergeable": false, "head": {"sha": "ddd"}},
            {"number": 12, "user": {"login": "bot"}, "mergeable": false, "head": {"sha": "ccc"}},
        ]);
        assert_eq!(
            conflicting_prs(&gitea("bot"), "me/repo", prs.as_array().unwrap()).unwrap(),
            ["12@ccc", "15@eee"]
        );
    }

    /// `triage` owes an answer on every open issue where the last word isn't
    /// the bot's, whoever filed it, except those assigned to the bot
    /// (`respond`'s). Keyless entries are dropped, the keys come back
    /// sorted, and a failed comment read fails the whole probe rather than
    /// reading as "answered".
    #[test]
    fn untriaged_issues_are_the_ones_without_the_bots_last_word() {
        let issues = json!([
            // A person's issue, nobody has answered.
            {"number": 9, "updated_at": "t9", "last": "alice"},
            // The bot answered it.
            {"number": 3, "updated_at": "t3", "last": "bot"},
            // The bot's own issue, and someone has replied since.
            {"number": 5, "updated_at": "t5", "last": "carol"},
            // Assigned to the bot: `respond` owns it.
            {"number": 6, "updated_at": "t6", "last": "alice", "assignees": [{"login": "bot"}]},
            // Assigned to someone else on GitLab's spelling: still triage's.
            {"iid": 4, "updated_at": "t4", "last": "dan", "assignees": [{"username": "dan"}]},
            // No stamp to key it on.
            {"number": 8, "last": "alice"},
        ]);
        let open = issues.as_array().unwrap();
        let last = |issue: &serde_json::Value| Ok(issue["last"].as_str().unwrap().to_owned());
        assert_eq!(
            untriaged_issues(&gitea("bot"), open, last).unwrap(),
            ["4@t4", "5@t5", "9@t9"]
        );
        let broken = |_: &serde_json::Value| -> Result<String> { bail!("no comments page") };
        assert!(untriaged_issues(&gitea("bot"), open, broken).is_err());
        assert!(untriaged_issues(&gitea(""), open, last).is_err());
    }

    /// Gitea's and GitHub's issue listings carry PRs too, marked by a
    /// `pull_request` object that Gitea writes as null on a plain issue.
    #[test]
    fn issue_listings_tell_prs_apart() {
        assert!(is_pr(&json!({"pull_request": {"merged": false}})));
        assert!(!is_pr(&json!({"pull_request": null})));
        assert!(!is_pr(&json!({"number": 1})));
    }

    /// An issue with no comments is answered by its author without a
    /// request, so the probe costs nothing on a quiet backlog.
    #[test]
    fn an_uncommented_issue_has_its_authors_last_word() {
        let issue = json!({"number": 1, "comments": 0, "user": {"login": "alice"}});
        assert_eq!(
            last_word(&gitea("bot"), "me/repo", &issue).unwrap(),
            "alice"
        );
        let issue = json!({"iid": 1, "user_notes_count": 0, "author": {"username": "bob"}});
        assert_eq!(last_word(&gitea("bot"), "me/repo", &issue).unwrap(), "bob");
    }

    /// The newest comment's author, in either listing order, skipping
    /// GitLab's system notes.
    #[test]
    fn newest_author_reads_either_order_and_skips_system_notes() {
        let oldest_first = json!([
            {"user": {"login": "alice"}},
            {"user": {"login": "bot"}},
        ]);
        assert_eq!(
            newest_author(oldest_first.as_array().unwrap(), false),
            Some("bot")
        );
        let newest_first = json!([
            {"system": true, "author": {"username": "gitlab"}},
            {"system": false, "author": {"username": "carol"}},
            {"system": false, "author": {"username": "bot"}},
        ]);
        assert_eq!(
            newest_author(newest_first.as_array().unwrap(), true),
            Some("carol")
        );
        let only_system = json!([{"system": true, "author": {"username": "gitlab"}}]);
        assert_eq!(newest_author(only_system.as_array().unwrap(), true), None);
        assert_eq!(newest_author(&[], false), None);
    }

    #[test]
    fn issue_key_reads_either_forge_spelling() {
        assert_eq!(
            issue_key(&json!({"number": 12, "updated_at": "2026-11-30T10:00:00Z"})),
            Some("12@2026-11-30T10:00:00Z".to_owned())
        );
        assert_eq!(
            issue_key(&json!({"iid": 7, "updated_at": "x"})),
            Some("7@x".to_owned())
        );
        assert_eq!(issue_key(&json!({"updated_at": "x"})), None);
        assert_eq!(issue_key(&json!({"number": 12})), None);
    }

    /// A Gitea forge with `login` as its resolved account. Gitea is the kind
    /// whose listing answers both probes on its own, so the keys they build
    /// can be checked without a forge to ask.
    fn gitea(login: &str) -> Forge {
        Forge {
            login: login.into(),
            ..Forge::test(ForgeKind::Gitea, "https://gitea.example.com")
        }
    }

    /// A settled PR's branch is deleted only when nothing says it is still
    /// somebody's, read off each forge's spelling of the branch and of the
    /// open PRs; a field the answer leaves out keeps the branch.
    #[test]
    fn a_settled_prs_branch_is_kept_whenever_it_may_still_be_somebodys() {
        use crate::deliveries::Head;
        let head = Head {
            branch: "topic".into(),
            sha: "abc".into(),
            same_repo: true,
        };
        // Gitea and GitLab name the tip `commit.id`, GitHub `commit.sha`.
        let gitea = json!({"name": "topic", "protected": false, "commit": {"id": "abc"}});
        let github = json!({"name": "topic", "protected": false, "commit": {"sha": "abc"}});
        let others = [
            json!({"number": 9, "head": {"ref": "other"}}),
            json!({"iid": 10, "source_branch": "another"}),
        ];
        for branch in [&gitea, &github] {
            assert_eq!(keep_branch(&head, branch, Some("main"), &others), None);
        }

        let kept = |head: &Head,
                    branch: &serde_json::Value,
                    default: Option<&str>,
                    open: &[serde_json::Value]| {
            keep_branch(head, branch, default, open).expect("the branch was not kept")
        };
        assert!(kept(&head, &gitea, Some("topic"), &[]).contains("default"));
        assert!(kept(&head, &gitea, None, &[]).contains("default"));
        for protected in [json!(true), json!(null)] {
            let mut branch = gitea.clone();
            branch["protected"] = protected;
            assert!(kept(&head, &branch, Some("main"), &[]).contains("protected"));
        }
        let moved = json!({"protected": false, "commit": {"id": "def"}});
        assert!(kept(&head, &moved, Some("main"), &[]).contains("moved past"));
        let tipless = json!({"protected": false});
        assert!(kept(&head, &tipless, Some("main"), &[]).contains("moved past"));
        let reused = [json!({"number": 12, "head": {"ref": "topic"}})];
        assert!(kept(&head, &gitea, Some("main"), &reused).contains("#12"));
        let reused = [json!({"iid": 4, "source_branch": "topic"})];
        assert!(kept(&head, &gitea, Some("main"), &reused).contains("#4"));
    }

    /// A stub forge that answers one request per `(status, body)` it is
    /// given, each on a connection of its own, and hands back what it was
    /// sent.
    pub(crate) fn serve(
        answers: Vec<(&'static str, &'static str)>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for (status, body) in answers {
                let (mut conn, _) = listener.accept().unwrap();
                let mut seen = Vec::new();
                let mut buf = [0; 4096];
                // Headers, then as much body as Content-Length says.
                loop {
                    let n = conn.read(&mut buf).unwrap();
                    seen.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&seen).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length: ")
                                    .map(|v| v.parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if seen.len() >= end + 4 + length || n == 0 {
                            break;
                        }
                    }
                }
                write!(
                    conn,
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                requests.push(String::from_utf8(seen).unwrap());
            }
            requests
        });
        (url, requests)
    }

    #[test]
    fn commit_date_reads_either_spelling() {
        let at = "2026-12-01T10:00:00Z";
        let expected = crate::deliveries::parse_rfc3339(at);
        assert!(expected.is_some());
        assert_eq!(
            commit_date(&json!({"commit": {"committer": {"date": at}}})),
            expected
        );
        assert_eq!(commit_date(&json!({"committed_date": at})), expected);
        assert_eq!(commit_date(&json!({"sha": "abc"})), None);
    }

    /// The default branch moved when its newest commit was made, asked for
    /// alone; a repository with no commits hasn't moved at all.
    #[test]
    fn the_branch_moved_when_its_newest_commit_was_made() {
        let (url, requests) = serve(vec![(
            "200 OK",
            r#"[{"sha": "abc123", "commit": {"committer": {"date": "2026-12-01T10:00:00Z"}}}]"#,
        )]);
        let forge = Forge::test(ForgeKind::Gitea, &url);
        assert_eq!(
            head_moved(&forge, "me/repo").unwrap(),
            crate::deliveries::parse_rfc3339("2026-12-01T10:00:00Z")
        );
        let requests = requests.join().unwrap();
        assert!(
            requests[0].starts_with("GET /api/v1/repos/me/repo/commits?limit=1&"),
            "{}",
            requests[0]
        );

        let (url, requests) = serve(vec![("200 OK", "[]")]);
        assert_eq!(
            head_moved(&Forge::test(ForgeKind::Gitea, &url), "me/repo").unwrap(),
            None
        );
        requests.join().unwrap();

        let (url, requests) = serve(vec![("200 OK", r#"[{"sha": "abc"}]"#)]);
        let err = head_moved(&Forge::test(ForgeKind::Gitea, &url), "me/repo").unwrap_err();
        assert!(format!("{err:#}").contains("no date"), "{err:#}");
        requests.join().unwrap();
    }

    /// A receipt reaches Gitea as a read of the description and a PATCH that
    /// puts it back with the receipt added, both on the issue endpoint — PRs
    /// included, whose description Gitea keeps on the issue — carrying the
    /// token and the new description as JSON.
    #[test]
    fn a_gitea_description_is_read_then_rewritten_on_the_issue_endpoint() {
        let gitea = |url: &str| Forge {
            login: "bot".into(),
            ..Forge::test(ForgeKind::Gitea, url)
        };
        let under = |body: &str| format!("{body}\n\ncost: 3 tokens");

        let (url, requests) = serve(vec![
            ("200 OK", r#"{"number": 7, "body": "What it does."}"#),
            ("201 Created", "{}"),
        ]);
        edit_body(
            &gitea(&url),
            "me/repo",
            crate::deliveries::Kind::Pr,
            7,
            under,
        )
        .unwrap();
        let requests = requests.join().unwrap();
        assert!(
            requests[0].starts_with("GET /api/v1/repos/me/repo/issues/7 HTTP/1.1"),
            "{}",
            requests[0]
        );
        let write = &requests[1];
        assert!(
            write.starts_with("PATCH /api/v1/repos/me/repo/issues/7 HTTP/1.1"),
            "{write}"
        );
        assert!(
            write
                .to_ascii_lowercase()
                .contains("authorization: token tok"),
            "{write}"
        );
        assert!(
            write.ends_with(r#"{"body":"What it does.\n\ncost: 3 tokens"}"#),
            "{write}"
        );
    }

    /// A description nobody wrote is an empty one to add to, but an answer
    /// that doesn't state the description at all is not: writing what `edit`
    /// made of nothing would replace whatever the PR really says, so nothing
    /// is written. A refused write is an error the caller can log.
    #[test]
    fn a_description_is_only_rewritten_once_it_has_been_read() {
        use crate::deliveries::Kind;
        let gitea = |url: &str| Forge {
            login: "bot".into(),
            ..Forge::test(ForgeKind::Gitea, url)
        };

        let (url, requests) = serve(vec![("200 OK", r#"{"body": null}"#), ("200 OK", "{}")]);
        edit_body(&gitea(&url), "me/repo", Kind::Issue, 3, |body| {
            format!("{body}receipt")
        })
        .unwrap();
        let requests = requests.join().unwrap();
        assert!(
            requests[1].ends_with(r#"{"body":"receipt"}"#),
            "{requests:?}"
        );

        // The stub answers the read and nothing after it: one request seen
        // is the whole exchange.
        for unread in [r#"{"number": 3}"#, r#"{"body": 3}"#] {
            let (url, requests) = serve(vec![("200 OK", unread)]);
            let err = edit_body(&gitea(&url), "me/repo", Kind::Issue, 3, |_| {
                panic!("an unread description was edited")
            })
            .unwrap_err();
            assert!(format!("{err:#}").contains("stated no body"), "{err:#}");
            assert_eq!(requests.join().unwrap().len(), 1);
        }

        let (url, requests) = serve(vec![("404 Not Found", "{}")]);
        let err = edit_body(&gitea(&url), "me/repo", Kind::Issue, 3, |_| {
            panic!("a description that was never read was edited")
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("404"), "{err:#}");
        requests.join().unwrap();

        let (url, requests) = serve(vec![
            ("200 OK", r#"{"body": "x"}"#),
            ("403 Forbidden", "{}"),
        ]);
        let err = edit_body(&gitea(&url), "me/repo", Kind::Issue, 3, str::to_owned).unwrap_err();
        assert!(format!("{err:#}").contains("403"), "{err:#}");
        requests.join().unwrap();
    }
}
