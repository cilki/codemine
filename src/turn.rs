use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use tracing::{info, warn};
use wait_timeout::ChildExt;

use crate::chooser::{self, Consulted};
use crate::config::{Config, Forge, ForgeKind};
use crate::deliveries::{CLOCK_SLACK_SECS, Deliveries, Opened};
use crate::ledger::Ledger;
use crate::precheck;
use crate::probe;
use crate::scan::{Verdict, last_lines};
use crate::status::{Outcome, Running, Savings, Shared, Status, TokenUsage, TurnRecord, epoch_now};
use crate::workspace;

/// What a pass may pick from. A turn asked for by name always goes first;
/// the schedule's window gates the ones the chooser picks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Draw {
    /// Inside the window: the chooser picks from the whole pool, asked
    /// afresh when forge activity woke it and otherwise answering from what
    /// it said during the last turn.
    Any,
    /// Outside it: the chooser is asked only when forge activity wakes it,
    /// and told that only someone waiting justifies a turn.
    OffHours,
    /// The turns asked for by name and nothing else, as `--once --task`
    /// runs.
    Named,
}

/// Why a pass took no turn at all. The two cases differ in kind, and so has
/// to the way they are reported: one is the healthy state of a caught-up
/// runner, the other is a misconfiguration nothing but a human can clear.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Idle {
    /// Every enabled task has nothing to act on anywhere in the pool.
    NothingToDo,
    /// Not one enabled repository is listed by its forge — renamed, deleted,
    /// archived, or out of the token's reach — so there is nothing to draw
    /// from.
    NoListedRepos,
    /// The runner was paused from the web UI while the pass was under way.
    /// Whatever it picked is kept for the pass after the pause.
    Paused,
    /// The chooser gave no usable answer. The next pass asks again.
    ChooserFailed,
}

/// How a finished turn went, which the main loop acts on.
pub struct Ran {
    /// What the turn's log said about it: a usage notice holds the next
    /// turn, a proxy auth failure briefly gates turns, and a refused model
    /// blocks them until another is picked. A turn that died preparing its
    /// clone never wrote a log to read, and says nothing.
    pub verdict: Verdict,
    /// What the turn amounted to, as its record shows it: a completed one
    /// counts toward the rate limit, and after a cancelled one the main loop
    /// skips the between-turn sleep.
    pub outcome: Outcome,
    /// What the chooser answered, asked while the turn ran, about the turn
    /// after it; None when it wasn't asked. The main loop keeps it for the
    /// next pass — see `chooser::keep`.
    pub next: Option<Result<chooser::Answer>>,
}

/// What a pass came to: no turn, and why, or one ready to be run.
pub enum Drawn {
    Idle(Idle),
    Turn(Box<Started>),
}

/// A picked turn, already shown as running and holding its repository, that
/// has yet to prepare its clone and start the agent. Owned, so it can be
/// handed to the thread that runs it.
pub struct Started {
    task: String,
    repo: String,
    /// What the forge comment that asked for this turn wants it to look at.
    focus: Option<crate::events::Focus>,
    /// The unread notification threads the chooser picked the turn for, as
    /// they stood when it was picked: what it is shown, and what is marked
    /// read once it answers.
    threads: Vec<crate::events::Thread>,
    /// The rest of the pool as the pass listed it: the repositories the
    /// turn's change may be carried into — see `Turn::others`.
    others: Vec<String>,
    log_path: PathBuf,
    log: File,
    id: u64,
    wall: SystemTime,
    clock: Instant,
    /// What the repository showed when the turn was picked, which a skipped
    /// turn passes on — see `Started::run`.
    shown: Vec<String>,
    /// The `provider/model` ID the turn runs on: the lesser one when the
    /// chooser said so, the greater one otherwise.
    model: String,
    /// Whether to ask the chooser for the next turn while this one runs.
    ahead: bool,
}

impl Started {
    /// The repository the turn runs on, which no other turn may take while
    /// this one is under way.
    pub fn repo(&self) -> &str {
        &self.repo
    }

    /// The task the turn runs.
    pub fn task(&self) -> &str {
        &self.task
    }

    /// The `provider/model` ID the turn runs on.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// The id the turn is shown and recorded under.
    pub fn id(&self) -> u64 {
        self.id
    }
}

/// One turn's identity, as everything that reports on it spells it: the pair
/// the draw landed on, the clone it runs in, the log it writes, and when it
/// began. Settled once and read from everywhere after, so the activity the
/// page shows while the turn runs and the record it lists afterwards cannot
/// disagree about which turn they are describing — those were two separate
/// spellings of the same five fields, built a hundred and fifty lines apart,
/// plus a third for a turn that died preparing its clone.
struct Turn<'a> {
    task: &'a str,
    forge: &'a Forge,
    repo: &'a str,
    /// What the forge comment that asked for this turn wants it to look at.
    focus: Option<&'a crate::events::Focus>,
    /// The unread notification threads the chooser picked the turn for: see
    /// `Started::threads`.
    threads: &'a [crate::events::Thread],
    /// The repository's persistent clone: the agent's working directory.
    dir: PathBuf,
    /// The rest of the pool: the repositories a change that can't be made
    /// whole in `repo` may be carried into, each as a PR of its own.
    others: Vec<&'a str>,
    /// Where the agent clones the ones it needs: see
    /// `workspace::scratch_dir`.
    scratch: PathBuf,
    /// What earlier turns of the task on the repository left for this one,
    /// and what this one leaves for the next: see `workspace::notes_path`.
    notes: PathBuf,
    /// The turn's log under `<workspace>/logs`, which the page tails while
    /// the turn runs and serves in full once it is over.
    log_path: PathBuf,
    /// The turn's identifier: what its log is named after and what the page
    /// asks for it by. See `next_id`.
    id: u64,
    /// When the turn began by the wall clock: what the page shows, and what
    /// the token and rtk scans and the delivery listing count from.
    wall: SystemTime,
    /// ...and by a monotonic one, for the duration the record carries.
    clock: Instant,
}

impl Turn<'_> {
    fn forge_name(&self) -> &'static str {
        self.forge.kind.name()
    }

    /// The turn's start in epoch seconds.
    fn started(&self) -> u64 {
        self.wall.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
    }

    fn elapsed(&self) -> u64 {
        self.clock.elapsed().as_secs()
    }

    /// What the page shows while the turn runs.
    fn running(&self) -> Running {
        Running {
            task: self.task.to_owned(),
            repo: self.repo.to_owned(),
            forge: self.forge_name().into(),
            log_path: self.log_path.clone(),
            cancel_requested: false,
            id: self.id,
            started: self.started(),
            tokens: None,
            rtk: None,
        }
    }

    /// Hand the finished turn to the status and the ledger: the tail of its
    /// log becomes what an idle page shows, the turn joins the list and the
    /// totals, and the chooser is shown how it went next time. The one place a turn is recorded, whether it ran to the end or
    /// never got past preparing its clone — a pair whose clone won't prepare
    /// has had its turn too, and shouldn't look as if it never had one.
    ///
    /// Whatever it `opened` is kept in `ledger` too, which follows it until
    /// it is merged or closed. What comes back is the part of `opened` that
    /// is this turn's alone: the rest an earlier turn already recorded inside
    /// the clock slack. That part is also all the turn's record lists, or a
    /// PR opened in the last of one turn showed under the next one as well.
    #[allow(clippy::too_many_arguments)]
    fn finish(
        &self,
        status: &Shared,
        ledger: &Deliveries,
        weights: &Ledger,
        tail: &str,
        outcome: Outcome,
        spent: Spent,
        opened: Vec<Opened>,
    ) -> Vec<Opened> {
        weights.record(
            self.task,
            self.forge.kind,
            self.repo,
            self.started(),
            outcome,
        );
        let own = ledger.record_turn(
            self.forge.kind,
            self.repo,
            self.task,
            self.started(),
            &opened,
        );
        let record = TurnRecord {
            task: self.task.to_owned(),
            repo: self.repo.to_owned(),
            forge: self.forge_name().into(),
            id: self.id,
            started: self.started(),
            duration_secs: self.elapsed(),
            outcome,
            tokens: spent.tokens,
            deliveries: own.clone(),
            log_path: self.log_path.clone(),
        };
        Status::update(status, |s| {
            s.log_tail = last_lines(tail, 100).to_owned();
            s.running.retain(|running| running.id != self.id);
            s.record_turn(record, spent.rtk.as_ref());
        });
        own
    }

    /// Append the turn's receipt to the description of each PR and issue it
    /// opened, on whichever repository that was. Best-effort like
    /// `delivered`: a forge that refuses the edit costs the receipt, never
    /// the turn.
    fn post_receipts(&self, model: &str, spent: &Spent, own: &[Opened]) {
        if own.is_empty() {
            return;
        }
        let receipt = crate::receipt::Receipt {
            task: self.task,
            model,
            started: self.started(),
            duration_secs: self.elapsed(),
            tokens: spent.tokens.as_ref(),
            rtk: spent.rtk.as_ref(),
        }
        .render();
        for opened in own {
            let edited = precheck::edit_body(
                self.forge,
                &opened.repo,
                opened.kind,
                opened.number,
                |body| crate::receipt::append(body, &receipt),
            );
            if let Err(err) = edited {
                warn!("failed to add the turn receipt to {}: {err:#}", opened.url);
            }
        }
    }
}

/// Pick the next turn, with every repository in `busy` — the ones a turn is
/// already running on — left out: two turns in one clone would reset and
/// branch each other's working tree. A run-now request or queued activity
/// for a busy repository stays queued for a later pass instead of being
/// dropped, and so does whatever was picked if the runner is paused while
/// the pass is under way. A picked turn is shown as running from here on,
/// and its log is open. `opencode` is the version the chooser is started
/// with, `draw` is what the pass may pick from — see `Draw`. `marks` is what
/// each pair has already passed on, which the chooser is shown, and
/// `weights` each pair's history. `plan` is what the chooser said that this
/// pass and the next act on.
///
/// A turn asked for by name on a free repository runs first. Otherwise the
/// chooser picks the pair from the free repositories — see `chooser` — and
/// the picked turn asks it again while it runs, for the one after it.
/// Without an answer from it the pass takes no turn.
#[allow(clippy::too_many_arguments)]
pub fn draw(
    cfg: &Config,
    opencode: &crate::opencode::Version,
    status: &Shared,
    pending: &crate::events::Pending,
    marks: &probe::Marks,
    weights: &Ledger,
    draw: Draw,
    busy: &BTreeSet<String>,
    plan: &mut chooser::Plan,
) -> Result<Drawn> {
    let forge = &cfg.forge;
    let pool = pool(forge)?;
    if pool.is_empty() {
        // An empty enabled set is a settings problem and never reaches here;
        // what does is an enabled repository the forge no longer lists —
        // renamed, deleted, or out of the token's reach. The caller reports
        // it, since it is the one that knows how to show a blocker.
        return Ok(Drawn::Idle(Idle::NoListedRepos));
    }
    let free: Vec<String> = pool
        .iter()
        .filter(|repo| !busy.contains(*repo))
        .cloned()
        .collect();
    let now = epoch_now();
    // Taken first: the user named the pair.
    let requested = requested(forge, &pool, &free, pending);
    // Activity waiting on a busy repository can't be answered yet, so it
    // doesn't wake the chooser.
    let woken = pending
        .activity()
        .iter()
        .any(|(kind, repo)| *kind == forge.kind && free.contains(repo));
    let consulted = match (&requested, draw) {
        (Some(_), _) | (None, Draw::Named) => None,
        // Off hours only forge activity is worth asking about, and an
        // answer stored from inside the window is not an answer to it.
        (None, Draw::OffHours) if !woken => None,
        (None, Draw::Any | Draw::OffHours) => Some(chooser::consult(
            plan,
            woken,
            now,
            |chosen| resolve(forge, &free, chosen).is_some(),
            || {
                let probe = probe::Probe::new(marks, forge);
                let situation = situation(
                    cfg,
                    &free,
                    &probe,
                    weights,
                    None,
                    draw == Draw::OffHours,
                    now,
                );
                ask_chooser(cfg, opencode, status, situation)
            },
        )),
    };
    if consulted.is_some() {
        // The activity that woke the chooser has had its answer, whatever
        // it was: left queued it would cut every sleep short and ask again
        // at once.
        answered(pending, forge.kind, &pool, &free);
    }
    let (task, repo, focus, chosen) = match (&requested, consulted) {
        (Some((request, repo)), _) => (request.task, *repo, request.focus.clone(), None),
        (None, Some(Consulted::Turn(chosen))) => match resolve(forge, &free, &chosen) {
            Some((task, repo)) => (task, repo, None, Some(chosen)),
            None => return Ok(Drawn::Idle(Idle::ChooserFailed)),
        },
        (None, Some(Consulted::Failed)) => return Ok(Drawn::Idle(Idle::ChooserFailed)),
        (None, Some(Consulted::Nothing) | None) => return Ok(Drawn::Idle(Idle::NothingToDo)),
    };
    // The main loop asks before every pass, but a pass spends a while on the
    // forge — the listing, then the chooser's reading of it — before it has
    // a turn to start, and a pause clicked meanwhile must not be answered
    // with one.
    if status.lock().paused {
        match chosen {
            // The chooser's pick came off no queue, and is kept for the
            // pass after the pause, as the request queue keeps its own.
            Some(chosen) => plan.next = Some(chosen),
            None => {
                if let Some((request, _)) = requested {
                    pending.return_request(request);
                }
            }
        }
        return Ok(Drawn::Idle(Idle::Paused));
    }
    let model = match chosen.as_ref().is_some_and(|chosen| chosen.lesser) {
        true => cfg.models.lesser.clone(),
        false => cfg.models.greater.clone(),
    };

    let id = next_id();
    let (log_path, log) = open_log(&cfg.workspace.join("logs"), id)?;
    // What the repository shows as the turn starts, read before the agent
    // can move it: what it passes on if it comes up empty, and the threads
    // the chooser picked it for as they stand now, before any is answered.
    let probe = probe::Probe::new(marks, forge);
    let shown = probe.state(repo).items();
    let threads: Vec<crate::events::Thread> = match &chosen {
        Some(chosen) => probe
            .threads(repo)
            .into_iter()
            .filter(|thread| chosen.threads.contains(&thread.id))
            .collect(),
        None => Vec::new(),
    };
    let started = Started {
        task: task.to_owned(),
        repo: repo.to_owned(),
        focus,
        threads,
        others: pool
            .iter()
            .filter(|other| other.as_str() != repo)
            .cloned()
            .collect(),
        log_path,
        log,
        id,
        wall: SystemTime::now(),
        clock: Instant::now(),
        shown,
        model: model.clone(),
        // Off hours there is no next automatic turn to pick.
        ahead: plan.ahead && draw == Draw::Any,
    };
    let turn = started.turn(cfg);
    info!(
        "new task: {} ({task} on {} {repo}, on {model})",
        turn.dir.display(),
        turn.forge_name()
    );
    Status::update(status, |s| s.running.push(turn.running()));
    Ok(Drawn::Turn(Box::new(started)))
}

impl Started {
    fn turn<'a>(&'a self, cfg: &'a Config) -> Turn<'a> {
        Turn {
            task: &self.task,
            forge: &cfg.forge,
            repo: &self.repo,
            focus: self.focus.as_ref(),
            threads: &self.threads,
            dir: workspace::repo_dir(&cfg.workspace, cfg.forge.kind.name(), &self.repo),
            others: self.others.iter().map(String::as_str).collect(),
            scratch: workspace::scratch_dir(&cfg.workspace, self.id),
            notes: workspace::notes_path(
                &cfg.workspace,
                cfg.forge.kind.name(),
                &self.repo,
                &self.task,
            ),
            log_path: self.log_path.clone(),
            id: self.id,
            wall: self.wall,
            clock: self.clock,
        }
    }

    /// Run the picked turn against the repository's workspace clone and
    /// report how it went. The clone survives across turns, and so does the
    /// turn's log under `<workspace>/logs`, for as long as the process runs.
    /// `opencode` is the version the agent is started with, which settles
    /// its flags, `ledger` is where what the turn delivered is kept, and
    /// `in_use` is where it marks its directories as not to be cleared.
    /// However it ends, the turn is off the page's running list when this
    /// returns.
    #[allow(clippy::too_many_arguments)]
    pub fn run(
        self,
        cfg: &Config,
        opencode: &crate::opencode::Version,
        status: &Shared,
        marks: &probe::Marks,
        ledger: &Deliveries,
        weights: &Ledger,
        in_use: &crate::disk::InUse,
    ) -> Result<Ran> {
        let id = self.id;
        let ran = self.run_inner(cfg, opencode, status, marks, ledger, weights, in_use);
        // `finish` already took it off on every path that records the turn;
        // this is for the ones that fail before it can, which would leave the
        // repository shown as busy for good.
        if ran.is_err() {
            Status::update(status, |s| s.running.retain(|running| running.id != id));
        }
        ran
    }

    #[allow(clippy::too_many_arguments)]
    fn run_inner(
        &self,
        cfg: &Config,
        opencode: &crate::opencode::Version,
        status: &Shared,
        marks: &probe::Marks,
        ledger: &Deliveries,
        weights: &Ledger,
        in_use: &crate::disk::InUse,
    ) -> Result<Ran> {
        let mut log = self.log.try_clone()?;
        let turn = self.turn(cfg);
        let (forge, task, repo) = (&cfg.forge, turn.task, turn.repo);

        // Before the clone is touched, and until the turn is over: the disk
        // monitor clears whatever isn't leased.
        let _lease = in_use.lease(vec![turn.dir.clone(), turn.scratch.clone()]);
        // Until the turn is over too: whoever is waiting on it sees it started.
        let _working = crate::eyes::Working::on(forge, repo, turn.threads, turn.focus);
        // A failed preparation (deleted repository, network blip, ...) fails
        // the turn, not the runner.
        let prepared = workspace::prepare(&cfg.workspace, forge, repo, &turn.dir, &log);
        if let Err(err) = &prepared {
            let elapsed = turn.elapsed();
            // The log is all the web UI shows of the turn, and git's own
            // output stops wherever git was stopped — a timed-out clone ends
            // at `Cloning into ...` — so the reason goes in after it.
            if let Err(write) = note(
                &mut log,
                &format!("failed to prepare {repo} after {elapsed}s: {err:#}"),
            ) {
                warn!("failed to write to the turn log: {write:#}");
            }
            let tail = read_tail(&mut log, 64 * 1024)?;
            warn!(
                "failed to prepare {repo} in {elapsed}s: {err:#}\n{}",
                last_lines(&tail, 20)
            );
            let spent = Spent::default();
            let failed = Outcome::Failed;
            turn.finish(status, ledger, weights, &tail, failed, spent, Vec::new());
            return Ok(Ran {
                verdict: Verdict::default(),
                outcome: Outcome::Failed,
                next: None,
            });
        }
        // Whether the clone has a codegraph index, which is whether the
        // prompt recommends exploring it.
        let indexed = prepared.unwrap_or(false);

        // Notes are a convenience: a turn whose notes directory can't be made
        // still runs, it just has nowhere to leave them.
        // The task's own file and the two every task shares: the repository's
        // next to it, the runner's at the top of the notes directory.
        let notes = [
            turn.notes.clone(),
            workspace::repo_notes_path(&cfg.workspace, forge.kind.name(), repo),
            workspace::runner_notes_path(&cfg.workspace),
        ];
        for path in &notes {
            if let Err(err) = workspace::prepare_notes(path) {
                warn!("{err:#}");
            }
        }
        // Likewise the scratch directory, which only a turn whose change
        // spans repositories ever clones into: without it that turn has to
        // make the directory itself.
        if let Err(err) = workspace::private_dir(&turn.scratch) {
            warn!("{err:#}");
        }
        let mut child = spawn_agent(cfg, opencode, &self.model, &turn, indexed, &log)?;
        // The chooser is asked for the next turn while this one runs, so its
        // answer is waiting when this one ends.
        let (supervised, next) = std::thread::scope(|scope| {
            let next = self.ahead.then(|| {
                scope.spawn(|| {
                    // A probe of its own: one holds its readings for one thread.
                    let probe = probe::Probe::new(marks, forge);
                    let now = epoch_now();
                    // The repositories another turn is running on can't be
                    // picked next; this turn's own will be free by then.
                    let busy: BTreeSet<String> = status
                        .lock()
                        .running
                        .iter()
                        .filter(|running| running.id != self.id)
                        .map(|running| running.repo.clone())
                        .collect();
                    let pool: Vec<String> = std::iter::once(&self.repo)
                        .chain(&self.others)
                        .filter(|repo| !busy.contains(*repo))
                        .cloned()
                        .collect();
                    let running = Some((task, repo));
                    ask_chooser(
                        cfg,
                        opencode,
                        status,
                        situation(cfg, &pool, &probe, weights, running, false, now),
                    )
                })
            });
            let supervised = supervise(cfg, status, &turn, &mut child);
            let next = next.map(|asking| {
                asking
                    .join()
                    .unwrap_or_else(|_| Err(anyhow!("the chooser's thread panicked")))
            });
            (supervised, next)
        });
        let (exit, canceled, spent) = supervised?;
        let elapsed = turn.elapsed();
        // The clones in it were the turn's alone, and whatever it meant to
        // keep of them it pushed: left behind they are a build tree per turn.
        if let Err(err) = std::fs::remove_dir_all(&turn.scratch)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            warn!("failed to remove {}: {err}", turn.scratch.display());
        }
        for path in &notes {
            if let Err(err) = workspace::cap_notes(path, workspace::NOTES_CAP) {
                warn!("{err:#}");
            }
        }

        let tail = read_tail(&mut log, 64 * 1024)?;
        let verdict = Verdict::read(&tail);
        let outcome = outcome_of(exit, canceled, &verdict, elapsed, &tail);

        // A turn that came up empty has passed on everything its repository
        // showed, and the chooser is told so until it moves. A completed turn
        // passes on nothing: what it handled has left the forge's listings by
        // itself. A turn that failed, timed out, or was cancelled never got to
        // answer, and leaves what was passed on before as it was.
        match outcome {
            Outcome::Skipped => marks.pass(task, forge.kind, repo, &self.shown),
            Outcome::Completed => marks.pass(task, forge.kind, repo, &[]),
            Outcome::Failed | Outcome::Timeout | Outcome::Canceled => {}
        }
        // Either answer covers the threads the turn was picked for, so the
        // runner marks them read rather than trusting the agent to.
        if matches!(outcome, Outcome::Completed | Outcome::Skipped) {
            crate::events::mark_shown_read(forge, repo, turn.threads);
        }

        let opened = match outcome {
            Outcome::Completed => delivered(&turn),
            _ => Vec::new(),
        };
        let own = turn.finish(
            status,
            ledger,
            weights,
            &tail,
            outcome,
            spent.clone(),
            opened,
        );
        turn.post_receipts(&self.model, &spent, &own);

        Ok(Ran {
            verdict,
            outcome,
            next,
        })
    }
}

/// Take the queued activity the chooser has just answered for off the
/// queue: the entries on `free` repositories, which it was shown. Entries on
/// a repository a turn is running on go back, ahead of anything queued
/// since, for a pass once that turn is over; the rest (another forge, a
/// repository no longer enabled) are dropped.
fn answered(pending: &crate::events::Pending, kind: ForgeKind, pool: &[String], free: &[String]) {
    let mut deferred = crate::events::Deferred::default();
    while let Some((queued, repo)) = pending.pop() {
        if queued == kind && pool.contains(&repo) && !free.contains(&repo) {
            deferred.activity.push((queued, repo));
        }
    }
    pending.defer(deferred);
}

/// What a completed turn delivered: the PRs and issues the bot opened since
/// the turn started, on its own repository and on every other one in the
/// pool — a change that spans repositories is delivered as a PR on each, and
/// nothing but the forge says which ones the agent went to. Only a completed
/// turn is asked about, since only one of those claims to have changed
/// anything on the forge, so the request per repository is paid once per
/// turn that counts toward the rate limit.
fn delivered(turn: &Turn) -> Vec<Opened> {
    let since = turn.started().saturating_sub(CLOCK_SLACK_SECS);
    let repos = std::iter::once(turn.repo).chain(turn.others.iter().copied());
    opened_across(repos, |repo| {
        precheck::opened_since(turn.forge, repo, since)
    })
}

/// What `opened` finds on each of `repos`, the turn's own first. Best-effort
/// one repository at a time: a listing the forge can't answer costs the turn
/// its links there, not the ones on the other repositories, and not the turn.
fn opened_across<'a>(
    repos: impl Iterator<Item = &'a str>,
    opened: impl Fn(&str) -> Result<Vec<Opened>>,
) -> Vec<Opened> {
    repos
        .flat_map(|repo| {
            opened(repo).unwrap_or_else(|err| {
                warn!("failed to list what the turn opened on {repo}: {err:#}");
                Vec::new()
            })
        })
        .collect()
}

/// The chooser's pick as the pool spells it, or None when the pick names a
/// repository outside the pool or a task that isn't on for it.
fn resolve<'a>(
    forge: &'a Forge,
    pool: &'a [String],
    chosen: &chooser::Chosen,
) -> Option<(&'a str, &'a str)> {
    let repo = pool.iter().find(|repo| **repo == chosen.repo)?;
    let task = forge
        .repos
        .get(repo)?
        .iter()
        .find(|task| **task == chosen.task)?;
    Some((task, repo))
}

/// Everything the chooser is shown about the pool, read now: what the forge
/// shows on each repository and when a person was last active there, and
/// every enabled pair with what it passed on, its history in the ledger,
/// and the head of its notes. `running` is the turn under way, if any, and
/// `off_hours` whether the schedule's window is closed.
fn situation<'a>(
    cfg: &'a Config,
    pool: &'a [String],
    probe: &probe::Probe,
    weights: &Ledger,
    running: Option<(&'a str, &'a str)>,
    off_hours: bool,
    now: u64,
) -> chooser::Situation<'a> {
    let forge = &cfg.forge;
    let mut places = Vec::new();
    let mut facts = Vec::new();
    for repo in pool {
        let state = probe.state(repo);
        let items = state.items();
        for task in forge.repos.get(repo).into_iter().flatten() {
            facts.push(chooser::Fact {
                task,
                repo,
                passed: probe.passed(task, repo, &items),
                history: weights.history(task, forge.kind, repo),
                notes: chooser::notes_head(&workspace::notes_path(
                    &cfg.workspace,
                    forge.kind.name(),
                    repo,
                    task,
                )),
            });
        }
        places.push(chooser::Place {
            repo,
            state,
            seen: crate::humans::last_seen(forge, repo),
        });
    }
    chooser::Situation {
        places,
        facts,
        running,
        off_hours,
        models: &cfg.models,
        now,
    }
}

/// Ask the chooser about `situation`, on the lesser model, with `status`
/// showing that it runs.
fn ask_chooser(
    cfg: &Config,
    opencode: &crate::opencode::Version,
    status: &Shared,
    situation: chooser::Situation,
) -> Result<chooser::Answer> {
    let output = Status::while_choosing(status, || {
        chooser::ask(
            "opencode",
            opencode,
            &cfg.models.lesser,
            &chooser::prompt(&situation),
            &chooser::home(&cfg.workspace),
            chooser::TIMEOUT,
        )
    })?;
    chooser::parse(&output, &situation.places, &situation.facts)
}

/// Everything the draw may choose from: every enabled repository the forge
/// still lists and hasn't archived.
fn pool(forge: &Forge) -> Result<Vec<String>> {
    let listing = list_repos(forge)
        .with_context(|| format!("failed to list {}'s repositories", forge.kind.name()))?;
    Ok(listing
        .repos
        .into_iter()
        .filter(|repo| forge.repos.contains_key(repo))
        .collect())
}

/// The first run-now request that can run, with its repository as the pool
/// spells it: the user named the pair, so nothing about what the task found
/// before holds it back and the task needn't even be ticked for the
/// repository. A request for a repository outside the pool, or on another
/// forge, is dropped with a warning. A request that came from a forge
/// comment carries what the comment asked the turn to look at.
///
/// `free` is the part of `pool` no turn is running on, and the only part a
/// request is taken for. One for a repository in the pool but not free is
/// neither taken nor dropped: it goes back on the queue, in the order it
/// came off, for the pass after that turn is over.
fn requested<'a>(
    forge: &Forge,
    pool: &[String],
    free: &'a [String],
    pending: &crate::events::Pending,
) -> Option<(crate::events::Request, &'a str)> {
    let mut deferred = crate::events::Deferred::default();
    let taken = take_request(forge, pool, free, pending, &mut deferred);
    pending.defer(deferred);
    taken
}

fn take_request<'a>(
    forge: &Forge,
    pool: &[String],
    free: &'a [String],
    pending: &crate::events::Pending,
    deferred: &mut crate::events::Deferred,
) -> Option<(crate::events::Request, &'a str)> {
    while let Some(request) = pending.pop_request() {
        if request.kind != forge.kind {
            continue;
        }
        let Some(repo) = free.iter().find(|name| **name == request.repo) else {
            if pool.contains(&request.repo) {
                deferred.requests.push(request);
                continue;
            }
            warn!(
                "run now: {} is not an enabled repository {} lists; dropping {} on it",
                request.repo,
                forge.kind.name(),
                request.task
            );
            continue;
        };
        match &request.focus {
            Some(focus) => info!(
                "run now: {} on {repo}, as @{} asked in {}",
                request.task, focus.author, focus.url
            ),
            None => info!("run now: {} on {repo}, as asked", request.task),
        }
        return Some((request, repo));
    }
    None
}

/// The next turn id `next_id` hands out.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// A fresh turn id: one more than the last, whether this process or an
/// earlier one handed it out (see `resume_ids_after`). The start second used
/// to double as the id, which only held while turns never start within the
/// same second of each other; a counter keeps holding once they can.
fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// Carry on counting past `last`, the largest id the restored history holds,
/// so a new turn never takes the name of a log a kept record still points at.
pub fn resume_ids_after(last: u64) {
    NEXT_ID.fetch_max(last + 1, Ordering::Relaxed);
}

/// Create the turn's log and the directory it lives in. Opened for reading as
/// well as writing: the runner tails the same handle for the page while the
/// agent appends to it.
///
/// Owner-only, like the directory holding it. A turn log is the agent's whole
/// session transcript — the contents of a private repository, the output of
/// every command it ran, and whatever of its environment a tool happened to
/// print — and the runner's own secrets are already kept out of reach of
/// other local users, so this must not be the way back in. The mode applies
/// only on creation, which is every log: `Status::restore` deletes the logs
/// no kept record names at startup, and `next_id` never hands out an id at
/// or below one on record, so a name can never be reused.
fn open_log(logs_dir: &Path, id: u64) -> Result<(PathBuf, File)> {
    workspace::private_dir(logs_dir)?;
    let path = logs_dir.join(format!("{id}.log"));
    let log = File::options()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("failed to create {}", path.display()))?;
    Ok((path, log))
}

/// Start the agent on the turn. codemine confines nothing itself: whatever
/// runs it (a container, a VM, a dedicated user) is the boundary, and it is
/// up to the deployment to draw one.
fn spawn_agent(
    cfg: &Config,
    opencode: &crate::opencode::Version,
    model: &str,
    turn: &Turn,
    indexed: bool,
    log: &File,
) -> Result<Child> {
    // Commits are attributed to the model that authored them; the email comes
    // from the forge's account via identity::resolve.
    let author = crate::settings::model_author_name(model);
    Command::new("opencode")
        .arg("run")
        // Which flags keep the session private and pre-approved depends on the
        // opencode: see `Version::run_flags`.
        .args(opencode.run_flags())
        .args(["--model", model])
        // One argument, so a clone path with spaces in it stays whole.
        .arg(crate::prompts::sweep_prompt(
            &crate::prompts::Assignment {
                task: turn.task,
                repo: turn.repo,
                forge: turn.forge_name(),
                dir: &turn.dir,
                notes: &turn.notes,
                others: &crate::prompts::other_tasks(turn.task, |task| {
                    turn.forge.runs(task, turn.repo)
                }),
                repos: &turn.others,
                scratch: &turn.scratch,
                notes_dir: &workspace::notes_dir(&cfg.workspace),
                threads: turn.threads,
            },
            indexed,
            turn.focus,
        ))
        // Own process group, so the timeout can take down the whole tree.
        .process_group(0)
        .current_dir(&turn.dir)
        // current_dir() changes the real working directory but not the
        // inherited $PWD, and anything trusting the variable over getcwd
        // would resolve the runner's own launch directory instead.
        .env("PWD", &turn.dir)
        .env("NO_COLOR", "1")
        // rtk's telemetry is opt-in and already off; this is the hard switch,
        // so the agent can't report what it ran however rtk is configured.
        .env("RTK_TELEMETRY_DISABLED", "1")
        // Headless runs auto-reject permission prompts, so every tool the
        // agent needs has to be pre-approved (on 2.x `--auto` is the
        // fallback). Whatever runs codemine is the real boundary, and
        // legitimate work (cargo's registry, tool caches) lives outside the
        // clone, so opencode's own external-directory gate stays open too.
        .env(
            "OPENCODE_PERMISSION",
            r#"{"edit":"allow","bash":"allow","webfetch":"allow","external_directory":"allow"}"#,
        )
        // The agent's skills run gh/glab inside the session; the forge's
        // auth has to reach them since nothing is in the process env.
        .envs(cfg.forge.env())
        .env("GIT_AUTHOR_NAME", &author)
        .env("GIT_AUTHOR_EMAIL", &turn.forge.email)
        .env("GIT_COMMITTER_NAME", &author)
        .env("GIT_COMMITTER_EMAIL", &turn.forge.email)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log.try_clone()?))
        .spawn()
        .context("failed to spawn opencode")
}

/// What a turn cost and what rtk saved it, each None when its source
/// couldn't be read.
#[derive(Default, Clone, PartialEq)]
struct Spent {
    tokens: Option<TokenUsage>,
    rtk: Option<Savings>,
}

/// Wait for the agent, killing its process group if the timeout runs out or
/// the web UI asks for the turn to be cut short. How it ended comes back as
/// the exit status (None when it was killed), whether the kill was the cancel
/// button's, and what the turn spent.
///
/// Waited in short hops rather than one long one, resampling what the turn
/// has spent between them: opencode records each message as it goes, so the
/// page can watch the cost climb instead of learning it at the end. The
/// samples come off one [`usage::Sampler`](crate::usage::Sampler), which
/// carries the sum from hop to hop and so reads only what the agent recorded
/// since the previous one. rtk's savings are resampled on the same hops.
fn supervise(
    cfg: &Config,
    status: &Shared,
    turn: &Turn,
    child: &mut Child,
) -> Result<(Option<ExitStatus>, bool, Spent)> {
    let run_start = Instant::now();
    let mut usage = crate::usage::Sampler::new(turn.wall);
    let savings = crate::savings::Sampler::new(turn.wall, &[&turn.dir, &turn.scratch]);
    // Each figure resampled over the last good one, so a failed read
    // (opencode mid-write, say) leaves that up rather than blinking the
    // figure away — on the page as much as in the record.
    let mut resample = |last: &Spent| Spent {
        tokens: usage.sample().or_else(|| last.tokens.clone()),
        rtk: savings.sample().or_else(|| last.rtk.clone()),
    };
    let mut spent = Spent::default();
    let mut canceled = false;
    let exit = loop {
        // Checked first so a cancel clicked during preparation lands too.
        if status
            .lock()
            .running_mut(Some(turn.id))
            .is_some_and(|running| running.cancel_requested)
        {
            canceled = true;
            break None;
        }
        let left = cfg.turn_timeout.saturating_sub(run_start.elapsed());
        if left.is_zero() {
            break None;
        }
        if let Some(exit) = child.wait_timeout(SAMPLE_INTERVAL.min(left))? {
            break Some(exit);
        }
        let next = resample(&spent);
        if next != spent {
            Status::update(status, |s| {
                if let Some(running) = s.running_mut(Some(turn.id)) {
                    running.tokens = next.tokens.clone();
                    running.rtk = next.rtk.clone();
                }
            });
            spent = next;
        }
    };
    // A killed turn takes its tree down with it, and so does one that exited:
    // the leader exiting says nothing about what it started in the
    // background, which left alone outlives the turn and keeps writing into
    // the clone.
    if workspace::kill_group(child.id() as i32) && exit.is_some() {
        warn!("the agent left processes running; stopped them");
    }
    // One last sample, after the tree is down and so after opencode has
    // written whatever it had left: the answer the turn is recorded with.
    // Nothing is lost if this one fails — the sampler still holds what the
    // hops above counted. Likewise for rtk, whose last command may have
    // finished recording only as the tree went down.
    Ok((exit, canceled, resample(&spent)))
}

/// What the finished turn amounts to, and the one line the runner says about
/// it. How it ended outranks what it said: a turn killed by the cancel button
/// or the timeout is that, whatever markers its log carries, and a nonzero
/// exit (or a session that died on an error report behind a zero one) is a
/// failure before it is anything else.
fn outcome_of(
    exit: Option<ExitStatus>,
    canceled: bool,
    verdict: &Verdict,
    elapsed: u64,
    tail: &str,
) -> Outcome {
    match exit {
        None if canceled => {
            info!("canceled after {elapsed}s");
            Outcome::Canceled
        }
        None => {
            warn!("timed out after {elapsed}s");
            Outcome::Timeout
        }
        Some(exit) if !exit.success() || verdict.died => {
            warn!(
                "failed with status {} in {elapsed}s:\n{}",
                exit.code().unwrap_or(-1),
                last_lines(tail, 20)
            );
            Outcome::Failed
        }
        Some(_) if verdict.completed => {
            info!("ok in {elapsed}s");
            Outcome::Completed
        }
        Some(_) => {
            info!("skipped in {elapsed}s");
            Outcome::Skipped
        }
    }
}

/// How often a running turn's token usage is resampled. Frequent enough to
/// read as live, rare enough that the scan is noise next to the agent.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(5);

const PAGE_SIZE: usize = 50;

/// One forge's repository listing, as `<owner>/<repo>` paths.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Listing {
    /// The repositories that may be shown and worked on.
    pub repos: Vec<String>,
    /// Archived repositories, which are never shown or drawn. They are kept
    /// apart rather than dropped so that an enabled repository that was
    /// archived can be told from one the forge simply stopped listing: the
    /// latter stays visible in the picker, the former is hidden with the rest.
    pub archived: BTreeSet<String>,
}

/// The repositories the bot can reach on a forge. Queried fresh each turn so
/// new repositories join the pool without a restart. Names the forge reports
/// that aren't usable as a path are dropped here, and archived repositories
/// are set apart here, which is the one chokepoint every consumer draws from.
pub fn list_repos(forge: &Forge) -> Result<Listing> {
    let field = match forge.kind {
        ForgeKind::Gitea | ForgeKind::Github => "full_name",
        ForgeKind::Gitlab => "path_with_namespace",
    };
    let mut listing = Listing::default();
    for row in list_rows(forge)? {
        let Some((repo, archived)) = listed_repo(&row, field) else {
            continue;
        };
        if !safe_repo_path(&repo) {
            warn!(
                "ignoring unusable repository name from {}: {repo:?}",
                forge.kind.name()
            );
        } else if archived {
            listing.archived.insert(repo);
        } else {
            listing.repos.push(repo);
        }
    }
    Ok(listing)
}

/// The path and archived flag of one row of a forge's repository listing;
/// None for a row without the path. All three forges spell the flag
/// `archived`, and a row that doesn't carry it is taken as not archived.
fn listed_repo(row: &serde_json::Value, field: &str) -> Option<(String, bool)> {
    let repo = row[field].as_str()?.to_owned();
    Some((repo, row["archived"].as_bool().unwrap_or(false)))
}

/// Whether a forge-reported name is safe to use as the path it is treated as
/// everywhere downstream: a directory under the workspace root (which a
/// reclone wipes first), a segment of a forge API URL, and a segment of the
/// clone URL. The name
/// comes from whatever the forge's listing says, so it is remote input; a
/// `..` in it would put all three outside where they belong.
///
/// Two or more `/`-separated segments, since GitLab nests namespaces, each
/// one made of the characters the forges themselves permit in an owner or
/// repository name. `-` can't lead a segment, which no forge allows anyway
/// and which would otherwise let a name read as a flag when it is passed on
/// to a child process.
fn safe_repo_path(repo: &str) -> bool {
    let segments: Vec<&str> = repo.split('/').collect();
    segments.len() >= 2
        && segments.iter().all(|segment| {
            !segment.is_empty()
                && !segment.starts_with('-')
                && *segment != "."
                && *segment != ".."
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        })
}

/// Ask for one page of a forge listing at a time until a short one ends it.
/// Every listing here takes `PAGE_SIZE` rows and answers with fewer only on
/// the last page, so it is the number of rows the forge sent — not what the
/// caller manages to make of them — that decides whether to ask for another.
/// Counting the kept values instead let one unusable row (a blank `tea`
/// line, a JSON object without the field) read as the end of the listing and
/// silently drop every repository after it from the pool.
fn paginate<R>(mut page: impl FnMut(usize) -> Result<Vec<R>>) -> Result<Vec<R>> {
    let mut rows = Vec::new();
    for number in 1.. {
        let batch = page(number)?;
        let full = batch.len() >= PAGE_SIZE;
        rows.extend(batch);
        if !full {
            break;
        }
    }
    Ok(rows)
}

/// Page through the forge's REST listing of the repositories the token can
/// reach, one JSON object per repository. Gitea goes over its HTTP API rather
/// than `tea repos ls`, whose output has no field for the archived flag; it
/// is the same `user/repos` endpoint tea asks. GitLab is asked to leave
/// archived projects out, while GitHub's `user/repos` has no such filter, so
/// `list_repos` reads the flag on every row either way.
fn list_rows(forge: &Forge) -> Result<Vec<serde_json::Value>> {
    paginate(|page| {
        precheck::forge_rows(
            forge,
            &format!("user/repos?limit={PAGE_SIZE}&page={page}"),
            &format!("user/repos?per_page={PAGE_SIZE}&page={page}"),
            &format!("projects?membership=true&archived=false&per_page={PAGE_SIZE}&page={page}"),
        )
    })
}

/// Append a line of the runner's own to the turn log, after whatever its
/// children wrote there, on a line of its own even when the last of that
/// output (a progress meter, a killed process) stopped mid-line.
fn note(log: &mut File, message: &str) -> Result<()> {
    let len = log.seek(SeekFrom::End(0))?;
    let mut line = String::new();
    if len > 0 {
        let mut last = [0u8; 1];
        log.seek(SeekFrom::End(-1))?;
        log.read_exact(&mut last)?;
        if last[0] != b'\n' {
            line.push('\n');
        }
    }
    line.push_str(&format!("codemine: {message}\n"));
    log.seek(SeekFrom::End(0))?;
    log.write_all(line.as_bytes())?;
    Ok(())
}

/// The last `limit` bytes of the file, lossily decoded.
fn read_tail(file: &mut std::fs::File, limit: u64) -> Result<String> {
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(limit)))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::unix::process::ExitStatusExt;

    use anyhow::{Result, bail};
    use serde_json::json;

    use super::{
        ExitStatus, Outcome, PAGE_SIZE, Verdict, answered, listed_repo, next_id, note, open_log,
        opened_across, outcome_of, paginate, read_tail, requested, resolve, resume_ids_after,
        safe_repo_path,
    };
    use crate::config::{Forge, ForgeKind};
    use crate::events::Pending;

    /// After a restart, ids carry on past the restored history's, so a new
    /// turn can't truncate a log a kept record still points at; and a
    /// history behind the counter never winds it back.
    #[test]
    fn ids_carry_on_past_the_restored_history() {
        resume_ids_after(5_000);
        let first = next_id();
        assert!(first > 5_000, "{first}");
        resume_ids_after(10);
        assert!(next_id() > first);
    }

    /// The chooser's pick runs only as a pair the pool has on: a
    /// repository the forge doesn't list, or a task that is off for it, is
    /// no pick at all.
    #[test]
    fn a_chosen_pair_must_be_on_in_the_pool() {
        let (mut forge, pool) = Forge::sweep(&["me/one", "me/two"], &["docs", "review"]);
        forge.repos.get_mut("me/two").unwrap().remove("docs");
        let chosen = |task: &str, repo: &str| crate::chooser::Chosen {
            task: task.into(),
            repo: repo.into(),
            lesser: false,
            threads: Vec::new(),
            why: String::new(),
        };
        assert_eq!(
            resolve(&forge, &pool, &chosen("docs", "me/one")),
            Some(("docs", "me/one"))
        );
        assert_eq!(resolve(&forge, &pool, &chosen("docs", "me/two")), None);
        assert_eq!(resolve(&forge, &pool, &chosen("review", "me/gone")), None);
        assert_eq!(resolve(&forge, &pool, &chosen("bump", "me/one")), None);
    }

    fn request(repo: &str, task: &'static str) -> crate::events::Request {
        crate::events::Request {
            kind: ForgeKind::Github,
            repo: repo.into(),
            task,
            focus: None,
        }
    }

    /// A run-now request is taken whatever the task found before, and with
    /// the task not even ticked for the repository; queued activity is left
    /// for the chooser.
    #[test]
    fn a_requested_pair_runs_whatever_it_found_before() {
        let (forge, pool) = Forge::sweep(&["me/one", "me/two"], &["review", "respond"]);
        let pending = Pending::new();
        pending.push(ForgeKind::Github, "me/one".into());
        pending.request(request("me/two", "docs"));
        let (picked, repo) = requested(&forge, &pool, &pool, &pending).unwrap();
        assert_eq!((picked.task, repo), ("docs", "me/two"));
        assert_eq!(picked, request("me/two", "docs"));
        assert_eq!(
            pending.activity(),
            [(ForgeKind::Github, "me/one".to_owned())]
        );
        assert!(requested(&forge, &pool, &pool, &pending).is_none());
    }

    /// A request from a forge comment hands its focus on with the pair, so
    /// the turn's prompt can say what was asked.
    #[test]
    fn a_requested_pair_carries_its_focus() {
        let (forge, pool) = Forge::sweep(&["me/repo"], &["review"]);
        let pending = Pending::new();
        let focus = crate::events::Focus {
            author: "me".into(),
            url: "https://example.com/me/repo/issues/1#issuecomment-2".into(),
            text: "the port".into(),
        };
        pending.request(crate::events::Request {
            focus: Some(focus.clone()),
            ..request("me/repo", "docs")
        });
        let (picked, _) = requested(&forge, &pool, &pool, &pending).unwrap();
        assert_eq!(picked.focus, Some(focus));
    }

    /// A request that can't be honoured — another forge's, a repository
    /// outside the pool — is dropped, and the next one is taken.
    #[test]
    fn a_request_that_cannot_run_is_dropped() {
        let (forge, pool) = Forge::sweep(&["me/repo"], &["review", "respond"]);
        let pending = Pending::new();
        pending.request(request("me/gone", "docs"));
        pending.request(crate::events::Request {
            kind: ForgeKind::Gitea,
            ..request("me/repo", "docs")
        });
        pending.request(request("me/repo", "rebase"));
        let (picked, repo) = requested(&forge, &pool, &pool, &pending).unwrap();
        assert_eq!((picked.task, repo), ("rebase", "me/repo"));
        assert!(pending.is_empty());
    }

    /// A request for a repository a turn is already running on is neither
    /// taken nor dropped: it waits on the queue, in its place, for the pass
    /// after that turn, and the next request on a free repository is taken.
    #[test]
    fn a_request_for_a_busy_repository_waits_its_turn() {
        let (forge, pool) = Forge::sweep(&["me/busy", "me/free"], &["review", "respond"]);
        let free: Vec<String> = vec!["me/free".into()];
        let pending = Pending::new();
        pending.request(request("me/busy", "docs"));
        pending.request(request("me/free", "docs"));
        pending.request(request("me/busy", "bump"));
        let (picked, repo) = requested(&forge, &pool, &free, &pending).unwrap();
        assert_eq!((picked.task, repo), ("docs", "me/free"));
        assert_eq!(
            pending.requests(),
            [request("me/busy", "docs"), request("me/busy", "bump")]
        );
        let busy_too = Pending::new();
        busy_too.request(request("me/busy", "docs"));
        assert!(requested(&forge, &pool, &free, &busy_too).is_none());
        assert_eq!(busy_too.requests(), [request("me/busy", "docs")]);
    }

    /// The chooser answers for the activity on the repositories it was
    /// shown, the free ones. What waits on a busy repository stays queued
    /// for a pass once that turn is over; another forge's entries and a
    /// repository no longer enabled are dropped.
    #[test]
    fn the_chooser_answers_for_free_repositories_only() {
        let pool = ["me/free".to_owned(), "me/busy".to_owned()];
        let free = ["me/free".to_owned()];
        let pending = Pending::new();
        pending.push(ForgeKind::Github, "me/free".into());
        pending.push(ForgeKind::Github, "me/busy".into());
        pending.push(ForgeKind::Gitlab, "me/busy".into());
        pending.push(ForgeKind::Github, "me/gone".into());
        answered(&pending, ForgeKind::Github, &pool, &free);
        assert_eq!(
            pending.activity(),
            vec![(ForgeKind::Github, "me/busy".to_owned())]
        );
    }

    fn verdict(completed: bool, died: bool) -> Verdict {
        Verdict {
            completed,
            died,
            ..Verdict::default()
        }
    }

    /// How a turn ended outranks what its log says, and the log only gets the
    /// last word once the agent exited cleanly and quietly. Every one of
    /// these arms decides something: `Completed` is the only outcome that
    /// counts toward the rate limit, `Skipped` the only one that passes on
    /// what it was shown, and `Canceled` the only one the next turn starts
    /// right after.
    #[test]
    fn how_a_turn_ended_outranks_what_its_log_says() {
        let exited = |code: i32| Some(ExitStatus::from_raw(code << 8));

        // Killed: the cancel button is told apart from the timeout, and
        // neither reads the log — a turn that printed the marker and was then
        // cut off did not complete.
        let completed = verdict(true, false);
        assert_eq!(outcome_of(None, true, &completed, 1, ""), Outcome::Canceled);
        assert_eq!(outcome_of(None, false, &completed, 1, ""), Outcome::Timeout);

        // A nonzero exit is a failure, and so is a clean exit whose session
        // died on an error: opencode exits 0 on a provider refusing the
        // request, which is the whole reason the log is scanned at all.
        assert_eq!(
            outcome_of(exited(1), false, &completed, 1, ""),
            Outcome::Failed
        );
        assert_eq!(
            outcome_of(exited(0), false, &verdict(true, true), 1, ""),
            Outcome::Failed
        );

        // Clean and quiet: the marker is what separates a turn that changed
        // something from one that answered and found nothing.
        assert_eq!(
            outcome_of(exited(0), false, &completed, 1, ""),
            Outcome::Completed
        );
        assert_eq!(
            outcome_of(exited(0), false, &verdict(false, false), 1, ""),
            Outcome::Skipped
        );
    }

    /// Paging is driven by what the forge sent, not by what survives the
    /// caller's filtering: a full page of rows the caller throws away still
    /// means there is more listing behind it. Counting the kept values made
    /// one unusable row truncate the repository pool, and an enabled
    /// repository that falls out of the pool silently stops being swept.
    #[test]
    fn paging_ends_on_a_short_page_not_on_an_unusable_row() {
        let asked = std::cell::RefCell::new(Vec::new());
        let rows = paginate(|page| {
            asked.borrow_mut().push(page);
            Ok(match page {
                1 | 2 => vec![page; PAGE_SIZE],
                _ => vec![page; 3],
            })
        })
        .unwrap();
        assert_eq!(*asked.borrow(), [1, 2, 3]);
        assert_eq!(rows.len(), 2 * PAGE_SIZE + 3);

        // A listing that ends on an exactly-full page costs one more, empty
        // request rather than being guessed at.
        let asked = std::cell::RefCell::new(0);
        let rows = paginate(|page| {
            *asked.borrow_mut() += 1;
            Ok(match page {
                1 => vec![0; PAGE_SIZE],
                _ => Vec::new(),
            })
        })
        .unwrap();
        assert_eq!((*asked.borrow(), rows.len()), (2, PAGE_SIZE));

        // A failed page fails the whole listing: a half-read pool would read
        // as repositories the forge no longer lists.
        assert!(paginate(|_| -> Result<Vec<usize>> { bail!("forge said no") }).is_err());
    }

    /// The log and the directory under it are both closed to other local
    /// users: a transcript of a private repository's build and review is not
    /// public reading just because it landed on disk.
    #[test]
    fn the_turn_log_and_its_directory_are_owner_only() {
        let workspace = tempfile::tempdir().unwrap();
        let logs = workspace.path().join("logs");
        let (path, _file) = open_log(&logs, 1_700_000_000).unwrap();
        assert!(path.starts_with(&logs));
        fn mode(path: &std::path::Path) -> u32 {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        }
        assert_eq!(mode(&logs), 0o700, "{:o}", mode(&logs));
        assert_eq!(mode(&path), 0o600, "{:o}", mode(&path));
    }

    /// A failed preparation says why at the end of the turn log, on a line
    /// of its own: a clone killed by the timeout used to leave the log at
    /// `Cloning into ...` with nothing after it, and the turn just Failed.
    #[test]
    fn the_runner_notes_land_after_what_the_children_wrote() {
        let workspace = tempfile::tempdir().unwrap();
        let (path, mut log) = open_log(&workspace.path().join("logs"), 1_700_000_001).unwrap();
        // An empty log gets no leading blank line.
        note(&mut log, "first").unwrap();
        // A child holding a descriptor of its own, cut off mid-line.
        let mut child = log.try_clone().unwrap();
        child.write_all(b"Cloning into 'x'...").unwrap();
        note(&mut log, "git timed out after 1800s").unwrap();

        let tail = read_tail(&mut log, 1024).unwrap();
        assert_eq!(
            tail,
            "codemine: first\nCloning into 'x'...\ncodemine: git timed out after 1800s\n"
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), tail);
    }

    /// A repository name is a path component and a URL segment, so anything
    /// that could escape the workspace has to be rejected before it gets
    /// that far.
    #[test]
    fn unsafe_repo_names_are_rejected() {
        for repo in [
            "cilki/codemine",
            "cilki/code.mine",
            "cilki/code-mine_2",
            "group/subgroup/project", // GitLab nests namespaces
            "_owner/repo",
        ] {
            assert!(safe_repo_path(repo), "{repo} should be usable");
        }
        for repo in [
            "",
            "codemine",             // no owner
            "cilki/",               // no name
            "/codemine",            // no owner
            "cilki//codemine",      // empty segment
            "../etc",               // escapes the workspace root
            "cilki/../../../etc",   // escapes it from further in
            "cilki/..",             // escapes it by one level
            "cilki/.",              // resolves to the owner directory
            "-cilki/codemine",      // reads as a flag to a child process
            "cilki/-codemine",      // likewise
            "cilki/code mine",      // whitespace
            "cilki/code\\mine",     // separator on other platforms
            "cilki/code\nmine",     // header and log injection
            "cilki/code\0mine",     // truncates a C string
            "cilki/repo?ref=other", // another forge API query
        ] {
            assert!(!safe_repo_path(repo), "{repo:?} should be rejected");
        }
    }

    /// A turn's deliveries are gathered off every repository it could have
    /// gone to, its own first, and a repository the forge can't answer for
    /// costs only its own links: the PR the turn opened elsewhere to finish
    /// its change is still the turn's.
    #[test]
    fn deliveries_are_gathered_across_repositories_one_failure_at_a_time() {
        let pr = |repo: &str, number| crate::deliveries::Opened {
            repo: repo.into(),
            kind: crate::deliveries::Kind::Pr,
            number,
            url: format!("https://forge.example/{repo}/pulls/{number}"),
        };
        let asked = std::cell::RefCell::new(Vec::new());
        let opened = opened_across(
            ["me/app", "me/gone", "me/lib", "me/idle"].into_iter(),
            |repo| {
                asked.borrow_mut().push(repo.to_owned());
                match repo {
                    "me/app" => Ok(vec![pr(repo, 12)]),
                    "me/lib" => Ok(vec![pr(repo, 3)]),
                    "me/gone" => bail!("404"),
                    _ => Ok(Vec::new()),
                }
            },
        );
        assert_eq!(opened, [pr("me/app", 12), pr("me/lib", 3)]);
        assert_eq!(
            asked.into_inner(),
            ["me/app", "me/gone", "me/lib", "me/idle"]
        );
    }

    /// A PR opened in the last two minutes of one turn is found again by the
    /// listing the next turn takes, which reaches back that far to allow for
    /// the forge's clock. It is still the first turn's alone: the next turn's
    /// record used to list it too, so the page showed one PR under two turns.
    #[test]
    fn a_delivery_found_again_inside_the_slack_is_listed_under_one_turn() {
        let workspace = tempfile::tempdir().unwrap();
        let path = |name: &str| workspace.path().join(name);
        let forge = Forge::test(ForgeKind::Gitea, "https://forge.example");
        let status = crate::status::Shared::new();
        let ledger = crate::deliveries::Deliveries::load(path("deliveries.json"));
        let weights = crate::ledger::Ledger::load(path("ledger.json"));
        let pr = |number| crate::deliveries::Opened {
            repo: "me/repo".into(),
            kind: crate::deliveries::Kind::Pr,
            number,
            url: format!("https://forge.example/me/repo/pulls/{number}"),
        };
        let finish = |id, opened: Vec<crate::deliveries::Opened>| {
            let turn = super::Turn {
                task: "roleplay",
                forge: &forge,
                repo: "me/repo",
                focus: None,
                threads: &[],
                dir: path("clone"),
                others: Vec::new(),
                scratch: path("scratch"),
                notes: path("notes.md"),
                log_path: path("turn.log"),
                id,
                wall: std::time::SystemTime::now(),
                clock: std::time::Instant::now(),
            };
            let spent = super::Spent::default();
            let done = Outcome::Completed;
            turn.finish(&status, &ledger, &weights, "", done, spent, opened)
        };

        assert_eq!(finish(1, vec![pr(277)]), [pr(277)]);
        assert_eq!(finish(2, vec![pr(278), pr(277)]), [pr(278)]);

        let status = status.lock();
        let listed: Vec<_> = status.turns.iter().map(|turn| &turn.deliveries).collect();
        assert_eq!(listed, [&vec![pr(278)], &vec![pr(277)]]);
    }

    /// Archived repositories are never shown or worked on, so every listing
    /// row has to say whether it is one. All three forges spell the flag
    /// `archived`; a row without it is an ordinary repository, and a row
    /// without the path is no repository at all.
    #[test]
    fn listing_rows_carry_the_archived_flag() {
        let row = |value: serde_json::Value| listed_repo(&value, "full_name");
        assert_eq!(
            row(json!({ "full_name": "cilki/turbine", "archived": false })),
            Some(("cilki/turbine".into(), false))
        );
        assert_eq!(
            row(json!({ "full_name": "cilki/turbine", "archived": true })),
            Some(("cilki/turbine".into(), true))
        );
        assert_eq!(
            row(json!({ "full_name": "cilki/turbine" })),
            Some(("cilki/turbine".into(), false))
        );
        assert_eq!(row(json!({ "name": "turbine", "archived": true })), None);
        assert_eq!(
            listed_repo(
                &json!({ "path_with_namespace": "group/sub/project", "archived": true }),
                "path_with_namespace"
            ),
            Some(("group/sub/project".into(), true))
        );
    }
}
