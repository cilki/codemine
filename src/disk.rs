//! The workspace's disk-space guard. Clones keep their build caches between
//! turns (`workspace::update` cleans only untracked files, not ignored ones),
//! and a Rust clone's `target/` reaches gigabytes after a few test or
//! benchmark turns, one per enabled repository. Left alone, the workspace
//! grows until the disk is full, and then every turn fails on it in its own
//! way — a build dying with "No space left on device", a log or a store that
//! can't be written — rather than the runner saying once what is wrong.
//!
//! So before each turn the main loop asks [`guard`]: below [`MIN_FREE_GIB`],
//! it reclaims what the runner's own clones hold, cheapest to rebuild
//! first, and holds turns with a [`Problem`] if that isn't enough. Nothing
//! runs in the clones meanwhile: turns are serial, and the guard runs between
//! them.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::Result;
use tracing::{debug, info, warn};

use crate::config::{Forge, ForgeKind};
use crate::settings::Problem;

const GIB: u64 = 1 << 30;

/// The free space, in GiB, the runner keeps on the workspace's filesystem.
/// Fixed rather than a setting: below it, clearing build caches is always
/// the right call, and above it nothing is touched.
pub const MIN_FREE_GIB: u64 = 5;

/// Bytes an unprivileged writer may still use on the filesystem holding
/// `path` — the root reserve left out, since the runner can't use it either.
/// None when the filesystem can't be asked, which the guard doesn't treat
/// as full.
pub fn free_bytes(path: &Path) -> Option<u64> {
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
pub struct Clone {
    pub dir: PathBuf,
    /// Whether a turn may still be drawn on it: its forge is the configured
    /// one and its repository is enabled there.
    pub enabled: bool,
    /// When a turn last prepared it, as near as the filesystem says.
    pub used: SystemTime,
}

/// One way of getting space back, in the order [`plan`] lists them.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// A whole directory nothing will be drawn on again: a clone of a
    /// repository no longer enabled, or a turn's leftover scratch clones.
    Remove(PathBuf),
    /// The ignored files of a clone still in use — its build caches — which
    /// the next turn there rebuilds.
    CleanIgnored(PathBuf),
}

/// What to reclaim, in order of how cheap it is to get back: the leftover
/// `scratch` directory and the clones no turn will be drawn on, which cost
/// nothing; then the build caches of the rest, least recently used first,
/// which cost a rebuild the next time a turn lands there.
pub fn plan(mut clones: Vec<Clone>, scratch: Option<PathBuf>) -> Vec<Step> {
    clones.sort_by_key(|clone| clone.used);
    let (enabled, disabled): (Vec<_>, Vec<_>) = clones.into_iter().partition(|c| c.enabled);
    scratch
        .into_iter()
        .chain(disabled.into_iter().map(|clone| clone.dir))
        .map(Step::Remove)
        .chain(
            enabled
                .into_iter()
                .map(|clone| Step::CleanIgnored(clone.dir)),
        )
        .collect()
}

/// Every clone in the workspace, whichever forge it was made for: a clone
/// left from a forge the runner has since been pointed away from is as dead
/// as one of a disabled repository.
pub fn clones(workspace: &Path, forge: &Forge) -> Vec<Clone> {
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
                // The index is rewritten by every checkout and reset, so it
                // dates the last turn that prepared the clone; the directory
                // stands in for a clone that has none.
                let used = [dir.join(".git/index"), dir.clone()]
                    .iter()
                    .find_map(|path| path.metadata().and_then(|m| m.modified()).ok())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                found.push(Clone { dir, enabled, used });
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

/// Keep at least `min_free_gib` GiB free on the workspace's filesystem
/// ([`MIN_FREE_GIB`] outside tests), or say why turns can't run. `free` reads
/// the free space and `run` carries out a step, both injected so the decision
/// can be tested without a full disk. Free space is re-read after every step,
/// and reclaiming stops as soon as it is back above the floor. An unreadable
/// reading lets turns run: the guard is there to explain a full disk, not to
/// hold turns on a guess.
pub fn guard(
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
        if available >= floor {
            return None;
        }
    }
    // No settings field fixes this, so the blocker is tied to none.
    Some(Problem::new(
        "",
        format!(
            "the workspace has {} free, below the {min_free_gib} GiB floor, even with \
             every clone's build caches cleared; free up space on its disk (tool caches \
             such as ~/.cargo or the nix store are not the runner's to clear)",
            gib(available)
        ),
    ))
}

/// Carry out one step against the real workspace.
pub fn reclaim(workspace: &Path, step: &Step) -> Result<()> {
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
    use std::time::Duration;

    use super::*;

    fn clone(name: &str, enabled: bool, used: u64) -> Clone {
        Clone {
            dir: PathBuf::from(name),
            enabled,
            used: SystemTime::UNIX_EPOCH + Duration::from_secs(used),
        }
    }

    /// Dead clones go before any build cache, and caches go least recently
    /// used first, so the clone the runner is busiest in keeps its cache
    /// longest.
    #[test]
    fn the_plan_goes_from_free_to_rebuild_least_recent_first() {
        let steps = plan(
            vec![
                clone("busy", true, 300),
                clone("gone-new", false, 400),
                clone("idle", true, 100),
                clone("gone-old", false, 50),
            ],
            Some(PathBuf::from("scratch")),
        );
        assert_eq!(
            steps,
            [
                Step::Remove("scratch".into()),
                Step::Remove("gone-old".into()),
                Step::Remove("gone-new".into()),
                Step::CleanIgnored("idle".into()),
                Step::CleanIgnored("busy".into()),
            ]
        );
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

    /// Reclaiming stops at the first step that gets back above the floor,
    /// so the caches it doesn't need to clear are kept.
    #[test]
    fn reclaiming_stops_once_above_the_floor() {
        let (problem, taken) = simulate(5, 3, 1);
        assert!(problem.is_none());
        assert_eq!(taken, steps()[..2]);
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
