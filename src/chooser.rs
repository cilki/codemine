//! The chooser: a run of the provider's lesser model that picks every turn
//! nobody asked for by name. It is shown what the forge shows on each
//! repository — unread threads, review requests, conflicting PRs, issues
//! owed an answer, when the default branch last moved, when a person was
//! last active there — and every enabled (task, repository) pair with how
//! its turns have gone, how long since the last one, what its last empty
//! turn already looked at, and what its notes say. It answers with one pair,
//! the model the turn should run on and the notification threads the turn
//! answers, or with nothing at all.
//!
//! The chooser is asked while a turn runs, for the turn after it, so its
//! answer is waiting when the turn ends. Forge activity that lands after it
//! answered makes that answer stale, and the next pass asks again before it
//! starts anything. Off hours it is asked only when forge activity wakes
//! it. A chooser that fails — no answer in time, an answer that isn't one
//! line of JSON, a pair that isn't on the list — idles the pass, and the
//! next pass asks again.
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
use crate::models::{ModelEffort, Models};
use crate::probe::State;

/// How long the chooser may take to answer. A lesser model answers a
/// prompt this size in well under a minute; past this it is stuck.
pub const TIMEOUT: Duration = Duration::from_secs(180);

/// How long an answer of "nothing" stands. Until then a pass with no fresh
/// forge activity doesn't ask again, since every ask costs a model call; a
/// comment or a review request landing asks at once.
pub const QUIET_SECS: u64 = 30 * 60;

/// The most of a pair's notes the chooser is shown. Every enabled pair is
/// on the list, so this is what keeps a pool of a dozen repositories inside
/// a few tens of thousands of tokens.
const NOTES_SHOWN: usize = 400;

/// The most items of one kind listed per repository; the count says how
/// many more.
const ITEMS_SHOWN: usize = 8;

/// One repository of the pool, as the forge shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Place<'a> {
    pub repo: &'a str,
    pub state: State,
    /// When a person was last active on it.
    pub seen: Option<u64>,
}

/// One enabled pair, and what the runner knows about it.
#[derive(Clone, Debug, PartialEq)]
pub struct Fact<'a> {
    pub task: &'a str,
    pub repo: &'a str,
    /// What the repository shows now that the pair's last turn, which came
    /// up empty, was shown too.
    pub passed: Vec<String>,
    pub history: Option<History>,
    /// The head of the task's notes on the repository.
    pub notes: String,
}

/// Everything the chooser is asked about.
pub struct Situation<'a> {
    pub places: Vec<Place<'a>>,
    pub facts: Vec<Fact<'a>>,
    /// The turn running while the chooser is asked, whose successor it is
    /// picking.
    pub running: Option<(&'a str, &'a str)>,
    /// Whether the schedule's window is closed, so only someone waiting
    /// justifies a turn.
    pub off_hours: bool,
    pub models: &'a Models,
    pub now: u64,
}

/// What the chooser picked: a pair, the model tier the turn runs on, the
/// notification threads the turn answers, and the reason it gave, which
/// goes in the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chosen {
    pub task: String,
    pub repo: String,
    pub lesser: bool,
    /// The ids of the repository's unread threads the turn is for: what it
    /// is shown, and what the runner marks read once it answers.
    pub threads: Vec<String>,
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
    /// No usable answer: the pass idles, and the next one asks again.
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
                "chooser: picked {} on {}, which doesn't run; asking again next pass",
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
            tracing::warn!("chooser: {err:#}; asking again next pass");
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
        places,
        facts,
        running,
        off_hours,
        models,
        now,
    } = situation;
    let ago = |at: u64| format!("{} ago", span(now.saturating_sub(at)));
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
         - Someone on the forge waiting comes first: a pending review request, unread \
         notification threads (comments on the bot's PRs, issues assigned to it), the bot's \
         own PRs in conflict, issues owed an answer. Each repository lists what it has; the \
         task descriptions say which task answers what.\n\
         - A task's description may say how often it is due. Compare that with the pair's \
         last turn, and a task due when the default branch moves with when it last moved.\n\
         - Items a pair has `passed on` were shown to its last turn, which found nothing to \
         do about them; they are no reason to run that pair again until they move.\n\
         - A pair whose recent turns skipped is unlikely to do better now unless something \
         moved since: new forge items, the default branch, or a person active on the \
         repository after its last turn. Its notes say what earlier turns covered and ruled \
         out.\n\
         - Spread the turns: a pair that ran a moment ago, with nothing new, can wait.\n\
         - If nothing is worth a session, say so. That is a fine answer.\n\n",
    );
    if *off_hours {
        out.push_str(
            "The schedule's window is closed. Only someone waiting on the forge justifies a \
             turn now: a review request, or a notification thread someone is waiting on an \
             answer to. Everything else waits for the window to open; if nobody is waiting, \
             answer with nothing.\n\n",
        );
    }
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
        let description = crate::prompts::task(slug).map_or("", |task| task.description.as_str());
        let _ = writeln!(out, "## {slug}\n{description}\n");
    }

    out.push_str("Repositories, with what the forge shows on each:\n");
    for place in places {
        let state = &place.state;
        let _ = write!(out, "- {}: a person was last active ", place.repo);
        match place.seen {
            Some(at) => out.push_str(&ago(at)),
            None => out.push_str("not lately"),
        }
        match state.moved {
            Some(at) => {
                let _ = write!(out, "; the default branch last moved {}", ago(at));
            }
            None => out.push_str("; the default branch's last move is unknown"),
        }
        out.push('\n');
        let threads: Vec<String> = state
            .threads
            .iter()
            .map(|thread| {
                let what = match thread.subject {
                    crate::events::Subject::Pr => "PR",
                    _ => "issue",
                };
                let number = thread.number.map(|n| format!(" #{n}")).unwrap_or_default();
                let title = match thread.title.is_empty() {
                    true => String::new(),
                    false => format!(" \"{}\"", thread.title),
                };
                format!("thread {} on {what}{number}{title}", thread.id)
            })
            .collect();
        for (label, items) in [
            ("unread notification threads", &threads),
            ("review requested from the bot (PR@head)", &state.reviews),
            ("the bot's own PRs in conflict (PR@head)", &state.conflicts),
            (
                "issues owed an answer, not assigned to the bot (issue@updated)",
                &state.issues,
            ),
        ] {
            if items.is_empty() {
                continue;
            }
            let shown: Vec<&str> = items.iter().take(ITEMS_SHOWN).map(String::as_str).collect();
            let _ = write!(out, "  - {label}: {}", shown.join(", "));
            if items.len() > shown.len() {
                let _ = write!(out, " and {} more", items.len() - shown.len());
            }
            out.push('\n');
        }
    }

    out.push_str("\nCandidates:\n");
    for fact in facts {
        let _ = write!(out, "- {} on {}:", fact.task, fact.repo);
        match fact.history {
            Some(history) => {
                let _ = write!(
                    out,
                    " last turn {}; {} completed, {} skipped",
                    ago(history.drawn),
                    history.completed,
                    history.skipped
                );
                if history.streak > 0 {
                    let _ = write!(out, " (the latest {} in a row skipped)", history.streak);
                }
            }
            None => out.push_str(" never run"),
        }
        if !fact.passed.is_empty() {
            let shown: Vec<&str> = fact
                .passed
                .iter()
                .take(ITEMS_SHOWN)
                .map(String::as_str)
                .collect();
            let _ = write!(out, "; passed on: {}", shown.join(", "));
            if fact.passed.len() > shown.len() {
                let _ = write!(out, " and {} more", fact.passed.len() - shown.len());
            }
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
         \"lesser\", \"threads\": [\"<thread id>\", ...], \"why\": \"<one sentence>\"}\n\
         naming one of the candidates and the repository's unread notification threads the \
         turn answers (an empty list for none; the runner marks them read once the turn \
         ends), or\n\
         {\"task\": null, \"why\": \"<one sentence>\"}\n\
         when none of them is worth a session.\n",
    );
    out
}

/// Read the chooser's answer out of its output: the last line that is a
/// JSON object with a `task` member. A pick has to name one of `facts`;
/// the threads it names are kept only where `places` lists them unread on
/// the picked repository, since a made-up id would mark nothing read and
/// one from another repository isn't the turn's to answer.
pub fn parse(output: &str, places: &[Place], facts: &[Fact]) -> Result<Answer> {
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
    let unread: Vec<&str> = places
        .iter()
        .filter(|place| place.repo == repo)
        .flat_map(|place| &place.state.threads)
        .map(|thread| thread.id.as_str())
        .collect();
    let threads = answer["threads"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|id| match id {
            serde_json::Value::String(id) => Some(id.clone()),
            serde_json::Value::Number(id) => Some(id.to_string()),
            _ => None,
        })
        .filter(|id| unread.contains(&id.as_str()))
        .collect();
    Ok(Answer::Turn(Chosen {
        task: task.clone(),
        repo: repo.to_owned(),
        lesser: answer["model"].as_str() == Some("lesser"),
        threads,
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
    model: ModelEffort,
    prompt: &str,
    home: &Path,
    timeout: Duration,
) -> Result<String> {
    let (cwd, data) = (home.join("cwd"), home.join("data"));
    crate::workspace::remove(&data)?;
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
        .args(opencode.model_args(model))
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
    use crate::events::{Subject, Thread};

    fn fact<'a>(task: &'a str, repo: &'a str) -> Fact<'a> {
        Fact {
            task,
            repo,
            passed: Vec::new(),
            history: None,
            notes: String::new(),
        }
    }

    fn chosen(task: &str, repo: &str) -> Chosen {
        Chosen {
            task: task.into(),
            repo: repo.into(),
            lesser: false,
            threads: Vec::new(),
            why: "because".into(),
        }
    }

    fn thread(id: &str, subject: Subject, number: u64, title: &str) -> Thread {
        Thread {
            id: id.into(),
            stamp: "t1".into(),
            subject,
            number: Some(number),
            title: title.into(),
        }
    }

    /// `me/two` with unread threads 55 and 56.
    fn places() -> Vec<Place<'static>> {
        vec![
            Place {
                repo: "me/one",
                state: State::default(),
                seen: None,
            },
            Place {
                repo: "me/two",
                state: State {
                    threads: vec![
                        thread("55", Subject::Pr, 3, "Port it"),
                        thread("56", Subject::Issue, 4, ""),
                    ],
                    ..State::default()
                },
                seen: None,
            },
        ]
    }

    #[test]
    fn a_pick_is_read_off_the_last_answer_line() {
        let facts = [fact("docs", "me/one"), fact("respond", "me/two")];
        let output = "Thinking it over.\n\
                      {\"task\": \"docs\", \"repo\": \"me/one\", \"model\": \"greater\", \"why\": \"draft\"}\n\
                      ```json\n\
                      {\"task\": \"respond\", \"repo\": \"me/two\", \"model\": \"lesser\", \"threads\": [\"55\"], \"why\": \"comment\"}\n\
                      ```\n";
        assert_eq!(
            parse(output, &places(), &facts).unwrap(),
            Answer::Turn(Chosen {
                task: "respond".into(),
                repo: "me/two".into(),
                lesser: true,
                threads: vec!["55".into()],
                why: "comment".into(),
            })
        );
        // Anything but `lesser` runs on the greater model, and no threads
        // named is none.
        let output = r#"{"task": "docs", "repo": "me/one", "why": "x"}"#;
        assert!(matches!(
            parse(output, &places(), &facts).unwrap(),
            Answer::Turn(Chosen { lesser: false, ref threads, .. }) if threads.is_empty()
        ));
    }

    /// Only threads the picked repository has unread are the turn's: one
    /// of another repository's, or an id nobody listed, is dropped, and a
    /// numeric id reads as its digits.
    #[test]
    fn a_pick_keeps_only_its_repositorys_threads() {
        let facts = [fact("respond", "me/one"), fact("respond", "me/two")];
        let output = r#"{"task": "respond", "repo": "me/two", "threads": [56, "55", "99", null]}"#;
        let Answer::Turn(chosen) = parse(output, &places(), &facts).unwrap() else {
            panic!("no pick");
        };
        assert_eq!(chosen.threads, ["56", "55"]);
        let output = r#"{"task": "respond", "repo": "me/one", "threads": ["55"]}"#;
        let Answer::Turn(chosen) = parse(output, &places(), &facts).unwrap() else {
            panic!("no pick");
        };
        assert!(chosen.threads.is_empty());
    }

    #[test]
    fn nothing_is_an_answer() {
        let output = r#"{"task": null, "why": "all caught up"}"#;
        assert_eq!(
            parse(output, &places(), &[fact("docs", "me/one")]).unwrap(),
            Answer::Nothing("all caught up".into())
        );
    }

    /// A pick off the list, or no answer line at all, is a failed ask, not
    /// a turn.
    #[test]
    fn an_answer_that_names_no_candidate_is_an_error() {
        let facts = [fact("docs", "me/one")];
        let parse = |output| parse(output, &places(), &facts);
        assert!(parse(r#"{"task": "docs", "repo": "me/two"}"#).is_err());
        assert!(parse(r#"{"task": "bump", "repo": "me/one"}"#).is_err());
        assert!(parse(r#"{"task": 3}"#).is_err());
        assert!(parse("I'd go with docs on me/one.").is_err());
        assert!(parse("").is_err());
    }

    #[test]
    fn the_prompt_shows_every_repository_and_candidate_and_what_is_known_of_them() {
        let models = Models {
            greater: ModelEffort::test("anthropic/big"),
            lesser: ModelEffort::test("anthropic/small"),
        };
        let now = 10 * 86_400;
        let mut places = places();
        places[0].seen = Some(now - 120);
        places[0].state = State {
            reviews: vec!["4@abc".into()],
            issues: (1..=10).map(|n| format!("{n}@t")).collect(),
            moved: Some(now - 2 * 86_400),
            ..State::default()
        };
        let facts = vec![
            Fact {
                passed: vec!["review:4@abc".into()],
                history: Some(History {
                    drawn: now - 3 * 3600,
                    completed: 1,
                    skipped: 3,
                    streak: 2,
                }),
                notes: "looked at README".into(),
                ..fact("review", "me/one")
            },
            fact("bump", "me/two"),
        ];
        let situation = Situation {
            places,
            facts,
            running: Some(("docs", "me/two")),
            off_hours: false,
            models: &models,
            now,
        };
        let prompt = prompt(&situation);
        for expected in [
            "anthropic/big",
            "anthropic/small",
            "A turn of docs on me/two is running now",
            "## review\n- Review the open PRs",
            "## bump\n- This task is due about once a week",
            "- me/one: a person was last active 2m ago; the default branch last moved 2d ago\n",
            "  - review requested from the bot (PR@head): 4@abc\n",
            "  - issues owed an answer, not assigned to the bot (issue@updated): 1@t, 2@t, 3@t, \
             4@t, 5@t, 6@t, 7@t, 8@t and 2 more\n",
            "- me/two: a person was last active not lately; the default branch's last move is \
             unknown\n",
            "  - unread notification threads: thread 55 on PR #3 \"Port it\", thread 56 on \
             issue #4\n",
            "- review on me/one: last turn 3h ago; 1 completed, 3 skipped (the latest 2 in a row \
             skipped); passed on: review:4@abc; notes: looked at README",
            "- bump on me/two: never run\n",
        ] {
            assert!(prompt.contains(expected), "{expected:?} not in:\n{prompt}");
        }
        assert!(!prompt.contains("window is closed"));

        let off_hours = Situation {
            off_hours: true,
            running: None,
            ..situation
        };
        let prompt = super::prompt(&off_hours);
        assert!(prompt.contains("The schedule's window is closed"));
        assert!(!prompt.contains("is running now"));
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

    /// A chooser that errs, or picks a pair that doesn't run, fails the
    /// pass, and starts no quiet stretch: the next pass asks again.
    #[test]
    fn a_failed_ask_fails_the_pass() {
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
        assert_eq!(plan.quiet_until, 0);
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

        let output = ask(
            program,
            &version,
            ModelEffort::test("p/m"),
            "go",
            &home,
            TIMEOUT,
        )
        .unwrap();
        assert_eq!(output, "model=p/m\ncwd=cwd\n");
        let slow = ask(
            program,
            &version,
            ModelEffort::test("p/m"),
            "slow",
            &home,
            Duration::from_millis(300),
        );
        assert!(slow.unwrap_err().to_string().contains("no answer"));
    }
}
