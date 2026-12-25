//! The workspace's disk-space guard. Clones keep their build caches between
//! turns (`workspace::update` cleans only untracked files, not ignored ones),
//! and a Rust clone's `target/` reaches gigabytes after a few test or
//! benchmark turns, one per enabled repository. Left alone, the workspace
//! grows until the disk is full, and then every turn fails on it in its own
//! way — a build dying with "No space left on device", a log or a store that
//! can't be written — rather than the runner saying once what is wrong.
//!
//! So [`check`] keeps [`MIN_FREE_GIB`] free: below it, everything no running
//! turn is using goes. A thread of its own asks every [`POLL`], since it is
//! during a turn that a build fills the disk, and the main loop asks before
//! each turn, holding turns with a [`Problem`] if clearing wasn't enough. A
//! turn keeps its own directories out of it with a [`Lease`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use tracing::{debug, info, warn};

use crate::config::{Forge, ForgeKind};
use crate::settings::{Problem, SharedSettings};

const GIB: u64 = 1 << 30;

/// The free space, in GiB, the runner keeps on the workspace's filesystem.
/// Fixed rather than a setting: below it, clearing build caches is always
/// the right call, and above it nothing is touched.
const MIN_FREE_GIB: u64 = 5;

/// How often the monitor reads the free space. A build writes gigabytes in a
/// minute or two, and a reading is one system call.
const POLL: Duration = Duration::from_secs(15);

/// How long the monitor waits after a pass that ended still short: the idle
/// caches are gone by then, and another pass would only log so again.
const SHORT_POLL: Duration = Duration::from_secs(300);

/// The directories running turns are working in, which nothing is cleared
/// from. Locked for the whole of a [`check`], so a turn that starts during
/// one waits for it instead of having its clone cleared under it.
#[derive(Clone, Default)]
pub struct InUse(Arc<Mutex<Vec<PathBuf>>>);

impl InUse {
    /// Keep `dirs` from being cleared until the lease is dropped.
    pub fn lease(&self, dirs: Vec<PathBuf>) -> Lease {
        crate::sync::lock(&self.0).extend(dirs.iter().cloned());
        Lease {
            in_use: self.clone(),
            dirs,
        }
    }
}

/// A running turn's hold on its directories — see [`InUse::lease`].
pub struct Lease {
    in_use: InUse,
    dirs: Vec<PathBuf>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        crate::sync::lock(&self.in_use.0).retain(|dir| !self.dirs.contains(dir));
    }
}

/// Start the monitor thread. It reads the settings fresh every time, so a
/// repository just disabled has its clone counted as dead.
pub fn spawn(workspace: PathBuf, store: SharedSettings, in_use: InUse) -> Result<()> {
    std::thread::Builder::new()
        .name("disk".into())
        .spawn(move || {
            loop {
                let short = store
                    .snapshot()
                    .0
                    .runtime_forge()
                    .and_then(|forge| check(&workspace, &forge, &in_use));
                std::thread::sleep(match short {
                    Some(problem) => {
                        warn!("{}", problem.message);
                        SHORT_POLL
                    }
                    None => POLL,
                });
            }
        })?;
    Ok(())
}

/// Clear what no running turn is using if the workspace's filesystem is
/// below the floor, or say why turns can't run if that wasn't enough.
pub fn check(workspace: &Path, forge: &Forge, in_use: &InUse) -> Option<Problem> {
    let in_use = crate::sync::lock(&in_use.0);
    guard(
        MIN_FREE_GIB,
        || {
            plan(
                clones(workspace, forge),
                subdirs(&workspace.join(crate::workspace::SCRATCH)),
                &in_use,
            )
        },
        || free_bytes(workspace),
        |step| reclaim(workspace, step),
    )
}

/// Bytes an unprivileged writer may still use on the filesystem holding
/// `path` — the root reserve left out, since the runner can't use it either.
/// None when the filesystem can't be asked, which the guard doesn't treat
/// as full.
fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is NUL-terminated and `stat` is written in full by a
    // successful call, the only case in which it is read.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    let stat = unsafe { stat.assume_init() };
    #[allow(clippy::unnecessary_cast)] // the field widths differ by platform
    Some(stat.f_bavail as u64 * stat.f_frsize as u64)
}

/// A repository clone found under `<workspace>/<forge>/<owner>/<repo>`.
#[derive(Debug, Clone, PartialEq)]
struct Clone {
    dir: PathBuf,
    /// Whether a turn may still be drawn on it: its forge is the configured
    /// one and its repository is enabled there.
    enabled: bool,
}

/// One way of getting space back.
#[derive(Debug, Clone, PartialEq)]
enum Step {
    /// A whole directory nothing will be drawn on again: a clone of a
    /// repository no longer enabled, or a turn's leftover scratch clones.
    Remove(PathBuf),
    /// The ignored files of a clone still in use — its build caches — which
    /// the next turn there rebuilds.
    CleanIgnored(PathBuf),
}

/// What to reclaim: leftover `scratch` directories and the clones no turn
/// will be drawn on whole, and the build caches of the rest. Whatever is
/// `in_use` by a running turn is left out.
fn plan(clones: Vec<Clone>, scratch: Vec<PathBuf>, in_use: &[PathBuf]) -> Vec<Step> {
    let clones = clones.into_iter().map(|clone| match clone.enabled {
        true => Step::CleanIgnored(clone.dir),
        false => Step::Remove(clone.dir),
    });
    scratch
        .into_iter()
        .map(Step::Remove)
        .chain(clones)
        .filter(|(Step::Remove(dir) | Step::CleanIgnored(dir))| !in_use.contains(dir))
        .collect()
}

/// Every clone in the workspace, whichever forge it was made for: a clone
/// left from a forge the runner has since been pointed away from is as dead
/// as one of a disabled repository.
fn clones(workspace: &Path, forge: &Forge) -> Vec<Clone> {
    let mut found = Vec::new();
    for kind in ForgeKind::ALL {
        for owner in subdirs(&workspace.join(kind.name())) {
            for dir in subdirs(&owner) {
                let (Some(owner), Some(repo)) = (
                    owner.file_name().and_then(|n| n.to_str()),
                    dir.file_name().and_then(|n| n.to_str()),
                ) else {
                    continue;
                };
                let enabled =
                    kind == forge.kind && forge.repos.contains_key(&format!("{owner}/{repo}"));
                found.push(Clone { dir, enabled });
            }
        }
    }
    found
}

/// The directories directly under `dir`, not following symlinks; none when
/// it can't be read.
fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

/// Below `min_free_gib` GiB free on the workspace's filesystem
/// ([`MIN_FREE_GIB`] outside tests), take every step, and say why turns can't
/// run if it is still short. All of them rather than just enough to get back
/// above the floor: stopping there leaves the disk one build away from full.
/// `free` reads the free space and `run` carries out a step, both injected so
/// the decision can be tested without a full disk. An unreadable reading lets
/// turns run: the guard is there to explain a full disk, not to hold turns on
/// a guess.
fn guard(
    min_free_gib: u64,
    steps: impl FnOnce() -> Vec<Step>,
    mut free: impl FnMut() -> Option<u64>,
    mut run: impl FnMut(&Step) -> Result<()>,
) -> Option<Problem> {
    let floor = min_free_gib * GIB;
    let mut available = free()?;
    if available >= floor {
        return None;
    }
    warn!(
        "the workspace has {} free, below the {min_free_gib} GiB floor; reclaiming",
        gib(available)
    );
    for step in steps() {
        if let Err(err) = run(&step) {
            warn!("failed to reclaim space: {err:#}");
        }
        let now = free()?;
        let (what, dir) = match &step {
            Step::Remove(dir) => ("removed", dir),
            Step::CleanIgnored(dir) => ("cleaned the build caches of", dir),
        };
        let freed = now.saturating_sub(available);
        if freed > 0 {
            info!("{what} {}, freeing {}", dir.display(), gib(freed));
        } else {
            debug!("{what} {}, freeing nothing", dir.display());
        }
        available = now;
    }
    if available >= floor {
        return None;
    }
    // No settings field fixes this, so the blocker is tied to none.
    Some(Problem::new(
        "",
        format!(
            "the workspace has {} free, below the {min_free_gib} GiB floor, even with \
             every idle clone's build caches cleared; free up space on its disk (tool \
             caches such as ~/.cargo or the nix store, and what turns left in /tmp and \
             /var/tmp, are not cleared by the runner)",
            gib(available)
        ),
    ))
}

/// Carry out one step against the real workspace.
fn reclaim(workspace: &Path, step: &Step) -> Result<()> {
    match step {
        Step::Remove(dir) => std::fs::remove_dir_all(dir)
            .map_err(|err| anyhow::anyhow!("failed to remove {}: {err}", dir.display())),
        Step::CleanIgnored(dir) => crate::workspace::clean_ignored(workspace, dir),
    }
}

/// A byte count as GiB with one decimal, for the log and the blocker.
fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / GIB as f64)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// A running turn's clone and scratch directory are left alone, and are
    /// up for clearing again once its lease is gone.
    #[test]
    fn the_plan_leaves_out_what_a_running_turn_uses() {
        let planned = |in_use: &InUse| {
            let clone = |name: &str, enabled| Clone {
                dir: name.into(),
                enabled,
            };
            plan(
                vec![
                    clone("busy", true),
                    clone("idle", true),
                    clone("disabled", false),
                    clone("busy-disabled", false),
                ],
                vec!["scratch/1".into(), "scratch/2".into()],
                &crate::sync::lock(&in_use.0),
            )
        };
        let in_use = InUse::default();
        let lease = in_use.lease(vec!["busy".into(), "scratch/2".into()]);
        let other = in_use.lease(vec!["busy-disabled".into()]);
        let idle = [
            Step::Remove("scratch/1".into()),
            Step::CleanIgnored("idle".into()),
            Step::Remove("disabled".into()),
        ];
        assert_eq!(planned(&in_use), idle);
        drop(lease);
        assert_eq!(
            planned(&in_use),
            [
                Step::Remove("scratch/1".into()),
                Step::Remove("scratch/2".into()),
                Step::CleanIgnored("busy".into()),
                Step::CleanIgnored("idle".into()),
                Step::Remove("disabled".into()),
            ]
        );
        drop(other);
        assert_eq!(planned(&in_use).len(), 6);
    }

    fn steps() -> Vec<Step> {
        vec![
            Step::Remove("a".into()),
            Step::CleanIgnored("b".into()),
            Step::CleanIgnored("c".into()),
        ]
    }

    /// Runs the guard against free-space readings that grow by `gain` GiB per
    /// step taken, starting at `start` GiB; returns what it decided and the
    /// steps it took.
    fn simulate(floor: u64, start: u64, gain: u64) -> (Option<Problem>, Vec<Step>) {
        let taken = RefCell::new(Vec::new());
        let problem = guard(
            floor,
            steps,
            || Some((start + gain * taken.borrow().len() as u64) * GIB),
            |step| {
                taken.borrow_mut().push(step.clone());
                Ok(())
            },
        );
        (problem, taken.into_inner())
    }

    #[test]
    fn enough_space_touches_nothing() {
        let (problem, taken) = simulate(5, 5, 1);
        assert!(problem.is_none());
        assert!(taken.is_empty());
    }

    /// Every step is taken even once the floor is cleared, so the disk isn't
    /// left just above it.
    #[test]
    fn reclaiming_takes_every_step() {
        let (problem, taken) = simulate(5, 4, 1);
        assert!(problem.is_none());
        assert_eq!(taken, steps());
    }

    /// With every step taken and still short, turns are held, with a
    /// blocker no settings field can fix.
    #[test]
    fn still_short_after_every_step_holds_turns() {
        let (problem, taken) = simulate(10, 1, 1);
        assert_eq!(taken, steps());
        let problem = problem.expect("still under the floor");
        assert_eq!(problem.field, "");
        assert!(
            problem.message.contains("4.0 GiB free"),
            "{}",
            problem.message
        );
        assert!(
            problem.message.contains("10 GiB floor"),
            "{}",
            problem.message
        );
    }

    /// A step that fails is logged and the next one tried.
    #[test]
    fn a_failed_step_does_not_stop_the_rest() {
        let taken = RefCell::new(0);
        let problem = guard(
            5,
            steps,
            || Some(if *taken.borrow() >= 3 { 6 * GIB } else { GIB }),
            |_| {
                *taken.borrow_mut() += 1;
                anyhow::bail!("busy")
            },
        );
        assert!(problem.is_none());
        assert_eq!(*taken.borrow(), 3);
    }

    #[test]
    fn an_unreadable_disk_never_holds_turns() {
        let never = |_: &Step| -> Result<()> { panic!("nothing to reclaim") };
        assert!(guard(MIN_FREE_GIB, steps, || None, never).is_none());
    }

    #[test]
    fn free_space_is_read_from_the_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        assert!(free_bytes(dir.path()).is_some_and(|free| free > 0));
        assert!(free_bytes(&dir.path().join("missing")).is_none());
    }

    /// Clones are found under every forge's directory; only the configured
    /// forge's enabled repositories count as in use.
    #[test]
    fn clones_of_other_forges_and_disabled_repos_are_dead() {
        let root = tempfile::tempdir().unwrap();
        for dir in ["gitea/me/on", "gitea/me/off", "github/me/on"] {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        // A stray file where an owner would be is no clone.
        std::fs::write(root.path().join("gitea/README"), "x").unwrap();
        let forge = Forge {
            kind: ForgeKind::Gitea,
            token: String::new(),
            login: String::new(),
            email: String::new(),
            url: String::new(),
            repos: [("me/on".to_owned(), Default::default())].into(),
        };
        let mut found: Vec<_> = clones(root.path(), &forge)
            .into_iter()
            .map(|c| {
                let rel = c.dir.strip_prefix(root.path()).unwrap().to_owned();
                (rel.display().to_string(), c.enabled)
            })
            .collect();
        found.sort();
        assert_eq!(
            found,
            [
                ("gitea/me/off".to_owned(), false),
                ("gitea/me/on".to_owned(), true),
                ("github/me/on".to_owned(), false),
            ]
        );
    }
}
