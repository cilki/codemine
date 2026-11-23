//! Continuously run opencode on the sweep prompt to sweep repositories on our code
//! forge. Each turn runs in a fresh session against a per-repo clone that
//! stays cloned and codegraph-indexed across turns (but not across restarts),
//! back-to-back with the previous one, or beside others on other repositories
//! as the concurrency setting allows. Everything except the CLI flags is
//! configured through the always-on web UI and persisted in the workspace.

mod child;
mod chooser;
mod commands;
mod config;
mod deliveries;
mod disk;
mod emblem;
mod events;
mod eyes;
#[cfg(feature = "hostinfo")]
mod host;
mod http;
mod humans;
mod identity;
mod ledger;
mod models;
mod opencode;
mod precheck;
mod probe;
mod prompts;
mod proxy;
mod receipt;
mod savings;
mod scan;
mod schedule;
mod settings;
mod signing;
mod status;
mod sync;
mod turn;
mod usage;
mod webui;
mod workspace;

use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::config::{Cli, Config, Forge, ForgeKind, USAGE};
use crate::settings::{Problem, Settings, SettingsStore};
use crate::status::{Activity, Outcome, Shared, Status};
use crate::turn::{Draw, Drawn, Idle};

fn main() -> Result<()> {
    let Some(mut cli) = Cli::parse(std::env::args())? else {
        // The emblem above the usage text, in block letters in the project
        // color. Nothing is drawn when the output is a pipe or a file, or when
        // the user has asked for no color, so `codemine --help | ...` is the
        // text alone. The `USAGE` that error messages carry is never adorned.
        if let Some(emblem) = cilki::terminal::banner(&cilki::emblem::CODEMINE, 56, 7) {
            println!("{emblem}");
        }
        println!("{USAGE}");
        return Ok(());
    };
    init_logging();
    // Held, not dropped: the workspace is this process's for as long as it
    // runs, and letting go of the handle would let a second runner in.
    let _workspace = setup(&mut cli)?;
    // Before anything reads the task pool, which is fixed once read.
    prompts::load_custom_tasks(&cli.workspace.join(prompts::CUSTOM_TASKS))?;
    // Checked here, with the pool known, rather than after a turn's worth of
    // setup: a misspelt `--task` should fail at once.
    let mut run = match cli.run.take() {
        Some((task, repo)) => match prompts::task(&task) {
            Some(task) => Some((task.slug.as_str(), repo)),
            None => bail!("--task: no task is called {task}"),
        },
        None => None,
    };
    // `--once --task --repo` takes that turn and nothing the chooser would.
    let named = run.is_some();

    let store = Arc::new(SettingsStore::load(cli.workspace.join("config.json"))?);
    // Point opencode at the proxy before anything lists models. The web UI
    // re-runs this whenever the proxy settings change, and `runnable` before
    // every turn, since a turn can leave the file pointing elsewhere.
    prompts::install_provider(&prompts::opencode_config_dir(), &store.snapshot().0.proxy)?;
    // What each pair has already passed on — a thread, a review request, a
    // conflict it found nothing to do about — which the chooser is shown so
    // the same event doesn't give it a second turn. Held in memory: a
    // restart reads the forge afresh.
    let marks = Arc::new(probe::Marks::default());
    // Where the commits the push tasks had answered for were kept before
    // the chooser compared the default branch's last move with the ledger.
    if let Err(err) = workspace::remove(&cli.workspace.join("heads.json")) {
        warn!("{err:#}");
    }
    // The PRs and issues turns opened and what became of them: what the page
    // colors each turn's links by.
    let ledger = Arc::new(deliveries::Deliveries::load(
        cli.workspace.join("deliveries.json"),
    ));
    // What every pair has yielded and when it last ran, which the chooser
    // is shown.
    let weights = Arc::new(ledger::Ledger::load(cli.workspace.join("ledger.json")));
    let status = Shared::new();
    // The turn list, its totals and the rate limit's completions, as the
    // previous process left them; new turn ids carry on past the old ones.
    let last_id = Status::update(&status, |s| {
        s.restore(
            cli.workspace.join("history.json"),
            &cli.workspace.join("logs"),
        )
    });
    turn::resume_ids_after(last_id);
    // The stored limit, from here on kept current by the web UI's settings
    // edits, which are the only way the settings change.
    Status::update(&status, |s| {
        s.allowance.set_limit(store.snapshot().0.rate_limit)
    });
    // What wakes the chooser — forge activity the watcher below queues — and
    // the turns the user asks for by name, from the web UI or `--task`.
    let pending = events::Pending::new();
    let addr = webui::spawn(
        cli.listen,
        status.clone(),
        store.clone(),
        pending.clone(),
        ledger.clone(),
        cli.workspace.clone(),
    )?;
    info!("webui listening on http://{addr}");

    // Warm the model listing off the startup path: `opencode models` can
    // take the better part of a minute on small hosts, and the first
    // settings page load shouldn't stall for it.
    // The listing is narrowed to what the proxy serves, so the warmup needs
    // the proxy settings too.
    // Asked here, ahead of the warmup, so the version is read (and logged)
    // once rather than raced for by the warmup and the main loop. A failure
    // is the main loop's to report.
    drop(opencode::detect());
    let warm_against = store.snapshot().0.proxy;
    std::thread::Builder::new()
        .name("models".into())
        .spawn(move || drop(config::models(&warm_against)))?;

    // Watch the forge for activity: a comment, a review request or an
    // assignment wakes the chooser, ends the between-turn sleep early, and
    // has the chooser asked outside the schedule's window too, where only
    // someone waiting justifies a turn.
    events::spawn(store.clone(), pending.clone())?;

    // Clear what turns left on the disk once it is old, or sooner when space
    // runs low, during turns too; each turn marks the directories it is using.
    let in_use = disk::InUse::default();
    disk::spawn(cli.workspace.clone(), store.clone(), in_use.clone())?;

    let mut applied_generation = None;
    // The models turns found opencode refusing. Unlike the proxy auth gate
    // (`Status::oauth_gated_until`) this has no expiry: a model ID the
    // provider has renamed or retired stays wrong, so it is passed over for
    // the next one down the ranking for as long as the runner runs.
    let mut refused: BTreeSet<String> = BTreeSet::new();
    // What was last logged as blocking turns, so a blocker that needs a
    // human says so once instead of once per pass.
    let mut blocked = Blocked::default();
    // How many draws in a row have found nothing, which is what lengthens the
    // gap before the next one — see `idle_gap`.
    let mut idle_draws: u32 = 0;
    // What the chooser said that later passes act on: the pick it made
    // while the last turn ran, and how long an answer of "nothing" stands.
    let mut plan = chooser::Plan {
        ahead: !cli.once,
        ..chooser::Plan::default()
    };
    // The repositories a turn is running on, one turn each, and where those
    // turns report once they are over. The loop draws and starts turns; each
    // runs on a thread of its own, so the loop can fill the next free slot
    // while it does — see `Settings::concurrency`.
    let mut busy: BTreeSet<String> = BTreeSet::new();
    let reports = Reports::default();
    // Whether `--once` has started its turn, after which it waits for that
    // turn and exits.
    let mut took_turn = false;
    loop {
        // The turns that finished since the last pass, and the gap they ask
        // for before the next one starts: a usage-limit notice holds every
        // new start until the window reopens, but never the turns still
        // running, the way the schedule's window gates when turns start and
        // not how long they may run.
        let finished = std::mem::take(&mut *sync::lock(&reports));
        let mut rest = None;
        for done in finished {
            busy.remove(&done.repo);
            let asked = settle(done, &status, &mut refused, &mut plan);
            rest = match (rest, asked) {
                (None, asked) => asked,
                (Some(held), None) => Some(held),
                (Some(a), Some(b)) => Some(a.max(b)),
            };
        }
        if cli.once && took_turn && busy.is_empty() {
            return Ok(());
        }
        let generation = store.generation();
        let edited = || store.generation() != generation;
        let reported = || !sync::lock(&reports).is_empty();
        if let Some(usage_limit) = rest {
            sleep(&status, usage_limit, None, || {
                wake(&pending, &busy, edited(), reported())
            });
        }

        // Every slot taken — by the concurrency setting, or by the rate
        // limit, which counts a running turn as a completion still to come —
        // means nothing can start before one of them is over. Nothing else
        // is asked meanwhile: the probes below cost a proxy round trip and
        // an opencode spawn, and no answer they give could start a turn.
        let slots = match cli.once {
            true => 1,
            false => store.snapshot().0.concurrency as usize,
        };
        let slots = slots.min(status.lock().allowance.slots().unwrap_or(usize::MAX));
        if busy.len() >= slots {
            wait(60, 1, || edited() || reported());
            continue;
        }

        // Ahead of the settings: no edit on the page fixes an opencode that
        // can't say its version, and every turn would start it with flags
        // that may not be its own.
        let opencode = match opencode::detect() {
            Ok(opencode) => opencode,
            Err(reason) => {
                report_incomplete_install(&cli, &mut blocked, &status, reason)?;
                wait(INSTALL_RETRY, 1, reported);
                continue;
            }
        };
        let (settings, generation) = store.snapshot();
        // Whether the settings were edited since this pass read them, which
        // cuts every wait below short so the edit applies at once.
        let edited = || store.generation() != generation;
        let mut problems = settings.problems();
        // Set after a turn died on proxy auth: a short flat pause, since
        // refreshing is CLIProxyAPI's continuous job and anything it can't fix
        // on its own needs a human either way — which the health problem
        // surfaces independently.
        let auth_gated = status.lock().oauth_gated_until;
        if let Some(retry_at) = auth_gated {
            if status::epoch_now() >= retry_at {
                info!("retrying after the proxy auth gate expired");
                Status::update(&status, |s| s.oauth_gated_until = None);
            } else {
                problems.push(Problem::new(
                    "proxy-card",
                    "the last turn failed to authenticate with CLIProxyAPI; \
                     retrying shortly",
                ));
            }
        }
        let cfg = match runnable(
            &cli.workspace,
            &settings,
            problems,
            &refused,
            generation,
            &mut applied_generation,
        ) {
            Ok(cfg) => cfg,
            Err(problems) => {
                report_blocker(&cli, &mut blocked, &status, problems)?;
                wait(UNCONFIGURED_RETRY, 1, reported);
                continue;
            }
        };
        // Queued once there is a forge to queue it on, and taken by the pick
        // ahead of anything else.
        if let Some((task, repo)) = run.take() {
            pending.request(events::Request {
                kind: cfg.forge.kind,
                repo,
                task,
                focus: None,
            });
        }

        // Paused from the web UI: nothing starts, whoever asked for it. The
        // queues keep filling meanwhile and are taken up on resuming, and the
        // turns already under way run on, each reporting as it finishes.
        // Behind the settings checks, so a blocker still shows against its
        // field while the runner is paused.
        let paused = || status.lock().paused;
        if paused() {
            Status::update(&status, |s| s.activity = Activity::Paused);
            once_only(&cli, "the runner is paused")?;
            wait(60, 1, || edited() || !paused() || reported());
            continue;
        }

        // The schedule's window gates the turns the chooser picks on its own:
        // forge activity — a review request, a comment on the bot's PR —
        // still has it asked off hours, told that only someone waiting
        // justifies a turn, and a turn asked for by name runs regardless.
        // Off-hours holds come before the rate limit, whose completions age
        // out across the closed stretch the same as any idle time; a turn
        // already under way is left to finish, since the window gates when
        // turns start, not how long they may run.
        let draw = match settings.schedule.hold(schedule::local_second_of_day()) {
            _ if named => Draw::Named,
            None => Draw::Any,
            Some(_) if pending.startable(&busy) => {
                info!("forge activity off hours; asking the chooser about it");
                Draw::OffHours
            }
            Some(closed) => {
                let until = status::epoch_now() + closed;
                Status::update(&status, |s| s.activity = Activity::OffHours { until });
                once_only(&cli, "the schedule's window is closed")?;
                // Sliced like the rate-limit wait, and cut short by an edit,
                // so a widened window applies at once instead of at the end
                // of the hold — and by forge activity, which may run off
                // hours.
                wait(closed.min(60), 1, || {
                    edited() || paused() || pending.startable(&busy) || reported()
                });
                continue;
            }
        };

        // Ask the rate limit whether its window has room for another
        // completed task beside the ones that may yet complete. The window
        // is the one in the shared status, whose limit the web UI sets on
        // every edit — see `status::Window` — so an edit applies to the
        // completions on record at once.
        let now = status::epoch_now();
        let hold = status.lock().allowance.hold(now, busy.len());
        if let Some(left) = hold {
            Status::update(&status, |s| {
                s.activity = Activity::RateLimited { until: now + left }
            });
            once_only(&cli, "the rate limit's window is full")?;
            // Sleep in slices and fall back into the loop, cut short by an
            // edit, so a limit raised in the web UI applies at once instead
            // of at the end of the wait.
            wait(left.min(60), 1, || edited() || paused() || reported());
            continue;
        }

        // Ask what became of the PRs and issues earlier turns opened, the
        // ones not asked about within the hour; nothing at all most passes.
        ledger.settle(&cfg.forge, status::epoch_now());
        match turn::draw(
            &cfg, &opencode, &status, &pending, &marks, &weights, draw, &busy, &mut plan,
        ) {
            Ok(Drawn::Idle(_)) if named => {
                bail!("--once: the named turn could not run; the log above says why");
            }
            // An off-hours pass whose activity the chooser found needed no
            // turn says nothing about the pool. Straight back around into
            // the hold, with no idle gap and no "nothing to do" — the queue
            // was drained, and the watcher only refills it on a newer feed
            // stamp, so there is nothing to spin on.
            Ok(Drawn::Idle(Idle::NothingToDo | Idle::ChooserFailed)) if draw == Draw::OffHours => {
                info!("the activity off hours needed no turn; back to the hold");
            }
            // Paused while the pass was under way: straight back around into
            // the pause, with whatever it had picked kept for after it.
            Ok(Drawn::Idle(Idle::Paused)) => {
                once_only(&cli, "the runner is paused")?;
                continue;
            }
            // The pass took no turn because not one enabled repository is
            // listed: renamed, deleted, archived, or out of the token's
            // reach. Only a human can clear that, so it is a blocker like any
            // settings problem, tied to the repository picker that fixes it.
            Ok(Drawn::Idle(Idle::NoListedRepos)) => {
                // The pool is broken rather than caught up, so the next draw
                // after it is fixed is a first draw again.
                idle_draws = 0;
                let problem = Problem::new(
                    "repos",
                    "none of the enabled repositories are listed by the forge, or all are archived",
                );
                report_blocker(&cli, &mut blocked, &status, vec![problem])?;
                // Re-asked on the turn interval rather than the settings one:
                // this answer costs a repository listing, where re-reading the
                // settings costs nothing. Sliced and cut short by an edit, so
                // a corrected enabled set applies at once.
                wait(POOL_RETRY, 5, || edited() || reported());
            }
            // A caught-up pool is no problem at all — just what a runner with
            // nothing to do looks like — and mustn't flag the settings.
            Ok(Drawn::Idle(Idle::NothingToDo)) => {
                // Said once, not once per pass: this answer stands until
                // something happens on the forge or a task comes due. Not
                // said at all while turns are running, which is no runner
                // with nothing to do.
                if busy.is_empty() && blocked.news(&[NOTHING_TO_DO.to_owned()]) {
                    info!("{NOTHING_TO_DO}");
                }
                idle_draws = idle_draws.saturating_add(1);
                if !cli.once {
                    sleep(&status, None, Some(idle_draws), || {
                        wake(&pending, &busy, edited(), reported())
                    });
                }
            }
            // The chooser gave no usable answer, which it has logged. Backed
            // off like a pass with nothing to do, so a chooser that keeps
            // failing is asked every ten minutes rather than every minute.
            Ok(Drawn::Idle(Idle::ChooserFailed)) => {
                idle_draws = idle_draws.saturating_add(1);
                if !cli.once {
                    sleep(&status, None, Some(idle_draws), || {
                        wake(&pending, &busy, edited(), reported())
                    });
                }
            }
            Ok(Drawn::Turn(started)) => {
                idle_draws = 0;
                took_turn = true;
                if blocked.cleared() {
                    info!("taking turns again");
                }
                let repo = started.repo().to_owned();
                busy.insert(repo.clone());
                if let Err(err) = start(
                    *started, cfg, opencode, &status, &marks, &ledger, &weights, &in_use, &reports,
                ) {
                    // The turn never got a thread to run on, so it is over
                    // before it began; the repository is free again.
                    error!("failed to start the turn on {repo}: {err:#}");
                    busy.remove(&repo);
                    took_turn = false;
                    if !cli.once {
                        sleep(&status, None, None, || {
                            wake(&pending, &busy, edited(), reported())
                        });
                    }
                }
                // Straight back around: the next free slot, if there is
                // one, is drawn for at once.
                continue;
            }
            // A failing draw (bad token, unreachable forge, ...) must not
            // kill the runner now that config is editable at runtime.
            Err(err) => {
                idle_draws = 0;
                error!("turn failed: {err:#}");
                Status::update(&status, |s| s.log_tail = format!("turn failed: {err:#}"));
                if !cli.once {
                    sleep(&status, None, None, || {
                        wake(&pending, &busy, edited(), reported())
                    });
                }
            }
        }
        if cli.once && busy.is_empty() {
            return Ok(());
        }
    }
}

/// What the turns running on their own threads hand back as they finish,
/// oldest first, for the main loop to act on.
type Reports = Arc<std::sync::Mutex<Vec<Done>>>;

/// One finished turn, as the main loop needs it: the pair it ran (the
/// repository it held, and the task whose repeat pick the chooser drops),
/// the model it ran on (which a refusal is held against), and how it went.
struct Done {
    task: String,
    repo: String,
    model: String,
    ran: Result<turn::Ran>,
}

/// Run a drawn turn on a thread of its own, which reports to `reports` when
/// it is over — whether the turn ran, failed, or panicked, so its repository
/// can never be held for good.
#[allow(clippy::too_many_arguments)]
fn start(
    started: turn::Started,
    cfg: Config,
    opencode: opencode::Version,
    status: &Shared,
    marks: &Arc<probe::Marks>,
    ledger: &Arc<deliveries::Deliveries>,
    weights: &Arc<ledger::Ledger>,
    in_use: &disk::InUse,
    reports: &Reports,
) -> Result<()> {
    let (status, marks, reports) = (status.clone(), marks.clone(), reports.clone());
    let (ledger, weights, in_use) = (ledger.clone(), weights.clone(), in_use.clone());
    let id = started.id();
    let cleanup = status.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("turn-{id}"))
        .spawn(move || {
            let (task, repo) = (started.task().to_owned(), started.repo().to_owned());
            let model = started.model().to_owned();
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                started.run(&cfg, &opencode, &status, &marks, &ledger, &weights, &in_use)
            }))
            .unwrap_or_else(|_| {
                Status::update(&status, |s| s.running.retain(|turn| turn.id != id));
                Err(anyhow::anyhow!("the turn's thread panicked"))
            });
            sync::lock(&reports).push(Done {
                task,
                repo,
                model,
                ran,
            });
        });
    if let Err(err) = spawned {
        Status::update(&cleanup, |s| s.running.retain(|turn| turn.id != id));
        return Err(err.into());
    }
    Ok(())
}

/// Act on a finished turn: a proxy auth failure gates turns for a while, a
/// refused model is passed over from then on, a completion is logged against
/// the rate limit (the turn's record already put it in the window), and what
/// the chooser answered while the turn ran is kept in `plan` for the next
/// pass. Returns the gap the turn asks for before the
/// next one starts — None for none at all, `Some(usage_limit)` otherwise —
/// since a cancelled turn heads straight into the next one, that being the
/// button's promise, but a usage-limit backoff still holds: retrying early
/// just burns the next turn on the same limit.
fn settle(
    done: Done,
    status: &Shared,
    refused: &mut BTreeSet<String>,
    plan: &mut chooser::Plan,
) -> Option<Option<u64>> {
    let turn::Ran {
        verdict,
        outcome,
        next,
    } = match done.ran {
        Ok(ran) => ran,
        // A failing turn (unreachable forge, a clone that can't be written,
        // ...) must not kill the runner now that config is editable at
        // runtime.
        Err(err) => {
            error!("turn failed: {err:#}");
            Status::update(status, |s| s.log_tail = format!("turn failed: {err:#}"));
            return Some(None);
        }
    };
    if let Some(next) = next {
        chooser::keep(plan, next, (&done.task, &done.repo), status::epoch_now());
    }
    if verdict.auth_error {
        let until = status::epoch_now() + AUTH_RETRY;
        error!(
            "the turn died on proxy auth; holding turns for {} minutes",
            AUTH_RETRY / 60
        );
        Status::update(status, |s| s.oauth_gated_until = Some(until));
    }
    if let Some(complaint) = verdict.rejected_model {
        error!(
            "opencode refused {}, passing over it from now on: {complaint}",
            done.model
        );
        refused.insert(done.model);
    }
    if outcome == Outcome::Completed {
        // The turn's record already put it in the window; this only logs
        // where that leaves the limit.
        let used = status.lock().allowance.used(status::epoch_now());
        if let Some((used, limit)) = used {
            info!(
                "{used} of {} completed tasks in the last {}h",
                limit.tasks, limit.hours
            );
        }
    }
    (outcome != Outcome::Canceled || verdict.usage_limit.is_some()).then_some(verdict.usage_limit)
}

/// What cuts a pause between turns short, as the line that says so: forge
/// activity some free repository can take, a settings edit, or a running
/// turn finishing, whose report the loop has to act on. None while the pause
/// still applies.
fn wake(
    pending: &events::Pending,
    busy: &BTreeSet<String>,
    edited: bool,
    reported: bool,
) -> Option<&'static str> {
    if pending.startable(busy) {
        Some("forge activity; ending the sleep early")
    } else if edited {
        Some("settings edited; drawing again")
    } else if reported {
        Some("a turn finished; ending the sleep early")
    } else {
        None
    }
}

/// How long the loop waits before looking again while something blocks turns
/// from running. The web UI is how those get fixed, so this is also how long
/// a fix takes to be noticed.
const UNCONFIGURED_RETRY: u64 = 5;

/// How long the loop waits before re-asking the forge for its repository
/// listing when not one enabled repository came back. Longer than
/// `UNCONFIGURED_RETRY`, because this blocker costs a listing to re-ask
/// where the settings cost nothing to re-read.
const POOL_RETRY: u64 = 60;

/// Said when the chooser finds nothing worth a turn. Not a blocker — this is what
/// a runner that has caught up with its repositories looks like — so it is
/// reported as the runner's state rather than as something to fix.
const NOTHING_TO_DO: &str = "the chooser found nothing worth a turn on any enabled repository";

/// Log, show, and (under `--once`) give up on whatever is keeping turns from
/// running. The web UI shows the problems against the fields that fix them,
/// but the runner's own output is where someone reading `docker logs` looks
/// to find out why nothing is happening — and only once per distinct set,
/// since a blocker needing a human stands for as long as it takes them to
/// notice while the loop revisits it every few seconds.
fn report_blocker(
    cli: &Cli,
    blocked: &mut Blocked,
    status: &Shared,
    problems: Vec<Problem>,
) -> Result<()> {
    let reasons: Vec<String> = problems.iter().map(|p| p.message.clone()).collect();
    if blocked.news(&reasons) {
        for reason in &reasons {
            warn!("turns are blocked: {reason}");
        }
    }
    Status::update(status, |s| s.activity = Activity::Unconfigured { problems });
    once_only(cli, &reasons.join("; "))
}

/// Log, show, and (under `--once`) give up on an opencode that can't say its
/// version. Kept apart from `report_blocker` because it isn't a settings
/// problem: the page has no field to mark, only the install to point at. The
/// reason also goes in the log pane, where the page's reader is looking when
/// no turn is running.
fn report_incomplete_install(
    cli: &Cli,
    blocked: &mut Blocked,
    status: &Shared,
    reason: String,
) -> Result<()> {
    let said = format!("incomplete install: opencode --version failed: {reason}");
    if blocked.news(std::slice::from_ref(&said)) {
        error!("turns are blocked: {said}");
    }
    Status::update(status, |s| {
        s.log_tail = said.clone();
        s.activity = Activity::IncompleteInstall { reason };
    });
    once_only(cli, &said)
}

/// How often an incomplete install is asked about again. Only the install
/// fixes it, and asking spawns opencode, so less often than the settings are
/// re-read.
const INSTALL_RETRY: u64 = 60;

/// What `--once` does when a turn can't start at all. The flag promises a
/// single turn and an exit, so every hold the loop would otherwise sit out —
/// unsound settings, an unreachable proxy, a closed schedule window, a full
/// rate-limit window — has to end the process rather than be waited on: all of them
/// need either an edit in the web UI or the clock to move, and under `--once`
/// there is nobody watching the UI. A turn that ran and found nothing to do
/// is not this: that one took its turn, and still exits successfully.
fn once_only(cli: &Cli, reason: &str) -> Result<()> {
    match cli.once {
        true => bail!("--once: no turn could start because {reason}"),
        false => Ok(()),
    }
}

/// What the loop last said about why it isn't taking turns — unsound
/// settings, a repository set the forge doesn't list, or a pool with nothing
/// left to do. Every one of those stands until something outside the runner
/// moves, and the loop revisits it every `UNCONFIGURED_RETRY` to a minute;
/// without this the ones that log would repeat the identical line for as
/// long as they last.
#[derive(Default)]
struct Blocked(Option<Vec<String>>);

impl Blocked {
    /// Whether these reasons are worth logging: the first set seen, or any
    /// change to the one standing. The same set again is not news.
    fn news(&mut self, reasons: &[String]) -> bool {
        if self.0.as_deref() == Some(reasons) {
            return false;
        }
        self.0 = Some(reasons.to_vec());
        true
    }

    /// Note that a turn ran after all; true only on the pass that ends a
    /// quiet stretch, so the recovery is logged exactly once too. Asked only
    /// once a turn has actually run, since that — not a settings edit — is
    /// what proves the stretch over.
    fn cleared(&mut self) -> bool {
        self.0.take().is_some()
    }
}

/// Everything that has to hold before a turn can run, asked in the order
/// that costs the least to find out: the proxy is reachable, a ranked model
/// of the provider is on offer (bar the `refused` ones opencode won't run),
/// the forge token's account is known (its login and commit email come from
/// the forge, not the settings), and git and tea have been taught the
/// current token.
/// `blocking` is what the caller already knows stands in the way — unsound
/// settings, or the hold after a turn died on proxy auth — and short-circuits
/// the rest, since every check below costs a round trip. The error side is
/// what the web UI shows as blocking turns, each problem tied to the field
/// that fixes it.
fn runnable(
    workspace: &Path,
    settings: &Settings,
    blocking: Vec<Problem>,
    refused: &BTreeSet<String>,
    generation: u64,
    applied_generation: &mut Option<u64>,
) -> Result<Config, Vec<Problem>> {
    if !blocking.is_empty() {
        return Err(blocking);
    }
    if let Some(problem) = proxy::problem(&settings.proxy, &settings.provider) {
        return Err(vec![problem]);
    }
    // The proxy just probed is the one the settings name; the one the agent
    // talks to is whatever opencode's config names, and nothing keeps the two
    // together between turns. That config lives under $HOME, outside the
    // workspace, and a turn on this very repository runs the binary it just
    // built with a scratch `--workspace` but the runner's own $HOME — whose
    // startup pointed the shared file at the default proxy. Every turn after
    // it retried a refused connection for the whole of its timeout, since
    // opencode neither gives up nor says so. Reasserted on every pass, so
    // what was probed is what gets used; a correct file is read and left.
    prompts::install_provider(&prompts::opencode_config_dir(), &settings.proxy).map_err(|err| {
        vec![Problem::new(
            "proxy-card",
            format!("failed to point opencode at the proxy: {err:#}"),
        )]
    })?;
    // Which of the provider's models the turn runs on, out of what opencode
    // and the proxy offer now: a model the proxy stops serving, or a better
    // one it starts to, moves the turns with it.
    let offered = config::models(&settings.proxy);
    let models = models::resolve(&settings.provider, &settings.models, &offered, refused)
        .map_err(|reason| vec![Problem::new("s-provider", reason)])?;
    let mut cfg = settings.to_config(workspace, models);

    // Cached, so resolving is a map lookup on every pass but the first.
    // Errors are returned rather than logged here: the caller logs whatever
    // blocks turns, once per distinct set, and this runs on every pass.
    identity::resolve(&mut cfg.forge)
        .map_err(|err| vec![Problem::new("f-token", format!("{err:#}"))])?;

    if *applied_generation != Some(generation) {
        apply_forge_auth(workspace, &cfg.forge).map_err(|err| {
            vec![Problem::new(
                "",
                format!("failed to apply forge auth: {err:#}"),
            )]
        })?;
        apply_signing(workspace, &config::home(), settings.sign_commits).map_err(|err| {
            vec![Problem::new(
                "signing-card",
                format!("commits can't be signed: {err:#}"),
            )]
        })?;
        *applied_generation = Some(generation);
    }
    Ok(cfg)
}

/// How long turns are held after one died on proxy auth, in seconds. Flat
/// and short: refreshing is the proxy's continuous job, so either the blip
/// passes on its own or the health check surfaces what a human must fix.
const AUTH_RETRY: u64 = 5 * 60;

/// Sleep up to `seconds`, waking every `slice` seconds to ask `interrupt`
/// whether the wait still applies. Every pause the runner takes was computed
/// from something that can move under it — a limit raised in the web UI, a
/// window widened, a comment landing on a forge — so none of them are slept
/// out in one go.
fn wait(seconds: u64, slice: u64, interrupt: impl Fn() -> bool) {
    // Checked: adding a duration to an `Instant` panics on overflow, and this
    // runs on the thread the main loop is. A figure too far out to be a point
    // in time is not a wait anyone asked for, so it is no wait at all —
    // degrading into an immediate return keeps the loop going where the panic
    // took the whole runner down with it.
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(seconds))
        .unwrap_or_else(Instant::now);
    loop {
        if interrupt() {
            return;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(Duration::from_secs(slice)));
    }
}

/// Send logs to stderr at info and above, overridable per-module with
/// `RUST_LOG`. Timestamps are left off because the runner's output is
/// expected to be stamped by whatever supervises it.
fn init_logging() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .without_time()
        .with_ansi(std::env::var_os("NO_COLOR").is_none())
        .with_writer(std::io::stderr)
        .init();
}

/// One-time startup work that doesn't depend on the mutable settings. The
/// returned handle is this process's hold on the workspace — see
/// [`workspace::hold`] — and releases it when dropped, so the caller keeps it
/// for as long as it means to take turns.
fn setup(cli: &mut Cli) -> Result<File> {
    // Pin one answer to "where is home" into the environment before anything
    // reads it. Every tool the runner spawns resolves it for itself, and they
    // do not all agree with `config::home()` when `$HOME` is unset — which is
    // how a systemd unit without `User=` runs. `tea` then keeps the forge
    // login in `/.config/tea`, at the filesystem root, while opencode's
    // config directory and the agent's caches are all built from `/root`:
    // the login then sits outside the workspace that is supposed to hold
    // everything durable.
    // SAFETY: setup() runs before the web UI and agent threads exist, so no
    // other thread can be touching the environment.
    unsafe { std::env::set_var("HOME", config::home()) };

    // Install the embedded prompts where opencode resolves commands and
    // skills by name, so the binary works without the image copying them,
    // wire the codegraph MCP server into opencode's config when the CLI is
    // actually installed, and let rtk install its own command-rewrite plugin
    // when that CLI is there.
    prompts::install(&prompts::opencode_config_dir())?;
    prompts::install_mcp(
        &prompts::opencode_config_dir(),
        workspace::codegraph_available(),
    )?;
    prompts::install_rtk();

    // Owner-only: the workspace holds the repository clones, the turn logs,
    // and (in the container image) the proxy's subscription login, none of
    // which the runner writes itself and so none of which it can make private
    // file by file.
    workspace::private_dir(&cli.workspace)?;
    // Run from the workspace: everything the runner owns lives there, and
    // this way it doesn't pin whatever directory it was launched from. The
    // path is made absolute first so a relative --workspace still resolves
    // correctly everywhere after the change of directory.
    cli.workspace = cli
        .workspace
        .canonicalize()
        .with_context(|| format!("failed to canonicalize {}", cli.workspace.display()))?;
    std::env::set_current_dir(&cli.workspace)
        .with_context(|| format!("failed to chdir to {}", cli.workspace.display()))?;
    // set_current_dir doesn't touch the $PWD convention variable, which
    // would otherwise keep naming the launch directory to every child that
    // trusts it over getcwd.
    // SAFETY: setup() runs before the web UI and agent threads exist, so no
    // other thread can be touching the environment.
    unsafe { std::env::set_var("PWD", &cli.workspace) };

    // Claim the workspace before the step below throws its contents away
    // (and `Status::restore` prunes its logs): on a workspace another runner
    // is already using, they delete the clone its turn is working in and the
    // logs its web UI is still serving.
    let held = workspace::hold(&cli.workspace)?;

    // Every process starts from fresh clones: whatever earlier turns built,
    // branched, or left behind in them goes, as do clones of repositories
    // no longer enabled. Nothing is running in them yet.
    workspace::clear_clones(&cli.workspace)?;

    // Unsigned until the settings are read: `runnable` rewrites the file
    // with whatever they say before the first turn.
    let gitconfig = install_git_config(&cli.workspace, &config::home(), false)?;
    // SAFETY: setup() runs before the web UI and agent threads exist, so no
    // other thread can be touching the environment.
    unsafe { std::env::set_var("GIT_CONFIG_GLOBAL", &gitconfig) };
    Ok(held)
}

/// Write the git config the runner owns and return its path, for
/// `GIT_CONFIG_GLOBAL`: neither `~/.gitconfig` (mounted read-only from the
/// host) nor `/etc/gitconfig` (root-only) can be counted on to take the
/// credential helper. Every git the runner spawns, opencode's included,
/// inherits the variable. The real global config is chained in with
/// `include.path`, so the user's identity and everything else they set still
/// applies; git ignores the include when the file isn't there. With `sign`,
/// every commit and tag is signed with the workspace's key — see
/// [`signing::git_config`].
fn install_git_config(workspace: &Path, home: &Path, sign: bool) -> Result<PathBuf> {
    let path = workspace.join("gitconfig");
    // The home directory is passed in, resolved by `config::home()`, rather
    // than read straight out of the environment here: that dropped the
    // include altogether whenever `$HOME` was unset — silently losing the
    // user's git identity and everything else they configured, on exactly
    // the deployments that have no `$HOME`.
    let mut config = format!(
        "[include]\n\tpath = {}\n",
        home.join(".gitconfig").display()
    );
    // The empty `helper =` first: it clears every helper the included config
    // brought along, the URL-specific ones included. Without it, an image or
    // user config that names its own helper for the forge is asked before
    // the store, and git takes the first answer that has both a username and
    // a password, an empty username counting. That is how the emb-build
    // image's `!glab auth git-credential` entry, answering `username=` with
    // the token from its environment, had every push on GitLab refused with
    // `HTTP Basic: Access denied` while the store, which held the credential
    // git was meant to send, was never consulted at all.
    config.push_str(&format!(
        "[credential]\n\thelper =\n\thelper = store --file={}\n",
        workspace::git_credentials(workspace).display()
    ));
    if sign {
        config.push_str(&signing::git_config(&signing::key_path(workspace)));
    }
    std::fs::write(&path, config).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(path)
}

/// Rewrite the runner's git config to sign commits or not, as the settings
/// say. Signing on, the key is made if the workspace has none yet and one
/// commit is signed in a scratch repository first: a missing `ssh-keygen` or
/// an unusable key then holds turns with the reason on the page, rather than
/// failing every commit in every turn with `gpg failed to sign the data`.
fn apply_signing(workspace: &Path, home: &Path, sign: bool) -> Result<()> {
    if sign {
        signing::ensure_key(workspace)?;
    }
    let gitconfig = install_git_config(workspace, home, sign)?;
    if sign && let Err(err) = signing::probe(&gitconfig) {
        // Back to unsigned, so nothing reads a config that can't commit;
        // turns are held either way until this is fixed.
        install_git_config(workspace, home, false)?;
        return Err(err);
    }
    Ok(())
}

/// Let git and tea authenticate to the configured forge; re-run whenever
/// the settings change so a new token, URL, or forge takes effect on the
/// next turn.
fn apply_forge_auth(workspace: &Path, forge: &Forge) -> Result<()> {
    workspace::write_private(
        &workspace::git_credentials(workspace),
        credential_line(forge).as_bytes(),
    )?;

    // Log tea in so its commands work without further setup; gh and glab need
    // no login because the runner passes GITHUB_TOKEN and GITLAB_TOKEN to
    // them directly. Drop any previous login first, since `tea login add`
    // refuses to update an existing name.
    if forge.kind == ForgeKind::Gitea {
        // Ignored: there is usually no previous login to delete.
        drop(child::output(
            Command::new("tea").args(["login", "delete", "gitea"]),
        ));
        // The token goes in through tea's own environment variable rather
        // than `--token`, because `/proc/<pid>/cmdline` is world-readable:
        // an option carries the token to every local user for as long as
        // the command runs, where an environment variable is readable only
        // by the owning user. This is how gh and glab are already given
        // theirs (`Forge::env`), and why the Gitea API calls make their own
        // request (`crate::http`) instead of handing a token to a child.
        child::output(
            Command::new("tea")
                .args(["login", "add", "--name", "gitea", "--url", &forge.url])
                .env("GITEA_SERVER_TOKEN", &forge.token),
        )?;
    }
    Ok(())
}

/// One line of git's credential store: the forge's URL with the account's
/// user and token inserted as its userinfo, which is how every git the runner
/// spawns authenticates to that forge.
///
/// Both halves are percent-encoded, because git reads this file as URLs and
/// neither half is text the runner chose. The token arrives over the settings
/// API as arbitrary JSON, or straight out of a hand-edited `config.json`,
/// which `SettingsStore::load` deserializes without going through the UI's
/// validation at all — the same reason `crate::http::get` sends a secret as a
/// typed `HeaderValue` rather than as assembled text. Gitea's user is no more
/// trusted: it is the account login the forge itself reported, filled in by
/// `identity::resolve`.
///
/// Written raw, the delimiters of the format the value lands in were the
/// value's to choose, and git's own decoding of this file made that two
/// different failures:
///
/// - A `%` was read as the start of an escape, so the secret git authenticated
///   with was not the secret that was configured: a token `pct%41bc` reached
///   the forge as `pctAbc`. Every push and fetch failed its authentication
///   while `tea`, `gh` and `glab` — which are handed the token through their
///   environment, not through this file — kept working, so nothing on the page
///   pointed at the token.
/// - A `/`, `@`, `#`, `?` or newline ended the authority early, leaving a line
///   git could not read a credential out of at all. It then fell through to
///   asking for a username on a terminal the runner does not have, and every
///   clone, fetch and push on that forge died with `could not read Username`.
fn credential_line(forge: &Forge) -> String {
    format!(
        "{}\n",
        forge.url.replacen(
            "://",
            &format!(
                "://{}:{}@",
                http::encode(forge.credential_user(), false),
                http::encode(&forge.token, false)
            ),
            1,
        )
    )
}

/// The longest a usage-limit notice may hold the runner. The epoch it names
/// is read out of the turn log, which is the agent's own output and so
/// carries whatever the repository under the turn printed into it. The widest
/// usage window a subscription has is a weekly one, so a reopening further
/// out than that is a number that reached the log some other way, and obeying
/// it costs far more than re-asking does: the usage hold is the one wait
/// nothing can cut short, so until the process is restarted the runner takes
/// no turns at all.
const MAX_USAGE_HOLD: u64 = 7 * 24 * 3600;

/// The gap after a turn that ran, after one that failed, and before the first
/// re-draw once the pool goes quiet. Short: taking the next turn is the point
/// of the process.
const TURN_GAP: u64 = 60;

/// The longest gap between draws on a runner that keeps finding nothing. A
/// draw is not free — it asks the forge for its repository listing, its
/// notification feed, and the open PRs and issues on each repository — so a
/// pool that has been caught up for a quarter of an hour is asked every ten
/// minutes rather than every minute.
const MAX_IDLE_GAP: u64 = 10 * TURN_GAP;

/// How long to wait before drawing again after `streak` draws in a row that
/// found nothing, doubling from `TURN_GAP` up to `MAX_IDLE_GAP`.
///
/// Backing off costs nothing a caught-up runner needs, because the draw is
/// not what notices work arriving: the activity watcher polls the forge's
/// feed on its own thread and pushes onto `pending`, which cuts this wait
/// short, and a settings edit cuts it short too. What is left to wait for is
/// a conflict or a new issue the feed doesn't announce, a push, or a task
/// coming due — work that was not urgent a minute ago and is not urgent ten
/// minutes later either. A chooser that answered "nothing" isn't asked again
/// before `chooser::QUIET_SECS` anyway.
fn idle_gap(streak: u32) -> u64 {
    // Clamped before the shift: `TURN_GAP << 64` is undefined, and anything
    // past the fourth doubling is already over the cap.
    let doublings = streak.saturating_sub(1).min(16);
    (TURN_GAP << doublings).min(MAX_IDLE_GAP)
}

/// How long to hold before the next turn, and whether the hold is a usage
/// window — which, unlike an ordinary pause, fresh forge activity may not cut
/// short, since nothing can run before the window reopens. `usage_limit` is
/// the epoch an exhausted usage window reopens at, when the turn's log named
/// one. `idle` carries the number of consecutive draws that have found
/// nothing, and is None when the pass took a turn.
fn hold(usage_limit: Option<u64>, idle: Option<u32>, now: u64) -> (u64, bool) {
    match usage_limit {
        // A minute past the reopening, so the next turn isn't racing it.
        Some(epoch) if epoch > now => {
            let asked = (epoch - now).saturating_add(60);
            if asked > MAX_USAGE_HOLD {
                warn!(
                    "usage: the log asks for a {asked}s hold, further out than a \
                     usage window reaches; holding {MAX_USAGE_HOLD}s instead"
                );
            }
            (asked.min(MAX_USAGE_HOLD), true)
        }
        _ => (idle.map_or(TURN_GAP, idle_gap), false),
    }
}

/// When the usage window is exhausted, the log names the epoch at which it
/// reopens; wait for that instead of burning turns until then. Otherwise pause
/// just long enough to keep a failing run from spinning the loop. `wake` says
/// what, if anything, ends the pause early — see the function of that name.
/// Under `--once` the caller doesn't pause at all.
fn sleep(
    status: &status::Shared,
    usage_limit: Option<u64>,
    idle: Option<u32>,
    wake: impl Fn() -> Option<&'static str>,
) {
    let now = status::epoch_now();
    let (seconds, limited) = hold(usage_limit, idle, now);
    let until = now + seconds;
    if limited {
        info!(
            "usage: limit reached; sleeping until {}",
            deliveries::format_rfc3339(until)
        );
    }
    Status::update(status, |s| {
        s.activity = paused_as(limited, idle.is_some(), until);
    });
    // Sliced, so fresh forge activity starts the next turn right away
    // instead of waiting out the pause — and so does a settings edit, which
    // the idle gap makes worth checking: a task or repository enabled while
    // the runner has nothing to do must not wait out a ten-minute gap that
    // was computed before it existed. A pause ends it too, so the page shows
    // the runner paused rather than counting down to a turn that won't start.
    // The usage-limit hold is slept out in full: nothing can run before the
    // window reopens.
    wait(seconds, 5, || {
        if limited {
            return false;
        }
        if status.lock().paused {
            return true;
        }
        match wake() {
            Some(why) => {
                info!("{why}");
                true
            }
            None => false,
        }
    });
}

/// What a pause between turns reads as on the page: an exhausted usage
/// window, a pool the draw found nothing in, or the ordinary gap after a turn
/// that ran. The last two used to be the same state, so a runner that had
/// never found anything to do was indistinguishable from one taking turns.
fn paused_as(limited: bool, idle: bool, until: u64) -> Activity {
    match (limited, idle) {
        (true, _) => Activity::UsageLimit { until },
        (false, true) => Activity::Idle { until },
        (false, false) => Activity::Sleeping { until },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;

    /// The config the runner hands every git it spawns, `opencode`'s
    /// included, via `GIT_CONFIG_GLOBAL`: it has to carry the credential
    /// helper (nothing can push without it) and chain in the real global
    /// config, which is the only way the user's own git settings survive the
    /// variable being overridden. The include used to be conditional on
    /// `$HOME` being in the environment, so the deployments that have no
    /// `$HOME` were the ones that silently lost it.
    #[test]
    fn the_git_config_chains_the_users_own() {
        let workspace = tempfile::tempdir().unwrap();

        let path = install_git_config(workspace.path(), Path::new("/home/bot"), false).unwrap();
        assert_eq!(path, workspace.path().join("gitconfig"));
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("path = /home/bot/.gitconfig"), "{written}");
        assert!(
            written.contains(&format!(
                "helper = store --file={}",
                workspace::git_credentials(workspace.path()).display()
            )),
            "{written}"
        );
    }

    /// Signing is written only when the setting asks for it, and after the
    /// include: git takes the last value it reads, so a user config that
    /// turns signing off, or points it at another key or program, must not
    /// get the final word.
    #[test]
    fn the_git_config_signs_only_when_asked_and_over_the_users_own() {
        let workspace = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join(".gitconfig"),
            "[commit]\n\tgpgsign = false\n[gpg \"ssh\"]\n\tprogram = /bin/false\n",
        )
        .unwrap();
        let get = |config: &Path, key: &str| {
            let out = child::output(
                Command::new("git")
                    .args(["config", "--get", key])
                    .env("GIT_CONFIG_GLOBAL", config)
                    .env("GIT_CONFIG_NOSYSTEM", "1"),
            )
            .unwrap();
            String::from_utf8(out).unwrap().trim().to_owned()
        };

        let unsigned = install_git_config(workspace.path(), home.path(), false).unwrap();
        let written = std::fs::read_to_string(&unsigned).unwrap();
        assert!(!written.contains("gpgsign"), "{written}");
        assert_eq!(get(&unsigned, "commit.gpgsign"), "false");

        let signed = install_git_config(workspace.path(), home.path(), true).unwrap();
        let written = std::fs::read_to_string(&signed).unwrap();
        assert!(
            written.find("[include]") < written.find("gpgsign"),
            "{written}"
        );
        assert_eq!(get(&signed, "commit.gpgsign"), "true");
        assert_eq!(get(&signed, "tag.gpgsign"), "true");
        assert_eq!(get(&signed, "gpg.format"), "ssh");
        assert_eq!(get(&signed, "gpg.ssh.program"), "ssh-keygen");
        assert_eq!(
            get(&signed, "user.signingkey"),
            signing::key_path(workspace.path()).display().to_string()
        );
    }

    /// The included config is the user's, or the image's, and it may name a
    /// credential helper of its own for the forge: the emb-build image does,
    /// with `!glab auth git-credential` for its GitLab. Git asks helpers in
    /// config order and stops at the first that answers with both a username
    /// and a password, an empty username included, so a helper the include
    /// brought in was answering for the store, and every push the store was
    /// written for failed with `HTTP Basic: Access denied`. The store has to
    /// be the only helper git consults.
    #[test]
    fn the_git_config_lets_nothing_included_answer_for_the_store() {
        let workspace = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        // A helper that answers like glab does with a token from its
        // environment and no config: a password under an empty username.
        let impostor = home.path().join("impostor.sh");
        std::fs::write(
            &impostor,
            "#!/bin/sh\n[ \"$1\" = get ] && { echo username=; echo password=IMPOSTOR; }\n",
        )
        .unwrap();
        std::fs::set_permissions(&impostor, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            home.path().join(".gitconfig"),
            format!(
                "[credential \"https://forge.example.com\"]\n\thelper =\n\thelper = {}\n",
                impostor.display()
            ),
        )
        .unwrap();

        let config = install_git_config(workspace.path(), home.path(), false).unwrap();
        std::fs::write(
            workspace::git_credentials(workspace.path()),
            credential_line(&forge("bot", "s3cret")),
        )
        .unwrap();

        let answer = credential_fill(&config);
        assert!(answer.contains("username=bot\n"), "{answer}");
        assert!(answer.contains("password=s3cret\n"), "{answer}");
    }

    /// The credential store holds the forge token, so it ends up owner-only
    /// however it was left: a store some other hand made world-readable is
    /// narrowed on the next write, not rewritten in place at its old mode.
    #[test]
    fn the_credential_store_is_rewritten_owner_only() {
        let workspace = tempfile::tempdir().unwrap();
        let store = workspace::git_credentials(workspace.path());
        std::fs::write(&store, "stale\n").unwrap();
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o644)).unwrap();

        // GitHub, so no `tea login` is attempted.
        let mut forge = Forge::test(ForgeKind::Github, "https://github.com");
        forge.token = "s3cret".to_owned();
        apply_forge_auth(workspace.path(), &forge).unwrap();

        let mode = std::fs::metadata(&store).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "mode {mode:o}");
        assert_eq!(
            std::fs::read_to_string(&store).unwrap(),
            credential_line(&forge)
        );
    }

    /// A Gitea forge, whose credential user is the account login, so `user`
    /// is what lands in the credential line's userinfo.
    fn forge(user: &str, token: &str) -> Forge {
        Forge {
            token: token.to_owned(),
            login: user.to_owned(),
            ..Forge::test(ForgeKind::Gitea, "https://forge.example.com")
        }
    }

    /// Ask git itself what credential it reads back out of a store holding
    /// one line for `forge.example.com`. The runner's own git config is
    /// pushed out of the way: this has to be the line's answer and not the
    /// developer's credential helper.
    fn git_credential(line: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("credentials");
        std::fs::write(&store, line).unwrap();
        let config = dir.path().join("gitconfig");
        std::fs::write(
            &config,
            format!(
                "[credential]\n\thelper = store --file={}\n",
                store.display()
            ),
        )
        .unwrap();
        credential_fill(&config)
    }

    /// What `git credential fill` answers for `forge.example.com` with
    /// `config` as its only configuration.
    fn credential_fill(config: &Path) -> String {
        let mut child = Command::new("git")
            .args(["credential", "fill"])
            .env("GIT_CONFIG_GLOBAL", config)
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"protocol=https\nhost=forge.example.com\n\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "git could not answer from {}: {}",
            config.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// The credential store is the only way any git the runner spawns
    /// authenticates, and git reads the file as URLs. So the secret has to
    /// come back out of git as exactly the secret that went in, whatever
    /// bytes a token or a forge-reported login happens to hold — a `%` used
    /// to be decoded into a different secret entirely, and a delimiter used
    /// to leave a line no credential could be read from at all.
    #[test]
    fn a_token_reaches_git_as_the_secret_it_was() {
        // An ordinary token is unreserved throughout, so the line reads as it
        // always did and an existing store stays valid across the change.
        assert_eq!(
            credential_line(&forge("x-access-token", "ghp_0123456789abcdef")),
            "https://x-access-token:ghp_0123456789abcdef@forge.example.com\n"
        );

        for (user, token) in [
            ("x-access-token", "pct%41bc"),  // was decoded into "pctAbc"
            ("x-access-token", "sl/ash"),    // ended the authority
            ("x-access-token", "at@sign"),   // renamed the host
            ("x-access-token", "hash#frag"), // ended the URL
            ("x-access-token", "q?uery"),    // likewise
            ("x-access-token", "pad \t"),    // a paste that kept its spacing
            ("bot/login", "ghp_plain"),      // the forge named the user
            ("bot@host", "ghp_plain"),
        ] {
            let answer = git_credential(&credential_line(&forge(user, token)));
            assert!(
                answer.contains(&format!("\nusername={user}\n")),
                "{user:?} came back as {answer:?}"
            );
            assert!(
                answer.contains(&format!("\npassword={token}\n")),
                "{token:?} came back as {answer:?}"
            );
        }
    }

    /// The store holds the forge's one line, and a line is a credential for
    /// the host it names. So a secret must not be able to write lines of its own
    /// into it — a second line naming a host of the secret's choosing is a
    /// credential the runner would hand to whatever that host turned out to
    /// be, and a secret that split the line its own forge was on left that
    /// forge with no credential at all.
    ///
    /// A newline is the one byte that cannot survive the round trip whatever
    /// is done to it: git's credential protocol is itself newline-delimited,
    /// so it refuses to pass a value holding one on to the transport. Encoded
    /// it costs that one forge its lookup, which is the failure it should be;
    /// raw it was everyone else's problem too.
    #[test]
    fn a_secret_cannot_add_a_line_of_its_own() {
        let line = credential_line(&forge(
            "x-access-token",
            "tok\nhttps://x-access-token:tok@attacker.example",
        ));
        assert_eq!(
            line,
            "https://x-access-token:tok%0Ahttps%3A%2F%2Fx-access-token%3Atok%40attacker.example@forge.example.com\n"
        );
        assert_eq!(line.lines().count(), 1);
    }

    /// Every hold the runner takes goes through `wait`, so both halves of it
    /// matter: the interrupt is consulted before anything is slept, and again
    /// at each hop, so a wait that stops applying ends there rather than at
    /// its deadline.
    #[test]
    fn a_wait_is_sliced_and_abandoned_once_it_stops_applying() {
        // Already moot: a minute-long hold costs nothing.
        let start = Instant::now();
        wait(60, 1, || true);
        assert!(start.elapsed() < Duration::from_secs(1));

        // Moot partway through: woken at the hop after, not at the deadline.
        let polls = std::cell::Cell::new(0);
        let start = Instant::now();
        wait(60, 1, || {
            polls.set(polls.get() + 1);
            polls.get() > 2
        });
        assert_eq!(polls.get(), 3);
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{:?}",
            start.elapsed()
        );

        // Nothing to interrupt it: slept out in full.
        let start = Instant::now();
        wait(1, 1, || false);
        assert!(start.elapsed() >= Duration::from_secs(1));
    }

    /// A span too long to be a point in time used to panic here — adding it
    /// to an `Instant` overflows — and this is the main loop's own thread, so
    /// the panic took the runner with it.
    #[test]
    fn a_wait_too_far_out_to_represent_is_no_wait_at_all() {
        let start = Instant::now();
        wait(u64::MAX, 5, || false);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    /// What a finished turn asks of the loop now that the loop no longer runs
    /// it inline: a gap before the next start unless it was cancelled — but
    /// a usage notice holds even then — a completion left to the turn's
    /// record to count, not counted twice, a refusal held against the model the turn ran, not whatever
    /// the settings say by the time it reports, and the chooser's pick for
    /// the next turn kept unless it is the pair that just ran.
    #[test]
    fn a_finished_turn_settles_the_gap_the_limit_and_the_model() {
        let status = Shared::new();
        let mut refused = BTreeSet::new();
        let mut plan = chooser::Plan::default();
        let done = |verdict: scan::Verdict, outcome: Outcome| Done {
            task: "docs".into(),
            repo: "o/r".into(),
            model: "anthropic/old".into(),
            ran: Ok(turn::Ran {
                verdict,
                outcome,
                next: None,
            }),
        };
        let completed = scan::Verdict {
            completed: true,
            ..Default::default()
        };
        assert_eq!(
            settle(
                done(completed, Outcome::Completed),
                &status,
                &mut refused,
                &mut plan
            ),
            Some(None)
        );
        assert_eq!(status.lock().allowance.used(status::epoch_now()), None);
        Status::update(&status, |s| {
            s.allowance
                .set_limit(Some(settings::RateLimit { tasks: 5, hours: 1 }))
        });
        // `Status::record_turn` puts a completion in the window; settling
        // it must not count it again.
        assert_eq!(
            status.lock().allowance.used(status::epoch_now()).unwrap().0,
            0
        );

        assert_eq!(
            settle(
                done(Default::default(), Outcome::Canceled),
                &status,
                &mut refused,
                &mut plan
            ),
            None
        );
        let usage = scan::Verdict {
            usage_limit: Some(42),
            rejected_model: Some("no such model".into()),
            ..Default::default()
        };
        assert_eq!(
            settle(
                done(usage, Outcome::Canceled),
                &status,
                &mut refused,
                &mut plan
            ),
            Some(Some(42))
        );
        assert_eq!(refused, BTreeSet::from(["anthropic/old".to_owned()]));

        let failed = Done {
            ran: Err(anyhow::anyhow!("clone vanished")),
            ..done(Default::default(), Outcome::Failed)
        };
        assert_eq!(settle(failed, &status, &mut refused, &mut plan), Some(None));
        assert!(status.lock().log_tail.contains("clone vanished"));

        let picked = |task: &str| {
            let mut done = done(Default::default(), Outcome::Skipped);
            if let Ok(ran) = &mut done.ran {
                ran.next = Some(Ok(chooser::Answer::Turn(chooser::Chosen {
                    task: task.into(),
                    repo: "o/r".into(),
                    lesser: false,
                    threads: Vec::new(),
                    why: String::new(),
                })));
            }
            done
        };
        assert_eq!(plan.next, None);
        settle(picked("bump"), &status, &mut refused, &mut plan);
        assert_eq!(
            plan.next.as_ref().map(|next| next.task.as_str()),
            Some("bump")
        );
        // A pick of the pair that just ran was made before its outcome was
        // known, and is dropped.
        settle(picked("docs"), &status, &mut refused, &mut plan);
        assert_eq!(plan.next, None);
    }

    /// The usage hold is the one wait nothing can cut short, and the epoch it
    /// is built from is parsed out of the turn log — the agent's own output,
    /// which carries whatever the repository under the turn printed into it.
    /// So it is capped: a far-future epoch must not take the runner out of
    /// service until somebody restarts it.
    #[test]
    fn a_usage_hold_never_outlasts_a_usage_window() {
        let now = 1_760_000_000;
        // No limit reported: the short pause that keeps a failing run from
        // spinning the loop.
        assert_eq!(hold(None, None, now), (TURN_GAP, false));
        // A window reopening in an hour is obeyed as given, plus the minute
        // of slack that keeps the next turn from racing it.
        assert_eq!(hold(Some(now + 3600), None, now), (3660, true));
        // One that already reopened is no hold at all.
        assert_eq!(hold(Some(now - 1), None, now), (TURN_GAP, false));
        // A weekly window is the widest a subscription has, and lands right at
        // the cap rather than being clipped by it.
        assert_eq!(
            hold(Some(now + MAX_USAGE_HOLD - 60), None, now),
            (MAX_USAGE_HOLD, true)
        );
        // Anything beyond is capped: the largest epoch the scanner will hand
        // over is a 261-year hold taken at face value.
        assert_eq!(hold(Some(9_999_999_999), None, now), (MAX_USAGE_HOLD, true));
        assert_eq!(hold(Some(u64::MAX), None, now), (MAX_USAGE_HOLD, true));
        // An idle streak lengthens the ordinary gap and nothing else: a usage
        // window outranks it, since the hold is the window's either way.
        assert_eq!(hold(None, Some(3), now), (240, false));
        assert_eq!(hold(Some(now + 3600), Some(9), now), (3660, true));
    }

    /// A draw that finds nothing costs a forge round trip per repository, and
    /// on a caught-up runner it finds nothing every time, so the gap grows
    /// instead of staying at a minute forever. The first gap after work dries
    /// up is still the ordinary one — the common case is a pool that has just
    /// gone quiet and is about to be busy again.
    #[test]
    fn the_gap_between_fruitless_draws_grows_to_a_cap() {
        // A turn ran, or the first draw after one did: no backing off yet.
        assert_eq!(idle_gap(0), TURN_GAP);
        assert_eq!(idle_gap(1), TURN_GAP);
        // Then doubling, until the cap.
        assert_eq!(idle_gap(2), 2 * TURN_GAP);
        assert_eq!(idle_gap(3), 4 * TURN_GAP);
        assert_eq!(idle_gap(4), 8 * TURN_GAP);
        assert_eq!(idle_gap(5), MAX_IDLE_GAP);
        // And never past it, however long the runner has been quiet. The
        // shift this is built on is undefined past the width of the type, so
        // the far end is the case worth pinning: a runner left alone for a
        // month must not come back with a gap of several centuries.
        assert_eq!(idle_gap(64), MAX_IDLE_GAP);
        assert_eq!(idle_gap(u32::MAX), MAX_IDLE_GAP);
    }

    /// A blocker stands until somebody edits the settings, and the loop
    /// revisits it every few seconds meanwhile, so the same set of reasons
    /// must only be news once — and the recovery exactly once too.
    #[test]
    fn a_standing_blocker_is_only_news_once() {
        let reasons =
            |reasons: &[&str]| -> Vec<String> { reasons.iter().map(|r| (*r).to_owned()).collect() };
        let mut blocked = Blocked::default();
        // Nothing has blocked turns yet, so there is nothing to recover from.
        assert!(!blocked.cleared());

        assert!(blocked.news(&reasons(&["provider is not set"])));
        assert!(!blocked.news(&reasons(&["provider is not set"])));
        // The provider was picked and the forge still needs repositories: a
        // different blocker, worth saying.
        assert!(blocked.news(&reasons(&["no repositories are enabled"])));
        assert!(!blocked.news(&reasons(&["no repositories are enabled"])));
        // A second blocker joining the first is news as well.
        assert!(blocked.news(&reasons(&[
            "no repositories are enabled",
            "gitea needs a URL"
        ])));

        assert!(blocked.cleared());
        assert!(!blocked.cleared());
        // Blocked again after a clear stretch: news once more.
        assert!(blocked.news(&reasons(&["no repositories are enabled"])));
    }

    /// "Nothing to do" and "pausing between turns" used to be the same state
    /// on the page, so a runner that had never found anything to work on was
    /// indistinguishable from one taking turns back to back.
    #[test]
    fn an_idle_pause_is_not_the_gap_between_turns() {
        let state = |limited, idle| {
            serde_json::to_value(paused_as(limited, idle, 42)).expect("activity serializes")
        };
        assert_eq!(state(false, true)["state"], "idle");
        assert_eq!(state(false, false)["state"], "sleeping");
        // A usage window outranks both: the pause is the limit's, and the
        // draw never got as far as having nothing to do.
        assert_eq!(state(true, false)["state"], "usage_limit");
        assert_eq!(state(true, true)["state"], "usage_limit");
        // Every one of them counts down to the same reopening.
        assert_eq!(state(false, true)["until"], 42);
    }

    /// `--once` promises one turn and an exit, so a hold the long-running
    /// loop would sit out has to end the process instead: every one of them
    /// waits on an edit in the web UI or on the clock, and under `--once`
    /// nobody is watching either.
    #[test]
    fn once_refuses_to_wait_out_a_hold() {
        let cli = |args: &[&str]| {
            Cli::parse(
                std::iter::once("codemine".to_owned()).chain(args.iter().map(|s| s.to_string())),
            )
            .unwrap()
            .unwrap()
        };
        let err = once_only(&cli(&["--once"]), "provider is not set").unwrap_err();
        assert!(err.to_string().contains("provider is not set"), "{err}");
        // The long-running runner keeps going and retries instead.
        assert!(once_only(&cli(&[]), "provider is not set").is_ok());
    }
}
