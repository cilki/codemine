//! The chooser: a run of the provider's lesser model that picks the next
//! turn. It is shown every enabled (task, repository) pair with what the
//! runner knows about it — what the forge shows the task there, how its
//! turns have gone, how long since the last one, what its notes say, when a
//! person was last active on the repository — and answers with one pair and
//! the model the turn should run on, or with nothing at all.
//!
//! The chooser is asked while a turn runs, for the turn after it, so its
//! answer is waiting when the turn ends. Forge activity that lands after it
//! answered makes that answer stale, and the next pass asks again before it
//! starts anything. A chooser that fails — no answer in time, an answer that
//! isn't one line of JSON, a pair that isn't on the list — costs choice
//! quality, never turns: the pass falls back to the weighted draw
//! (`precheck::draw`).
//!
//! The run has no tools: every permission is denied, it starts in an empty
//! directory, and its opencode data lives apart from the turns' so its
//! tokens are never counted as a turn's.

use std::fmt::Write as _;
use std::fs::File;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use wait_timeout::ChildExt;

use crate::ledger::History;
use crate::models::Models;

/// How long the chooser may take to answer. A lesser model answers a
/// prompt this size in well under a minute; past this it is stuck, and the
/// draw is the better answer.
pub const TIMEOUT: Duration = Duration::from_secs(180);

/// How long an answer of "nothing" stands. Until then a pass with no fresh
/// forge activity doesn't ask again, since every ask costs a model call; a
/// comment or a review request landing asks at once.
pub const QUIET_SECS: u64 = 30 * 60;

/// The most of a pair's notes the chooser is shown. Every enabled pair is
/// on the list, so this is what keeps a pool of a dozen repositories inside
/// a few tens of thousands of tokens.
const NOTES_SHOWN: usize = 400;

/// The most forge items listed per pair; the count says how many more.
const ITEMS_SHOWN: usize = 8;

/// One enabled pair, and what the runner knows about it.
#[derive(Clone, Debug, PartialEq)]
pub struct Fact<'a> {
    pub task: &'a str,
    pub repo: &'a str,
    /// What the task's forge triggers show on the repository that the task
    /// hasn't passed on yet: an unread thread, a review request, a
    /// conflicting PR, an issue owed an answer, a commit it hasn't seen.
    pub news: Vec<String>,
    /// How many items they show that an earlier turn found nothing to do
    /// about, and so passed on.
    pub passed: usize,
    pub history: Option<History>,
    /// Whether the weighted draw would leave the pair alone for now, its
    /// latest turns having come up empty.
    pub resting: bool,
    /// How far past its period a timed task is, in seconds.
    pub overdue: Option<u64>,
    /// The head of the task's notes on the repository.
    pub notes: String,
}

/// Everything the chooser is asked about.
pub struct Situation<'a> {
    pub facts: Vec<Fact<'a>>,
    /// When a person was last active on each repository of the pool.
    pub seen: Vec<(&'a str, Option<u64>)>,
    /// The turn running while the chooser is asked, whose successor it is
    /// picking.
    pub running: Option<(&'a str, &'a str)>,
    pub models: &'a Models,
    pub now: u64,
}

/// What the chooser picked: a pair, the model tier the turn runs on, and
/// the reason it gave, which goes in the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chosen {
    pub task: String,
    pub repo: String,
    pub lesser: bool,
    pub why: String,
}

/// The chooser's answer: a turn, or nothing worth one (with its reason).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Turn(Chosen),
    Nothing(String),
}

/// What the chooser has said that a later pass still acts on.
#[derive(Default)]
pub struct Plan {
    /// The pick made while the last turn ran, for the turn after it.
    pub next: Option<Chosen>,
    /// Until when (epoch seconds) an answer of "nothing" stands.
    pub quiet_until: u64,
    /// Whether to ask while a turn runs. Off under `--once`, which takes no
    /// next turn to ask for.
    pub ahead: bool,
}

/// What a pass made of the chooser.
#[derive(Debug, PartialEq, Eq)]
pub enum Consulted {
    Turn(Chosen),
    Nothing,
    /// No usable answer: the pass falls back to the draw.
    Failed,
}

/// Take the pick the chooser left for this pass, or ask it now. The stored
/// pick is used while it is `valid` and nothing has happened on the forge
/// since (`woken`); an answer of "nothing" stands likewise until
/// `quiet_until`. Otherwise `ask` is called, and an answer of "nothing"
/// starts a new quiet stretch.
pub fn consult(
    plan: &mut Plan,
    woken: bool,
    now: u64,
    valid: impl Fn(&Chosen) -> bool,
    ask: impl FnOnce() -> Result<Answer>,
) -> Consulted {
    let stored = plan.next.take();
    if !woken {
        if let Some(chosen) = stored {
            if valid(&chosen) {
                tracing::info!(
                    "chooser: {} on {}, as picked during the last turn: {}",
                    chosen.task,
                    chosen.repo,
                    chosen.why
                );
                return Consulted::Turn(chosen);
            }
            tracing::info!(
                "chooser: {} on {} no longer runs; asking again",
                chosen.task,
                chosen.repo
            );
        } else if now < plan.quiet_until {
            return Consulted::Nothing;
        }
    }
    match ask() {
        Ok(Answer::Turn(chosen)) if valid(&chosen) => {
            tracing::info!(
                "chooser: {} on {}: {}",
                chosen.task,
                chosen.repo,
                chosen.why
            );
            plan.quiet_until = 0;
            Consulted::Turn(chosen)
        }
        Ok(Answer::Turn(chosen)) => {
            tracing::warn!(
                "chooser: picked {} on {}, which doesn't run; drawing instead",
                chosen.task,
                chosen.repo
            );
            Consulted::Failed
        }
        Ok(Answer::Nothing(why)) => {
            tracing::info!("chooser: nothing worth a turn: {why}");
            plan.quiet_until = now.saturating_add(QUIET_SECS);
            Consulted::Nothing
        }
        Err(err) => {
            tracing::warn!("chooser: {err:#}; drawing instead");
            Consulted::Failed
        }
    }
}

/// Note the answer the chooser gave while a turn ran, for the next pass.
/// A pick of the very pair that ran (`ran`) is dropped: it was made before
/// that turn's outcome was known, so the next pass asks again.
pub fn keep(plan: &mut Plan, answer: Result<Answer>, ran: (&str, &str), now: u64) {
    plan.next = None;
    match answer {
        Ok(Answer::Turn(chosen)) if (chosen.task.as_str(), chosen.repo.as_str()) == ran => {
            tracing::info!(
                "chooser: picked {} on {} again before its turn ended; the next pass asks again",
                chosen.task,
                chosen.repo
            );
        }
        Ok(Answer::Turn(chosen)) => {
            tracing::info!(
                "chooser: next is {} on {}: {}",
                chosen.task,
                chosen.repo,
                chosen.why
            );
            plan.quiet_until = 0;
            plan.next = Some(chosen);
        }
        Ok(Answer::Nothing(why)) => {
            tracing::info!("chooser: nothing worth a turn next: {why}");
            plan.quiet_until = now.saturating_add(QUIET_SECS);
        }
        Err(err) => tracing::warn!("chooser: {err:#}; the next pass asks again"),
    }
}

/// The head of a notes file, for the chooser: its lines that say something
/// (no blanks, no headings) run together and cut at `NOTES_SHOWN` bytes.
/// Empty when there is no file.
pub fn notes_head(path: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let joined = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect::<Vec<_>>()
        .join(" / ");
    cut(&joined, NOTES_SHOWN)
}

/// `text` cut to at most `max` bytes on a character boundary, with an
/// ellipsis when anything was cut.
fn cut(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// A span of seconds as the prompt words it.
fn span(secs: u64) -> String {
    match secs {
        0..3600 => format!("{}m", secs / 60),
        3600..172_800 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// The prompt the chooser is asked with.
pub fn prompt(situation: &Situation) -> String {
    let Situation {
        facts,
        seen,
        running,
        models,
        now,
    } = situation;
    let mut out = String::new();
    out.push_str(
        "You pick the next turn for codemine, a runner that keeps an AI agent working on a \
         set of repositories on a code forge. A turn is one task on one repository, run as \
         one agent session; it ends having changed something on the forge (completed) or \
         having found nothing worth doing (skipped). Every skipped turn costs a full \
         session, so pick the pair most likely to do useful work.\n\n",
    );
    let _ = writeln!(
        out,
        "The turn runs on one of two models: `greater` ({}) for anything that has to get code \
         or judgement right, `lesser` ({}) for mechanical work that only has to get done \
         (a clean rebase, a dependency bump with no code changes, a quick answer).\n",
        models.greater, models.lesser
    );
    out.push_str(
        "How to weigh the candidates:\n\
         - Someone on the forge waiting comes first: a pending review request, unread comments \
         on the bot's PRs or on issues assigned to it, the bot's own PRs in conflict, issues \
         owed an answer. These show as `new` forge items.\n\
         - A task's schedule says how often it wants to run. A timed task shown as overdue is \
         due; a `push` task is due when the default branch moved (a new `push:` item).\n\
         - Items marked `passed on` were already shown to a turn that found nothing to do; \
         they are not news.\n\
         - A pair whose recent turns skipped is unlikely to do better now unless something \
         moved since: new forge items, or a person active on the repository after its last \
         turn. Its notes say what earlier turns covered and ruled out.\n\
         - Spread the turns: a pair that ran a moment ago, with nothing new, can wait.\n\
         - If nothing is worth a session, say so. That is a fine answer.\n\n",
    );
    if let Some((task, repo)) = running {
        let _ = writeln!(
            out,
            "A turn of {task} on {repo} is running now and will handle what that task covers \
             there; you are picking the turn after it.\n"
        );
    }

    out.push_str("Tasks:\n\n");
    let mut tasks: Vec<&str> = facts.iter().map(|fact| fact.task).collect();
    tasks.sort_unstable();
    tasks.dedup();
    for slug in tasks {
        let (schedule, description) = match crate::prompts::task(slug) {
            Some(task) => (
                task.triggers()
                    .iter()
                    .map(|trigger| trigger.name())
                    .collect::<Vec<_>>()
                    .join(", "),
                task.description.as_str(),
            ),
            None => (String::new(), ""),
        };
        let _ = writeln!(out, "## {slug} (schedule: {schedule})\n{description}\n");
    }

    out.push_str("Repositories, with when a person was last active on each:\n");
    for (repo, seen) in seen {
        let when = match seen {
            Some(at) => format!("{} ago", span(now.saturating_sub(*at))),
            None => "not lately".to_owned(),
        };
        let _ = writeln!(out, "- {repo}: {when}");
    }

    out.push_str("\nCandidates:\n");
    for fact in facts {
        let _ = write!(out, "- {} on {}:", fact.task, fact.repo);
        match fact.history {
            Some(history) => {
                let _ = write!(
                    out,
                    " last turn {} ago; {} completed, {} skipped",
                    span(now.saturating_sub(history.drawn)),
                    history.completed,
                    history.skipped
                );
                if history.streak > 0 {
                    let _ = write!(out, " (the latest {} in a row skipped)", history.streak);
                }
            }
            None => out.push_str(" never run"),
        }
        if fact.resting {
            out.push_str("; resting");
        }
        if let Some(late) = fact.overdue {
            match late {
                u64::MAX => out.push_str("; due"),
                late => {
                    let _ = write!(out, "; overdue by {}", span(late));
                }
            }
        }
        if !fact.news.is_empty() {
            let shown: Vec<&str> = fact
                .news
                .iter()
                .take(ITEMS_SHOWN)
                .map(String::as_str)
                .collect();
            let _ = write!(out, "; new: {}", shown.join(", "));
            if fact.news.len() > shown.len() {
                let _ = write!(out, " and {} more", fact.news.len() - shown.len());
            }
        }
        if fact.passed > 0 {
            let _ = write!(out, "; {} item(s) passed on", fact.passed);
        }
        if !fact.notes.is_empty() {
            let _ = write!(out, "; notes: {}", fact.notes);
        }
        out.push('\n');
    }

    out.push_str(
        "\nYou have no tools; answer from the above alone. End your answer with exactly one \
         line of JSON and nothing after it, either\n\
         {\"task\": \"<task>\", \"repo\": \"<owner/name>\", \"model\": \"greater\" or \
         \"lesser\", \"why\": \"<one sentence>\"}\n\
         naming one of the candidates, or\n\
         {\"task\": null, \"why\": \"<one sentence>\"}\n\
         when none of them is worth a session.\n",
    );
    out
}

/// Read the chooser's answer out of its output: the last line that is a
/// JSON object with a `task` member. A pick has to name one of `facts`.
pub fn parse(output: &str, facts: &[Fact]) -> Result<Answer> {
    let answer = output
        .lines()
        .rev()
        .filter_map(|line| {
            let line = line.trim().trim_matches('`').trim();
            serde_json::from_str::<serde_json::Value>(line).ok()
        })
        .find(|value| value.get("task").is_some())
        .context("the chooser gave no answer line")?;
    let why = answer["why"]
        .as_str()
        .unwrap_or("no reason given")
        .to_owned();
    let task = match &answer["task"] {
        serde_json::Value::Null => return Ok(Answer::Nothing(why)),
        serde_json::Value::String(task) => task,
        other => bail!("the chooser named {other} as the task"),
    };
    let repo = answer["repo"].as_str().unwrap_or_default();
    if !facts
        .iter()
        .any(|fact| fact.task == task && fact.repo == repo)
    {
        bail!("the chooser picked {task} on {repo}, which is not a candidate");
    }
    Ok(Answer::Turn(Chosen {
        task: task.clone(),
        repo: repo.to_owned(),
        lesser: answer["model"].as_str() == Some("lesser"),
        why,
    }))
}

/// Where the chooser runs: an empty working directory and an opencode data
/// directory of its own, both under the workspace.
pub fn home(workspace: &Path) -> PathBuf {
    workspace.join("chooser")
}

/// Run `program` (opencode) on `prompt` with `model` and every tool denied,
/// and hand back what it printed. The data directory is emptied first, so
/// the chooser's sessions don't pile up; its output is left in `home` for
/// whoever wants to see what it said.
pub fn ask(
    program: &str,
    opencode: &crate::opencode::Version,
    model: &str,
    prompt: &str,
    home: &Path,
    timeout: Duration,
) -> Result<String> {
    let (cwd, data) = (home.join("cwd"), home.join("data"));
    if let Err(err) = std::fs::remove_dir_all(&data)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        return Err(err).with_context(|| format!("failed to clear {}", data.display()));
    }
    for dir in [&cwd, &data] {
        crate::workspace::private_dir(dir)?;
    }
    let out_path = home.join("answer.log");
    let err_path = home.join("stderr.log");
    let out = File::create(&out_path)
        .with_context(|| format!("failed to create {}", out_path.display()))?;
    let err = File::create(&err_path)
        .with_context(|| format!("failed to create {}", err_path.display()))?;
    let mut child = Command::new(program)
        .arg("run")
        .args(opencode.run_flags())
        .args(["--model", model])
        .arg(prompt)
        .process_group(0)
        .current_dir(&cwd)
        .env("PWD", &cwd)
        .env("XDG_DATA_HOME", &data)
        .env("NO_COLOR", "1")
        .env("RTK_TELEMETRY_DISABLED", "1")
        .env("OPENCODE_PERMISSION", r#"{"*":"deny"}"#)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .spawn()
        .with_context(|| format!("failed to start {program}"))?;
    let exit = child.wait_timeout(timeout)?;
    crate::workspace::kill_group(child.id() as i32);
    let Some(exit) = exit else {
        drop(child.wait());
        bail!("no answer within {}s", timeout.as_secs());
    };
    let output = std::fs::read_to_string(&out_path)
        .with_context(|| format!("failed to read {}", out_path.display()))?;
    if !exit.success() {
        let stderr = std::fs::read_to_string(&err_path).unwrap_or_default();
        bail!(
            "{program} exited with {}: {}",
            exit.code().unwrap_or(-1),
            crate::scan::last_lines(&stderr, 5)
        );
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact<'a>(task: &'a str, repo: &'a str) -> Fact<'a> {
        Fact {
            task,
            repo,
            news: Vec::new(),
            passed: 0,
            history: None,
            resting: false,
            overdue: None,
            notes: String::new(),
        }
    }

    fn chosen(task: &str, repo: &str) -> Chosen {
        Chosen {
            task: task.into(),
            repo: repo.into(),
            lesser: false,
            why: "because".into(),
        }
    }

    #[test]
    fn a_pick_is_read_off_the_last_answer_line() {
        let facts = [fact("docs", "me/one"), fact("rebase", "me/two")];
        let output = "Thinking it over.\n\
                      {\"task\": \"docs\", \"repo\": \"me/one\", \"model\": \"greater\", \"why\": \"draft\"}\n\
                      ```json\n\
                      {\"task\": \"rebase\", \"repo\": \"me/two\", \"model\": \"lesser\", \"why\": \"conflict\"}\n\
                      ```\n";
        assert_eq!(
            parse(output, &facts).unwrap(),
            Answer::Turn(Chosen {
                task: "rebase".into(),
                repo: "me/two".into(),
                lesser: true,
                why: "conflict".into(),
            })
        );
        // Anything but `lesser` runs on the greater model.
        let output = r#"{"task": "docs", "repo": "me/one", "why": "x"}"#;
        assert!(matches!(
            parse(output, &facts).unwrap(),
            Answer::Turn(Chosen { lesser: false, .. })
        ));
    }

    #[test]
    fn nothing_is_an_answer() {
        let output = r#"{"task": null, "why": "all caught up"}"#;
        assert_eq!(
            parse(output, &[fact("docs", "me/one")]).unwrap(),
            Answer::Nothing("all caught up".into())
        );
    }

    /// A pick off the list, or no answer line at all, is a failed ask, not
    /// a turn: the pass draws instead.
    #[test]
    fn an_answer_that_names_no_candidate_is_an_error() {
        let facts = [fact("docs", "me/one")];
        assert!(parse(r#"{"task": "docs", "repo": "me/two"}"#, &facts).is_err());
        assert!(parse(r#"{"task": "bump", "repo": "me/one"}"#, &facts).is_err());
        assert!(parse(r#"{"task": 3}"#, &facts).is_err());
        assert!(parse("I'd go with docs on me/one.", &facts).is_err());
        assert!(parse("", &facts).is_err());
    }

    #[test]
    fn the_prompt_shows_every_candidate_and_what_is_known_of_it() {
        let models = Models {
            greater: "anthropic/big".into(),
            lesser: "anthropic/small".into(),
        };
        let now = 10 * 86_400;
        let facts = vec![
            Fact {
                news: vec!["pr_review:4@abc".into()],
                passed: 2,
                history: Some(History {
                    drawn: now - 3 * 3600,
                    completed: 1,
                    skipped: 3,
                    streak: 2,
                }),
                resting: true,
                notes: "looked at README".into(),
                ..fact("review", "me/one")
            },
            Fact {
                overdue: Some(u64::MAX),
                ..fact("bump", "me/two")
            },
        ];
        let situation = Situation {
            facts,
            seen: vec![("me/one", Some(now - 120)), ("me/two", None)],
            running: Some(("docs", "me/two")),
            models: &models,
            now,
        };
        let prompt = prompt(&situation);
        for expected in [
            "anthropic/big",
            "anthropic/small",
            "A turn of docs on me/two is running now",
            "## review (schedule: pr_review)",
            "## bump (schedule: weekly)",
            "- me/one: 2m ago",
            "- me/two: not lately",
            "- review on me/one: last turn 3h ago; 1 completed, 3 skipped (the latest 2 in a row \
             skipped); resting; new: pr_review:4@abc; 2 item(s) passed on; notes: looked at README",
            "- bump on me/two: never run; due",
        ] {
            assert!(prompt.contains(expected), "{expected:?} not in:\n{prompt}");
        }
    }

    #[test]
    fn notes_are_shown_by_their_head() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("docs.md");
        assert_eq!(notes_head(&path), "");
        std::fs::write(&path, "# Notes\n\n- compared README\n- no drift\n").unwrap();
        assert_eq!(notes_head(&path), "- compared README / - no drift");
        std::fs::write(&path, "é".repeat(NOTES_SHOWN)).unwrap();
        let head = notes_head(&path);
        assert!(head.len() <= NOTES_SHOWN + '…'.len_utf8(), "{}", head.len());
        assert!(head.ends_with('…'));
    }

    /// A pick left by the last turn is taken without asking again, unless
    /// the forge moved since or the pair no longer runs.
    #[test]
    fn a_stored_pick_is_used_until_the_forge_moves() {
        let asked = std::cell::Cell::new(0);
        let ask = || {
            asked.set(asked.get() + 1);
            Ok(Answer::Turn(chosen("review", "me/one")))
        };
        let mut plan = Plan {
            next: Some(chosen("docs", "me/two")),
            ..Plan::default()
        };
        assert_eq!(
            consult(&mut plan, false, 0, |_| true, ask),
            Consulted::Turn(chosen("docs", "me/two"))
        );
        assert_eq!(asked.get(), 0);
        assert_eq!(plan.next, None);

        plan.next = Some(chosen("docs", "me/two"));
        assert_eq!(
            consult(&mut plan, true, 0, |_| true, ask),
            Consulted::Turn(chosen("review", "me/one"))
        );
        assert_eq!(asked.get(), 1);

        plan.next = Some(chosen("docs", "me/two"));
        let runs = |c: &Chosen| c.task != "docs";
        assert_eq!(
            consult(&mut plan, false, 0, runs, ask),
            Consulted::Turn(chosen("review", "me/one"))
        );
        assert_eq!(asked.get(), 2);
    }

    /// "Nothing" stands for a while, and forge activity cuts it short.
    #[test]
    fn nothing_stands_until_the_quiet_runs_out_or_the_forge_moves() {
        let asked = std::cell::Cell::new(0);
        let ask = || {
            asked.set(asked.get() + 1);
            Ok(Answer::Nothing("caught up".into()))
        };
        let mut plan = Plan::default();
        assert_eq!(
            consult(&mut plan, false, 100, |_| true, ask),
            Consulted::Nothing
        );
        assert_eq!(plan.quiet_until, 100 + QUIET_SECS);
        assert_eq!(
            consult(&mut plan, false, 200, |_| true, ask),
            Consulted::Nothing
        );
        assert_eq!(asked.get(), 1);
        assert_eq!(
            consult(&mut plan, true, 200, |_| true, ask),
            Consulted::Nothing
        );
        assert_eq!(asked.get(), 2);
        let later = 200 + QUIET_SECS;
        assert_eq!(
            consult(&mut plan, false, later, |_| true, ask),
            Consulted::Nothing
        );
        assert_eq!(asked.get(), 3);
    }

    /// A chooser that errs, or picks a pair that doesn't run, hands the
    /// pass to the draw.
    #[test]
    fn a_failed_ask_falls_back() {
        let mut plan = Plan::default();
        let failed = consult(&mut plan, false, 0, |_| true, || bail!("timed out"));
        assert_eq!(failed, Consulted::Failed);
        let off = consult(
            &mut plan,
            false,
            0,
            |_| false,
            || Ok(Answer::Turn(chosen("docs", "me/one"))),
        );
        assert_eq!(off, Consulted::Failed);
    }

    #[test]
    fn an_answer_given_during_a_turn_is_kept_for_the_next_pass() {
        let mut plan = Plan::default();
        let ran = ("review", "me/one");
        keep(
            &mut plan,
            Ok(Answer::Turn(chosen("docs", "me/one"))),
            ran,
            0,
        );
        assert_eq!(plan.next, Some(chosen("docs", "me/one")));
        keep(&mut plan, Ok(Answer::Nothing("none".into())), ran, 50);
        assert_eq!(plan.next, None);
        assert_eq!(plan.quiet_until, 50 + QUIET_SECS);
        plan.next = Some(chosen("docs", "me/one"));
        keep(&mut plan, Err(anyhow::anyhow!("no answer")), ran, 60);
        assert_eq!(plan.next, None);
        // The pair that just ran is not picked off a reading taken before
        // its turn ended.
        keep(
            &mut plan,
            Ok(Answer::Turn(chosen("review", "me/one"))),
            ran,
            70,
        );
        assert_eq!(plan.next, None);
    }

    /// The run is handed the model and the prompt, and what it prints is
    /// the answer; one that outlives the timeout is stopped and is an
    /// error.
    #[test]
    fn ask_runs_the_program_and_reads_what_it_printed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("opencode");
        std::fs::write(
            &stub,
            "#!/bin/sh\n\
             [ \"$OPENCODE_PERMISSION\" = '{\"*\":\"deny\"}' ] || exit 3\n\
             case \"$4\" in slow) sleep 30;; esac\n\
             echo \"model=$3\"\n\
             echo \"cwd=$(basename \"$PWD\")\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = stub.to_str().unwrap();
        let version = crate::opencode::Version::test(1);
        let home = dir.path().join("chooser");

        let output = ask(program, &version, "p/m", "go", &home, TIMEOUT).unwrap();
        assert_eq!(output, "model=p/m\ncwd=cwd\n");
        let slow = ask(
            program,
            &version,
            "p/m",
            "slow",
            &home,
            Duration::from_millis(300),
        );
        assert!(slow.unwrap_err().to_string().contains("no answer"));
    }
}
