//! The chooser: a run of the provider's lesser model that picks every turn
//! nobody asked for by name. It is shown what the forge shows on each
//! repository — unread threads, review requests, conflicting PRs, issues
//! owed an answer, when the default branch last moved, when a person was
//! last active there — and every enabled (task, repository) pair with how
//! its turns have gone, how long since the last one, what its last empty
//! turn already looked at, and what its notes say. It answers with the next
//! few turns in order — for each a pair, the model it should run on and the
//! notification threads it answers — or with none at all.
//!
//! Those turns are the queue the runner works through (see
//! `events::Pending`), and the chooser is asked again once it is empty: only
//! between turns, so it always knows how the last one went. Forge activity
//! has it asked at the next pass whatever is still queued; it is shown the
//! queue, and its answer replaces it. Off hours it is asked only when forge
//! activity wakes it. A chooser that fails — no answer in time, an answer
//! that isn't one line of JSON, no pair that is on the list — idles the
//! pass, and the next pass asks again.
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

use crate::config::ForgeKind;
use crate::events::Pending;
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

/// The most turns one answer queues. Turns run for minutes to hours, so a
/// longer queue would mostly hold picks made on a picture long out of date.
pub const QUEUE_MAX: usize = 4;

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
    /// When the user last took the pair off the chooser's queue.
    pub removed: Option<u64>,
    /// The head of the task's notes on the repository.
    pub notes: String,
}

/// Everything the chooser is asked about.
pub struct Situation<'a> {
    pub places: Vec<Place<'a>>,
    pub facts: Vec<Fact<'a>>,
    /// What is left of the queue its last answer made, which this answer
    /// replaces.
    pub queued: Vec<Chosen>,
    /// Whether the schedule's window is closed, so only someone waiting
    /// justifies a turn.
    pub off_hours: bool,
    pub models: &'a Models,
    pub now: u64,
}

/// One turn the chooser picked: a pair, the model tier the turn runs on, the
/// notification threads the turn answers, and the reason it gave, which
/// goes in the log and on the page.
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

/// The chooser's answer: the next turns in order, or none worth one (with
/// its reason).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Turns(Vec<Chosen>),
    Nothing(String),
}

/// What a pass made of the chooser.
#[derive(Debug, PartialEq, Eq)]
pub enum Consulted {
    Turn(Chosen),
    Nothing,
    /// No usable answer: the pass idles, and the next one asks again.
    Failed,
}

/// Take the next turn off the chooser's queue, or ask it for a new one. The
/// queue is used while nothing has happened on the forge since (`woken`),
/// passing over entries that are no longer `valid`; an answer of "nothing"
/// stands likewise until `quiet_until`. Otherwise `ask` is called with what
/// is still queued, and its answer replaces the queue. A failed ask empties
/// it: what is left was picked without the activity that woke the chooser,
/// and the next pass has to ask again rather than run it.
#[allow(clippy::too_many_arguments)]
pub fn consult(
    pending: &Pending,
    kind: ForgeKind,
    off_hours: bool,
    quiet_until: &mut u64,
    woken: bool,
    now: u64,
    valid: impl Fn(&Chosen) -> bool,
    ask: impl FnOnce(Vec<Chosen>) -> Result<Answer>,
) -> Consulted {
    if !woken {
        while let Some(chosen) = pending.pop_picked(kind) {
            if valid(&chosen) {
                tracing::info!(
                    "chooser: {} on {}, from its queue: {}",
                    chosen.task,
                    chosen.repo,
                    chosen.why
                );
                return Consulted::Turn(chosen);
            }
            tracing::info!(
                "chooser: {} on {} no longer runs; passing over it",
                chosen.task,
                chosen.repo
            );
        }
        if now < *quiet_until {
            return Consulted::Nothing;
        }
    }
    // A queue made inside the window is no part of an ask outside it, where
    // repeating its turns would run them off hours; the chooser is asked for
    // a new one when the window opens.
    let left = match off_hours && !pending.picked_off_hours(kind) {
        true => Vec::new(),
        false => pending.picked(kind),
    };
    let answer = ask(left);
    let turns = match answer {
        Ok(Answer::Turns(turns)) => turns,
        Ok(Answer::Nothing(why)) => {
            tracing::info!("chooser: nothing worth a turn: {why}");
            pending.set_picked(kind, off_hours, Vec::new(), now);
            *quiet_until = now.saturating_add(QUIET_SECS);
            return Consulted::Nothing;
        }
        Err(err) => {
            tracing::warn!("chooser: {err:#}; asking again next pass");
            pending.set_picked(kind, off_hours, Vec::new(), now);
            return Consulted::Failed;
        }
    };
    for (at, chosen) in turns.iter().enumerate() {
        tracing::info!(
            "chooser: {}. {} on {}: {}",
            at + 1,
            chosen.task,
            chosen.repo,
            chosen.why
        );
    }
    *quiet_until = 0;
    pending.set_picked(kind, off_hours, turns, now);
    match pending.pop_picked(kind) {
        Some(chosen) => Consulted::Turn(chosen),
        // Every pick was taken off the queue on the page while the chooser
        // was making it.
        None => Consulted::Failed,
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
        queued,
        off_hours,
        models,
        now,
    } = situation;
    let ago = |at: u64| format!("{} ago", span(now.saturating_sub(at)));
    let mut out = String::new();
    out.push_str(
        "You pick the next turns for codemine, a runner that keeps an AI agent working on a \
         set of repositories on a code forge. A turn is one task on one repository, run as \
         one agent session; it ends having changed something on the forge (completed) or \
         having found nothing worth doing (skipped). Every skipped turn costs a full \
         session, so pick the pairs most likely to do useful work.\n\n",
    );
    let _ = writeln!(
        out,
        "Your answer is a queue of up to {QUEUE_MAX} turns, run one after another in the order \
         you give. You are asked again when it is empty, or sooner if something happens on the \
         forge. Turns take from minutes to hours, so queue only what will still be worth \
         running after the ones before it, and never pad the queue: one good turn is a full \
         answer.\n"
    );
    let _ = writeln!(
        out,
        "Each turn runs on one of two models: `greater` ({}) for anything that has to get code \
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
    if !queued.is_empty() {
        out.push_str(
            "Still queued from your last answer, in order. Something has happened on the forge \
             since, and your answer replaces this queue: repeat what should stay, in the order \
             it should now run, and leave out what should not.\n",
        );
        for chosen in queued {
            let _ = writeln!(out, "- {} on {}: {}", chosen.task, chosen.repo, chosen.why);
        }
        out.push('\n');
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
        if let Some(at) = fact.removed {
            let _ = write!(
                out,
                "; the user took it off your queue {}, so leave it out unless something new \
                 there calls for it",
                ago(at)
            );
        }
        if !fact.notes.is_empty() {
            let _ = write!(out, "; notes: {}", fact.notes);
        }
        out.push('\n');
    }

    out.push_str(
        "\nYou have no tools; answer from the above alone. End your answer with exactly one \
         line of JSON and nothing after it, either\n\
         {\"turns\": [{\"task\": \"<task>\", \"repo\": \"<owner/name>\", \"model\": \
         \"greater\" or \"lesser\", \"threads\": [\"<thread id>\", ...], \"why\": \"<one \
         sentence>\"}, ...]}\n\
         with the turns in the order they should run, each naming a different candidate and the \
         repository's unread notification threads that turn answers (an empty list for none; \
         the runner marks them read once the turn ends), or\n\
         {\"turns\": [], \"why\": \"<one sentence>\"}\n\
         when none of them is worth a session.\n",
    );
    out
}

/// Read the chooser's answer out of its output: the last line that is a
/// JSON object with a `turns` list. An entry that names no candidate, or a
/// pair already in the list, is dropped, and so is everything past
/// `QUEUE_MAX`; an answer with entries and not one usable is an error.
pub fn parse(output: &str, places: &[Place], facts: &[Fact]) -> Result<Answer> {
    let answer = output
        .lines()
        .rev()
        .filter_map(|line| {
            let line = line.trim().trim_matches('`').trim();
            serde_json::from_str::<serde_json::Value>(line).ok()
        })
        .find(|value| value["turns"].is_array())
        .context("the chooser gave no answer line")?;
    let entries = answer["turns"].as_array().map_or(&[][..], Vec::as_slice);
    if entries.is_empty() {
        return Ok(Answer::Nothing(why(&answer)));
    }
    let mut turns: Vec<Chosen> = Vec::new();
    for entry in entries {
        match pick(entry, places, facts) {
            Ok(chosen) => {
                let listed = |turn: &Chosen| turn.task == chosen.task && turn.repo == chosen.repo;
                if !turns.iter().any(listed) {
                    turns.push(chosen);
                }
            }
            Err(err) => tracing::warn!("chooser: {err:#}; dropping that turn"),
        }
    }
    if turns.is_empty() {
        bail!("the chooser named no turn that runs");
    }
    turns.truncate(QUEUE_MAX);
    Ok(Answer::Turns(turns))
}

/// The reason an answer, or one turn of it, gives.
fn why(value: &serde_json::Value) -> String {
    value["why"]
        .as_str()
        .unwrap_or("no reason given")
        .to_owned()
}

/// One turn of the answer. It has to name one of `facts`; the threads it
/// names are kept only where `places` lists them unread on the picked
/// repository, since a made-up id would mark nothing read and one from
/// another repository isn't the turn's to answer.
fn pick(entry: &serde_json::Value, places: &[Place], facts: &[Fact]) -> Result<Chosen> {
    let task = entry["task"].as_str().unwrap_or_default();
    let repo = entry["repo"].as_str().unwrap_or_default();
    if !facts
        .iter()
        .any(|fact| fact.task == task && fact.repo == repo)
    {
        bail!("it picked {task:?} on {repo:?}, which is not a candidate");
    }
    let unread: Vec<&str> = places
        .iter()
        .filter(|place| place.repo == repo)
        .flat_map(|place| &place.state.threads)
        .map(|thread| thread.id.as_str())
        .collect();
    let threads = entry["threads"]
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
    Ok(Chosen {
        task: task.to_owned(),
        repo: repo.to_owned(),
        lesser: entry["model"].as_str() == Some("lesser"),
        threads,
        why: why(entry),
    })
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
            removed: None,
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

    /// The turns an answer line comes to, which has to be a list of them.
    fn turns(output: &str, facts: &[Fact]) -> Vec<Chosen> {
        match parse(output, &places(), facts).unwrap() {
            Answer::Turns(turns) => turns,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_queue_is_read_off_the_last_answer_line_in_order() {
        let facts = [fact("docs", "me/one"), fact("respond", "me/two")];
        let output = "Thinking it over.\n\
                      {\"turns\": [{\"task\": \"docs\", \"repo\": \"me/one\", \"why\": \"draft\"}]}\n\
                      ```json\n\
                      {\"turns\": [{\"task\": \"respond\", \"repo\": \"me/two\", \"model\": \"lesser\", \"threads\": [\"55\"], \"why\": \"comment\"}, {\"task\": \"docs\", \"repo\": \"me/one\"}]}\n\
                      ```\n";
        assert_eq!(
            turns(output, &facts),
            [
                Chosen {
                    task: "respond".into(),
                    repo: "me/two".into(),
                    lesser: true,
                    threads: vec!["55".into()],
                    why: "comment".into(),
                },
                // Anything but `lesser` runs on the greater model, and no
                // threads named is none.
                Chosen {
                    why: "no reason given".into(),
                    ..chosen("docs", "me/one")
                },
            ]
        );
    }

    /// Only threads the picked repository has unread are the turn's: one
    /// of another repository's, or an id nobody listed, is dropped, and a
    /// numeric id reads as its digits.
    #[test]
    fn a_pick_keeps_only_its_repositorys_threads() {
        let facts = [fact("respond", "me/one"), fact("respond", "me/two")];
        let output = r#"{"turns": [
            {"task": "respond", "repo": "me/two", "threads": [56, "55", "99", null]},
            {"task": "respond", "repo": "me/one", "threads": ["55"]}]}"#
            .replace('\n', "");
        let turns = turns(&output, &facts);
        assert_eq!(turns[0].threads, ["56", "55"]);
        assert!(turns[1].threads.is_empty());
    }

    #[test]
    fn nothing_is_an_answer() {
        let output = r#"{"turns": [], "why": "all caught up"}"#;
        assert_eq!(
            parse(output, &places(), &[fact("docs", "me/one")]).unwrap(),
            Answer::Nothing("all caught up".into())
        );
    }

    /// A turn off the list, or listed twice, costs the answer that turn
    /// and not the others; an answer with none left, or no answer line at
    /// all, is a failed ask.
    #[test]
    fn unusable_turns_are_dropped_from_the_answer() {
        let facts = [fact("docs", "me/one"), fact("bump", "me/two")];
        let output = r#"{"turns": [{"task": "docs", "repo": "me/two"}, {"task": "docs", "repo": "me/one"}, 3, {"task": "docs", "repo": "me/one"}, {"task": "bump", "repo": "me/two"}]}"#;
        let pairs: Vec<String> = turns(output, &facts)
            .into_iter()
            .map(|turn| format!("{} {}", turn.task, turn.repo))
            .collect();
        assert_eq!(pairs, ["docs me/one", "bump me/two"]);

        let parse = |output| parse(output, &places(), &facts);
        assert!(parse(r#"{"turns": [{"task": "docs", "repo": "me/two"}]}"#).is_err());
        assert!(parse(r#"{"turns": 3}"#).is_err());
        assert!(parse("I'd go with docs on me/one.").is_err());
        assert!(parse("").is_err());
    }

    #[test]
    fn a_queue_is_cut_to_its_most() {
        let repos: Vec<String> = (0..QUEUE_MAX + 2).map(|n| format!("me/{n}")).collect();
        let facts: Vec<Fact> = repos.iter().map(|repo| fact("docs", repo)).collect();
        let entries: Vec<_> = repos
            .iter()
            .map(|repo| serde_json::json!({ "task": "docs", "repo": repo }))
            .collect();
        let output = serde_json::json!({ "turns": entries }).to_string();
        assert_eq!(turns(&output, &facts).len(), QUEUE_MAX);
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
                removed: Some(now - 600),
                notes: "looked at README".into(),
                ..fact("review", "me/one")
            },
            fact("bump", "me/two"),
        ];
        let situation = Situation {
            places,
            facts,
            queued: vec![chosen("docs", "me/two")],
            off_hours: false,
            models: &models,
            now,
        };
        let prompt = prompt(&situation);
        for expected in [
            "anthropic/big",
            "anthropic/small",
            "your answer replaces this queue: repeat what should stay, in the order it should now \
             run, and leave out what should not.\n- docs on me/two: because\n",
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
             skipped); passed on: review:4@abc; the user took it off your queue 10m ago, so leave \
             it out unless something new there calls for it; notes: looked at README",
            "- bump on me/two: never run\n",
        ] {
            assert!(prompt.contains(expected), "{expected:?} not in:\n{prompt}");
        }
        assert!(!prompt.contains("window is closed"));

        let off_hours = Situation {
            off_hours: true,
            queued: Vec::new(),
            ..situation
        };
        let prompt = super::prompt(&off_hours);
        assert!(prompt.contains("The schedule's window is closed"));
        assert!(!prompt.contains("Still queued"));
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

    const KIND: ForgeKind = ForgeKind::Github;

    /// The queue is worked through in order without asking again, passing
    /// over what no longer runs, and the chooser is asked once it is empty.
    #[test]
    fn the_queue_is_worked_through_before_the_chooser_is_asked_again() {
        let pending = Pending::new();
        let asked = std::cell::Cell::new(0);
        let mut quiet_until = 0;
        let mut next = || {
            let valid = |turn: &Chosen| turn.task != "bump";
            consult(
                &pending,
                KIND,
                false,
                &mut quiet_until,
                false,
                0,
                valid,
                |left| {
                    assert!(left.is_empty());
                    asked.set(asked.get() + 1);
                    Ok(Answer::Turns(vec![
                        chosen("docs", "me/one"),
                        chosen("bump", "me/one"),
                        chosen("review", "me/two"),
                    ]))
                },
            )
        };
        assert_eq!(next(), Consulted::Turn(chosen("docs", "me/one")));
        assert_eq!(next(), Consulted::Turn(chosen("review", "me/two")));
        assert_eq!(asked.get(), 1);
        assert_eq!(next(), Consulted::Turn(chosen("docs", "me/one")));
        assert_eq!(asked.get(), 2);
    }

    /// Forge activity has the chooser asked over what is still queued, and
    /// its answer is the queue from then on; when that ask fails nothing of
    /// the old queue runs, and the next pass asks again.
    #[test]
    fn forge_activity_has_the_queue_replaced() {
        let pending = Pending::new();
        let old = vec![chosen("docs", "me/one"), chosen("bump", "me/one")];
        let mut quiet_until = 0;
        pending.set_picked(KIND, false, old.clone(), 0);
        let first = consult(
            &pending,
            KIND,
            false,
            &mut quiet_until,
            true,
            0,
            |_| true,
            |left| {
                assert_eq!(left, old);
                Ok(Answer::Turns(vec![
                    chosen("respond", "me/two"),
                    chosen("docs", "me/one"),
                ]))
            },
        );
        assert_eq!(first, Consulted::Turn(chosen("respond", "me/two")));
        assert_eq!(pending.picked(KIND), [chosen("docs", "me/one")]);

        let failed = consult(
            &pending,
            KIND,
            false,
            &mut quiet_until,
            true,
            0,
            |_| true,
            |_| bail!("timed out"),
        );
        assert_eq!(failed, Consulted::Failed);
        assert!(pending.picked(KIND).is_empty());
        assert_eq!(quiet_until, 0);
    }

    /// Off hours the chooser isn't shown what it queued inside the window,
    /// or it could have those turns run outside it; what it queued off hours
    /// it is.
    #[test]
    fn an_off_hours_ask_leaves_the_windows_queue_out() {
        let pending = Pending::new();
        let mut quiet_until = 0;
        let mut pass = |expected: Vec<Chosen>| {
            let ask = |left| {
                assert_eq!(left, expected);
                Ok(Answer::Turns(vec![
                    chosen("respond", "me/two"),
                    chosen("review", "me/one"),
                ]))
            };
            consult(
                &pending,
                KIND,
                true,
                &mut quiet_until,
                true,
                0,
                |_| true,
                ask,
            )
        };
        pending.set_picked(KIND, false, vec![chosen("docs", "me/one")], 0);
        let first = Consulted::Turn(chosen("respond", "me/two"));
        assert_eq!(pass(Vec::new()), first);
        assert_eq!(pass(vec![chosen("review", "me/one")]), first);
    }

    /// "Nothing" stands for a while, and forge activity cuts it short.
    #[test]
    fn nothing_stands_until_the_quiet_runs_out_or_the_forge_moves() {
        let pending = Pending::new();
        let asked = std::cell::Cell::new(0);
        let mut quiet_until = 0;
        let mut pass = |woken, now| {
            let nothing = consult(
                &pending,
                KIND,
                false,
                &mut quiet_until,
                woken,
                now,
                |_| true,
                |_| {
                    asked.set(asked.get() + 1);
                    Ok(Answer::Nothing("caught up".into()))
                },
            );
            assert_eq!(nothing, Consulted::Nothing);
            asked.get()
        };
        assert_eq!(pass(false, 100), 1);
        assert_eq!(pass(false, 200), 1);
        assert_eq!(pass(true, 200), 2);
        assert_eq!(pass(false, 200 + QUIET_SECS), 3);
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
