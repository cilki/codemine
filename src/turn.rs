use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use tracing::{info, warn};
use wait_timeout::ChildExt;

use crate::config::{Config, Forge, ForgeKind};
use crate::deliveries::{CLOCK_SLACK_SECS, Deliveries, Opened};
use crate::ledger::Ledger;
use crate::precheck;
use crate::scan::{Verdict, last_lines};
use crate::status::{Outcome, Running, Savings, Shared, Status, TokenUsage, TurnRecord, epoch_now};
use crate::trigger;
use crate::workspace;

/// What a pass may draw from. The schedule's window gates automatic turns —
/// the ones the runner picks for itself off the draw — and not the ones the
/// forge asked for, so a pass inside the window draws from anything and a
/// pass outside it draws from the activity queue alone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Draw {
    /// The activity queue first, then the draw over the whole pool.
    Any,
    /// The activity queue alone: a review request or a comment on the bot's
    /// PR starts a turn whenever it arrives, where an automatic turn waits
    /// for the window to open.
    QueuedOnly,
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
    /// The runner was paused from the web UI while the draw was under way.
    /// Whatever the draw took off a queue has been put back on it.
    Paused,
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
}

/// What a draw came to: no turn, and why, or one ready to be run.
pub enum Drawn {
    Idle(Idle),
    Turn(Box<Started>),
}

/// A drawn turn, already shown as running and holding its repository, that
/// has yet to prepare its clone and start the agent. Owned, so it can be
/// handed to the thread that runs it.
pub struct Started {
    task: String,
    repo: String,
    /// What the forge comment that asked for this turn wants it to look at.
    focus: Option<crate::events::Focus>,
    /// The rest of the pool as the draw listed it: the repositories the
    /// turn's change may be carried into — see `Turn::others`.
    others: Vec<String>,
    log_path: PathBuf,
    log: File,
    id: u64,
    wall: SystemTime,
    clock: Instant,
    /// What the task's forge triggers showed when it was drawn, which a
    /// skipped turn passes on — see `Started::run`.
    shown: Vec<String>,
    /// The unread threads the turn was shown, which the runner marks read
    /// once it has answered.
    threads: Vec<crate::events::Thread>,
}

impl Started {
    /// The repository the turn runs on, which no other turn may take while
    /// this one is under way.
    pub fn repo(&self) -> &str {
        &self.repo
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
        self.wall
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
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

    /// Hand the finished turn to the status and the draw's weights: the tail
    /// of its log becomes what an idle page shows, the turn joins the list
    /// and the totals, and the pair it ran on is weighed accordingly next
    /// draw. The one place a turn is recorded, whether it ran to the end or
    /// never got past preparing its clone — a pair whose clone won't prepare
    /// has had its turn too, and shouldn't be the very next draw.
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
        let rest = weights.record(
            self.task,
            self.forge.kind,
            self.repo,
            self.started(),
            outcome,
        );
        // Only the random draw rests a pair: see `ledger`.
        if let Some(rest) = rest.filter(|_| trigger::random(self.task)) {
            info!(
                "{} came up empty on {}; resting it for {}h unless someone is active there",
                self.task,
                self.repo,
                rest / 3600
            );
        }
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

/// Draw the next turn, with every repository in `busy` — the ones a turn is
/// already running on — left out: two turns in one clone would reset and
/// branch each other's working tree. A run-now request or queued activity
/// for a busy repository stays queued for a later draw instead of being
/// dropped, and so does whatever was picked if the runner is paused while
/// the draw is under way. A drawn turn is shown as running from here on, and
/// its log is open; `draw` is whether the random draw is on the table or only
/// what the forge queued — see `Draw`. `marks` is what each task has already
/// passed on, which keeps one event from giving it two turns, and `weights`
/// times and weighs the rest.
pub fn draw(
    cfg: &Config,
    status: &Shared,
    pending: &crate::events::Pending,
    marks: &trigger::Marks,
    weights: &Ledger,
    draw: Draw,
    busy: &BTreeSet<String>,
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
    // What the forge triggers show, sharing one set of forge lookups across
    // everything this draw asks about.
    let probe = trigger::Probe::new(marks, forge);
    let now = epoch_now();
    // What was waiting before the pick takes its choice off the queues, so a
    // pause that lands while it is probing can hand the choice back.
    let (asked, active) = (pending.requests(), pending.activity());
    let picked = pick(
        forge,
        &pool,
        &free,
        pending,
        draw,
        |task, repo| probe.has_work(task, repo),
        |task, repo| probe.fires(task, repo),
        |task, repo| weights.overdue(task, forge.kind, repo, now, trigger::period(task)?),
        |task, repo| {
            !weights.resting(task, forge.kind, repo, now, || {
                crate::humans::last_seen(forge, repo)
            })
        },
        |task, repo| {
            let seen = crate::humans::last_seen(forge, repo);
            weights.weight(task, forge.kind, repo, now) * crate::humans::boost(seen, now)
        },
    );
    let Some((task, repo, focus)) = picked else {
        return Ok(Drawn::Idle(Idle::NothingToDo));
    };
    // The main loop asks before every pass, but a pass spends a while on the
    // forge — the listing, then a probe per pair — before it has a turn to
    // start, and a pause clicked meanwhile must not be answered with one.
    if status.lock().paused {
        put_back(pending, &asked, &active, forge.kind, task, repo, focus);
        return Ok(Drawn::Idle(Idle::Paused));
    }

    let id = next_id();
    let (log_path, log) = open_log(&cfg.workspace.join("logs"), id)?;
    let started = Started {
        task: task.to_owned(),
        repo: repo.to_owned(),
        focus,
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
        // What the task's forge triggers show, read before the agent runs
        // and can move it: the unread threads before any is answered, the
        // conflicting PRs or review requests before a force-push or a
        // submitted review. It is the same reading the draw fired the task
        // on, memoized since the draw just took it, and nothing at all for a
        // task the forge doesn't trigger.
        shown: probe.items(task, repo),
        threads: probe.threads(task, repo),
    };
    let turn = started.turn(cfg);
    info!(
        "new task: {} ({task} on {} {repo})",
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

    /// Run the drawn turn against the repository's workspace clone and
    /// report how it went. The clone survives across turns, and so does the
    /// turn's log under `<workspace>/logs`, for as long as the process runs.
    /// `opencode` is the version the agent is started with, which settles
    /// its flags. However it ends, the turn is off the page's running list
    /// when this returns.
    pub fn run(
        self,
        cfg: &Config,
        opencode: &crate::opencode::Version,
        status: &Shared,
        marks: &trigger::Marks,
        ledger: &Deliveries,
        weights: &Ledger,
    ) -> Result<Ran> {
        let id = self.id;
        let ran = self.run_inner(cfg, opencode, status, marks, ledger, weights);
        // `finish` already took it off on every path that records the turn;
        // this is for the ones that fail before it can, which would leave the
        // repository shown as busy for good.
        if ran.is_err() {
            Status::update(status, |s| s.running.retain(|running| running.id != id));
        }
        ran
    }

    fn run_inner(
        &self,
        cfg: &Config,
        opencode: &crate::opencode::Version,
        status: &Shared,
        marks: &trigger::Marks,
        ledger: &Deliveries,
        weights: &Ledger,
    ) -> Result<Ran> {
        let mut log = self.log.try_clone()?;
        let turn = self.turn(cfg);
        let (forge, task, repo) = (&cfg.forge, turn.task, turn.repo);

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
            });
        }
        // Whether the clone has a codegraph index, which is whether the
        // prompt recommends exploring it.
        let indexed = prepared.unwrap_or(false);

        // Notes are a convenience: a turn whose notes directory can't be made
        // still runs, it just has nowhere to leave them.
        if let Err(err) = workspace::prepare_notes(&turn.notes) {
            warn!("{err:#}");
        }
        // Likewise the scratch directory, which only a turn whose change
        // spans repositories ever clones into: without it that turn has to
        // make the directory itself.
        if let Err(err) = workspace::private_dir(&turn.scratch) {
            warn!("{err:#}");
        }
        let mut child = spawn_agent(cfg, opencode, &turn, indexed, &log)?;
        let (exit, canceled, spent) = supervise(cfg, status, &turn, &mut child)?;
        let elapsed = turn.elapsed();
        // The clones in it were the turn's alone, and whatever it meant to
        // keep of them it pushed: left behind they are a build tree per turn.
        if let Err(err) = std::fs::remove_dir_all(&turn.scratch)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            warn!("failed to remove {}: {err}", turn.scratch.display());
        }
        if let Err(err) = workspace::cap_notes(&turn.notes, workspace::NOTES_CAP) {
            warn!("{err:#}");
        }

        let tail = read_tail(&mut log, 64 * 1024)?;
        let verdict = Verdict::read(&tail);
        let outcome = outcome_of(exit, canceled, &verdict, elapsed, &tail);

        // A turn that came up empty has passed on everything it was shown,
        // so none of it fires the task again until it moves. A completed turn
        // passes on nothing but the commit a push showed it: what it handled
        // has left the forge's listings by itself, and whatever it left fires
        // once more, where the default branch never leaves and would fire
        // turn after turn. A turn that failed, timed out, or was cancelled
        // never got to answer, and is retried.
        match outcome {
            Outcome::Skipped => marks.pass(task, forge.kind, repo, &self.shown),
            Outcome::Completed => marks.answer(task, forge.kind, repo, &self.shown),
            Outcome::Failed | Outcome::Timeout | Outcome::Canceled => {}
        }
        // Either answer covers the threads the turn was shown, so the runner
        // marks them read rather than trusting the agent to.
        if matches!(outcome, Outcome::Completed | Outcome::Skipped) {
            crate::events::mark_shown_read(forge, repo, &self.threads);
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
        turn.post_receipts(&cfg.model, &spent, &own);

        Ok(Ran { verdict, outcome })
    }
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

/// The (task, repository) pair this turn runs on, or None when nothing in
/// the pool is worth one.
///
/// A run-now request goes first of all: the user named the pair, so what
/// the task has passed on doesn't hold it back and the task needn't be
/// ticked for the repository — only `ready` has to hold, that there is
/// something for it to act on, so a `rebase` with no conflicting PR still
/// isn't spent on. A request for a repository outside the pool is dropped
/// with a warning, as is one with nothing to act on. A request that came
/// from a forge comment carries what the comment asked the turn to look at,
/// which comes back with the pair.
///
/// Fresh forge activity comes next: the watcher saw a comment or a
/// review request land, so that repository gets a turn of whichever task
/// answers it (`trigger::queued`, the review tasks asked first) ahead of the
/// draw. Entries that no longer check out (repository disabled or gone, the
/// forge since switched, the activity already handled, the tasks since
/// turned off for the repository) are dropped rather than requeued — the
/// ordinary draw probes the same tasks anyway. Under `Draw::QueuedOnly` the
/// queue is all there is: a pass outside the schedule's window takes the
/// turns the forge asked for and none the runner would pick on its own.
///
/// The rest is `precheck::draw`'s: `fires` is whether something on the
/// forge gives a pair a turn, `overdue` how far past its period a timed
/// pair is, `check` whether a random pair is off its rest, and `weigh` how
/// much the random draw should favour one.
///
/// `free` is the part of `pool` no turn is running on, and the only part
/// anything is drawn from. A request or queued activity for a repository in
/// the pool but not free is neither drawn nor dropped: it goes back on the
/// queue, in the order it came off, for the draw after that turn is over.
#[allow(clippy::too_many_arguments)]
fn pick<'a>(
    forge: &'a Forge,
    pool: &[String],
    free: &'a [String],
    pending: &crate::events::Pending,
    draw: Draw,
    ready: impl Fn(&str, &str) -> bool,
    fires: impl Fn(&str, &str) -> bool,
    overdue: impl Fn(&str, &str) -> Option<u64>,
    check: impl Fn(&str, &str) -> bool,
    weigh: impl Fn(&str, &str) -> f64,
) -> Option<(&'a str, &'a str, Option<crate::events::Focus>)> {
    let mut deferred = crate::events::Deferred::default();
    let picked = (|| {
        while let Some(request) = pending.pop_request() {
            if request.kind != forge.kind {
                continue;
            }
            let (task, repo) = (request.task, &request.repo);
            let Some(repo) = free.iter().find(|name| *name == repo) else {
                if pool.contains(repo) {
                    deferred.requests.push(request);
                    continue;
                }
                warn!(
                    "run now: {repo} is not an enabled repository {} lists; dropping {task} on it",
                    forge.kind.name()
                );
                continue;
            };
            if !ready(task, repo) {
                warn!("run now: {task} has nothing to act on in {repo}; dropping the request");
                continue;
            }
            match &request.focus {
                Some(focus) => info!(
                    "run now: {task} on {repo}, as @{} asked in {}",
                    focus.author, focus.url
                ),
                None => info!("run now: {task} on {repo}, as asked"),
            }
            return Some((task, repo.as_str(), request.focus));
        }
        while let Some((kind, repo)) = pending.pop() {
            if kind != forge.kind {
                continue;
            }
            let Some(repo) = free.iter().find(|name| **name == repo) else {
                if pool.contains(&repo) {
                    deferred.activity.push((kind, repo));
                }
                continue;
            };
            let mut tasks: Vec<&'a str> = forge
                .repos
                .get(repo)
                .into_iter()
                .flatten()
                .map(String::as_str)
                .filter(|task| trigger::queued(task))
                .collect();
            tasks.sort_by_key(|task| !trigger::reviews(task));
            if let Some(task) = tasks.into_iter().find(|task| fires(task, repo)) {
                info!("fresh activity on {repo}; drawing {task} on it first");
                return Some((task, repo.as_str(), None));
            }
        }
        match draw {
            Draw::Any => precheck::draw(forge, free, &fires, &overdue, &check, &weigh)
                .map(|(task, repo)| (task, repo, None)),
            Draw::QueuedOnly => None,
        }
    })();
    pending.defer(deferred);
    picked
}

/// Return a pick that isn't going to run to the queue it came off. `asked`
/// and `active` are the queues as they stood before the pick: a pair that was
/// asked for by name goes back to the front of the requests — ahead of any
/// `pick` deferred for a busy repository, which it was about to run before
/// anyway — and one on a repository with fresh activity goes back on the
/// activity queue. A pair off the draw came off no queue, and is simply drawn again.
fn put_back(
    pending: &crate::events::Pending,
    asked: &[crate::events::Request],
    active: &[(ForgeKind, String)],
    kind: ForgeKind,
    task: &str,
    repo: &str,
    focus: Option<crate::events::Focus>,
) {
    let request = asked
        .iter()
        .find(|r| r.kind == kind && r.task == task && r.repo == repo && r.focus == focus);
    if let Some(request) = request {
        pending.return_request(request.clone());
    } else if trigger::queued(task) && active.iter().any(|(k, r)| *k == kind && r == repo) {
        pending.push(kind, repo.to_owned());
    }
}

/// A fresh turn id: 1 for the process's first turn, one more for each after.
/// The start second used to double as the id, which only held while turns
/// never start within the same second of each other; a counter keeps holding
/// once they can. Nothing outlives the process — the history and the logs
/// behind it are both gone on restart — so the count need not either.
fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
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
/// only on creation, which is every log: `setup` clears the directory at
/// startup and `next_id` never hands out the same id twice in a process, so
/// a name can never be reused.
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
    turn: &Turn,
    indexed: bool,
    log: &File,
) -> Result<Child> {
    // Commits are attributed to the model that authored them; the email comes
    // from the forge's account via identity::resolve.
    let author = crate::settings::model_author_name(&cfg.model);
    Command::new("opencode")
        .arg("run")
        // Which flags keep the session private and pre-approved depends on the
        // opencode: see `Version::run_flags`.
        .args(opencode.run_flags())
        .args(["--model", &cfg.model])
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
        Draw, ExitStatus, Outcome, PAGE_SIZE, Verdict, listed_repo, note, open_log, opened_across,
        outcome_of, paginate, pick, put_back, read_tail, safe_repo_path,
    };
    use crate::config::{Forge, ForgeKind};
    use crate::events::Pending;

    /// A pick with nothing due on the clock and every pair weighted alike,
    /// where `check` answers for the forge triggers and the random pass
    /// both: the queue tests are about what the queues do ahead of the draw,
    /// not how the draw orders what is left. `free` is the part of `pool` no
    /// turn is running on.
    fn pick_alike<'a>(
        forge: &'a Forge,
        pool: &[String],
        free: &'a [String],
        pending: &Pending,
        draw: Draw,
        ready: impl Fn(&str, &str) -> bool,
        check: impl Fn(&str, &str) -> bool,
    ) -> Option<(&'a str, &'a str, Option<crate::events::Focus>)> {
        pick(
            forge,
            pool,
            free,
            pending,
            draw,
            ready,
            &check,
            |_, _| None,
            &check,
            |_, _| 1.0,
        )
    }

    /// Fresh activity is drawn whether or not the window is open, and
    /// `review` asks before `respond`.
    #[test]
    fn a_queued_repository_is_drawn_inside_and_outside_the_window() {
        for draw in [Draw::Any, Draw::QueuedOnly] {
            let (forge, pool) =
                Forge::sweep(&["me/one", "me/two"], &["review", "respond", "rebase"]);
            let pending = Pending::new();
            pending.push(ForgeKind::Github, "me/two".into());
            let picked = pick_alike(
                &forge,
                &pool,
                &pool,
                &pending,
                draw,
                |_, _| true,
                |_, _| true,
            );
            assert_eq!(picked, Some(("review", "me/two", None)), "{draw:?}");
            assert!(pending.is_empty());
        }
    }

    /// Outside the window only the forge's own asks get a turn: with nothing
    /// queued the pass draws nothing, and probes nothing either.
    #[test]
    fn off_hours_takes_no_automatic_turn() {
        let (forge, pool) = Forge::sweep(&["me/repo"], &["review", "respond", "rebase"]);
        let pending = Pending::new();
        let probed = std::cell::Cell::new(0);
        let picked = pick_alike(
            &forge,
            &pool,
            &pool,
            &pending,
            Draw::QueuedOnly,
            |_, _| true,
            |_, _| {
                probed.set(probed.get() + 1);
                true
            },
        );
        assert_eq!(picked, None);
        assert_eq!(probed.get(), 0);
    }

    /// A queued repository whose activity turns out to be handled already is
    /// dropped, and off hours that is the end of the pass — the random draw
    /// is not consulted. Inside the window it is.
    #[test]
    fn a_handled_queue_entry_falls_through_to_the_draw_only_inside_the_window() {
        let (forge, pool) = Forge::sweep(&["me/repo"], &["review", "respond", "rebase"]);
        let queued_only = |task: &str, _: &str| crate::trigger::queued(task);

        let pending = Pending::new();
        pending.push(ForgeKind::Github, "me/repo".into());
        let picked = pick_alike(
            &forge,
            &pool,
            &pool,
            &pending,
            Draw::QueuedOnly,
            |_, _| true,
            |_, _| false,
        );
        assert_eq!(picked, None);
        assert!(pending.is_empty());

        let pending = Pending::new();
        pending.push(ForgeKind::Github, "me/repo".into());
        let seen = std::cell::RefCell::new(Vec::new());
        let picked = pick_alike(
            &forge,
            &pool,
            &pool,
            &pending,
            Draw::Any,
            |_, _| true,
            |task, repo| {
                seen.borrow_mut().push(task.to_owned());
                !queued_only(task, repo)
            },
        );
        assert_eq!(picked, Some(("rebase", "me/repo", None)));
        assert!(seen.borrow().iter().any(|task| task == "rebase"));
    }

    /// Fresh activity is only ever offered to the tasks the feed can announce
    /// work for: a conflict or an untriaged issue is the ordinary draw's to
    /// find, inside the window.
    #[test]
    fn a_queued_repository_is_offered_only_to_the_tasks_the_feed_announces() {
        let (forge, pool) = Forge::sweep(&["me/repo"], &["rebase", "triage", "bump", "docs"]);
        let pending = Pending::new();
        pending.push(ForgeKind::Github, "me/repo".into());
        let picked = pick_alike(
            &forge,
            &pool,
            &pool,
            &pending,
            Draw::QueuedOnly,
            |_, _| true,
            |_, _| true,
        );
        assert_eq!(picked, None);
        assert!(pending.is_empty());
    }

    /// Entries that no longer check out are dropped rather than drawn: the
    /// forge since switched, or the repository left the pool.
    #[test]
    fn stale_queue_entries_are_dropped() {
        let (forge, pool) = Forge::sweep(&["me/repo"], &["review", "respond"]);
        let pending = Pending::new();
        pending.push(ForgeKind::Gitea, "me/repo".into());
        pending.push(ForgeKind::Github, "me/gone".into());
        let picked = pick_alike(
            &forge,
            &pool,
            &pool,
            &pending,
            Draw::QueuedOnly,
            |_, _| true,
            |_, _| true,
        );
        assert_eq!(picked, None);
        assert!(pending.is_empty());
    }

    fn request(repo: &str, task: &'static str) -> crate::events::Request {
        crate::events::Request {
            kind: ForgeKind::Github,
            repo: repo.into(),
            task,
            focus: None,
        }
    }

    /// A run-now request is taken ahead of queued activity and the draw, off
    /// hours too, whatever the task has passed on and with the task not even
    /// ticked for the repository.
    #[test]
    fn a_requested_pair_goes_first_whatever_it_passed_on() {
        for draw in [Draw::Any, Draw::QueuedOnly] {
            let (forge, pool) = Forge::sweep(&["me/one", "me/two"], &["review", "respond"]);
            let pending = Pending::new();
            pending.push(ForgeKind::Github, "me/one".into());
            pending.request(request("me/two", "docs"));
            let picked = pick_alike(
                &forge,
                &pool,
                &pool,
                &pending,
                draw,
                |_, _| true,
                |_, _| false,
            );
            assert_eq!(picked, Some(("docs", "me/two", None)), "{draw:?}");
            // The activity is still queued for the turn after.
            assert!(!pending.is_empty());
            assert_eq!(pending.pop(), Some((ForgeKind::Github, "me/one".into())));
        }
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
        let picked = pick_alike(
            &forge,
            &pool,
            &pool,
            &pending,
            Draw::Any,
            |_, _| true,
            |_, _| false,
        );
        assert_eq!(picked, Some(("docs", "me/repo", Some(focus))));
    }

    /// A request is still held to its task's precondition, and one that
    /// can't be honoured — another forge's, a repository outside the pool —
    /// is dropped, leaving the rest of the pick to go on.
    #[test]
    fn a_request_that_cannot_run_is_dropped() {
        let (forge, pool) = Forge::sweep(&["me/repo"], &["review", "respond"]);
        let pending = Pending::new();
        pending.request(request("me/repo", "rebase"));
        pending.request(request("me/gone", "docs"));
        pending.request(crate::events::Request {
            kind: ForgeKind::Gitea,
            ..request("me/repo", "docs")
        });
        pending.push(ForgeKind::Github, "me/repo".into());
        let ready = |task: &str, _: &str| task != "rebase";
        let picked = pick_alike(
            &forge,
            &pool,
            &pool,
            &pending,
            Draw::QueuedOnly,
            ready,
            |_, _| true,
        );
        assert_eq!(picked, Some(("review", "me/repo", None)));
        assert!(pending.is_empty());
    }

    /// A pause that lands while the pick is probing hands the pick back to
    /// the queue it came off, so resuming runs it: a request to the front of
    /// the requests, activity to the activity queue, and a pair off the
    /// random draw to neither.
    #[test]
    fn a_pick_that_will_not_run_goes_back_on_its_queue() {
        let (forge, pool) = Forge::sweep(&["me/one", "me/two"], &["review", "respond", "docs"]);
        let pending = Pending::new();
        pending.request(request("me/two", "docs"));
        pending.request(request("me/one", "docs"));
        pending.push(ForgeKind::Github, "me/one".into());
        let take = || {
            let (asked, active) = (pending.requests(), pending.activity());
            let (task, repo, focus) = pick_alike(
                &forge,
                &pool,
                &pool,
                &pending,
                Draw::Any,
                |_, _| true,
                |_, _| true,
            )
            .unwrap();
            put_back(&pending, &asked, &active, forge.kind, task, repo, focus);
            (task, repo)
        };

        // The request comes back first in line, however often it is taken.
        assert_eq!(take(), ("docs", "me/two"));
        assert_eq!(take(), ("docs", "me/two"));
        assert_eq!(
            pending.requests(),
            [request("me/two", "docs"), request("me/one", "docs")]
        );

        // With the requests gone the activity is what is picked and returned.
        while pending.pop_request().is_some() {}
        assert_eq!(take(), ("review", "me/one"));
        assert_eq!(
            pending.activity(),
            [(ForgeKind::Github, "me/one".to_owned())]
        );

        // A pair off the draw was on no queue, and is put on none.
        pending.pop();
        take();
        assert!(pending.is_empty());
    }

    /// A pause that lands mid-draw while another repository is busy keeps
    /// both asks: the pick goes back to the front, where it was about to run
    /// from, and what was deferred for the busy repository waits behind it.
    #[test]
    fn a_pick_put_back_beside_a_busy_repository_keeps_both_queued() {
        let (forge, pool) = Forge::sweep(&["me/busy", "me/free"], &["review", "respond", "docs"]);
        let free: Vec<String> = vec!["me/free".into()];
        let pending = Pending::new();
        pending.request(request("me/busy", "docs"));
        pending.request(request("me/free", "docs"));
        pending.push(ForgeKind::Github, "me/busy".into());
        let (asked, active) = (pending.requests(), pending.activity());
        let (task, repo, focus) = pick_alike(
            &forge,
            &pool,
            &free,
            &pending,
            Draw::Any,
            |_, _| true,
            |_, _| true,
        )
        .unwrap();
        assert_eq!((task, repo), ("docs", "me/free"));
        put_back(&pending, &asked, &active, forge.kind, task, repo, focus);
        assert_eq!(
            pending.requests(),
            [request("me/free", "docs"), request("me/busy", "docs")]
        );
        assert_eq!(
            pending.activity(),
            [(ForgeKind::Github, "me/busy".to_owned())]
        );
    }

    /// A repository a turn is already running on is drawn by nothing, and
    /// what was queued for it — a run-now request, fresh activity — waits on
    /// the queue for the draw after that turn, rather than being dropped as
    /// if the repository had left the pool.
    #[test]
    fn a_busy_repository_is_passed_over_and_its_queue_kept() {
        let (forge, pool) = Forge::sweep(&["me/busy", "me/free"], &["review", "respond", "docs"]);
        let free: Vec<String> = vec!["me/free".into()];
        let pending = Pending::new();
        pending.request(request("me/busy", "docs"));
        pending.push(ForgeKind::Github, "me/busy".into());
        let seen = std::cell::RefCell::new(Vec::new());
        let picked = pick_alike(
            &forge,
            &pool,
            &free,
            &pending,
            Draw::Any,
            |_, _| true,
            |task, repo| {
                seen.borrow_mut().push(repo.to_owned());
                task == "docs"
            },
        );
        assert_eq!(picked, Some(("docs", "me/free", None)));
        assert!(seen.borrow().iter().all(|repo| repo == "me/free"));
        // Both still queued, in the order they came off.
        assert_eq!(pending.pop_request(), Some(request("me/busy", "docs")));
        assert_eq!(pending.pop(), Some((ForgeKind::Github, "me/busy".into())));
        assert!(pending.is_empty());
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
