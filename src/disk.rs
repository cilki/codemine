//! Clears what turns leave on the disk. Clones keep their build caches
//! between turns (`workspace::update` cleans only untracked files, not
//! ignored ones), a Rust clone's `target/` reaches gigabytes, and turns leave
//! builds and downloads of their own in opencode's temporary directories.
//! Left alone, they grow until the disk is full and every turn fails on it.
//!
//! A thread of its own ([`spawn`]) clears whatever has gone unused for
//! [`OLD`], and, when the workspace's filesystem has less than [`MIN_FREE`]
//! left, everything no running turn is using. It runs during turns too, since
//! that is when a build fills the disk; a turn keeps its directories out of
//! it with a [`Lease`]. Turns are never held for a full disk.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use tracing::{debug, info, warn};

use crate::config::{Forge, ForgeKind};
use crate::settings::SharedSettings;

const GIB: u64 = 1 << 30;

/// The free space, in bytes, below which age no longer matters. Fixed rather
/// than a setting: everything cleared can be rebuilt.
const MIN_FREE: u64 = 5 * GIB;

/// How long something goes unused before it is cleared whatever the free
/// space. `commands/sweep.md` tells the agents this figure.
const OLD: Duration = Duration::from_secs(3 * 24 * 60 * 60);

/// How often the monitor reads the free space. A build writes gigabytes in a
/// minute or two, and a reading is one system call.
const POLL: Duration = Duration::from_secs(15);

/// How often it looks for old files, which means walking the temporary
/// directories: about a minute for a million files.
const SWEEP: Duration = Duration::from_secs(60 * 60);

/// How long it waits after a pass that ended still short of [`MIN_FREE`]:
/// another one right away would find little more to clear.
const SHORT_POLL: Duration = Duration::from_secs(300);

/// What running turns are working in, which nothing is cleared from. Locked
/// while each item is looked at and cleared, so a turn that starts meanwhile
/// waits for that one item instead of having its clone cleared under it.
#[derive(Clone, Default)]
pub struct InUse(Arc<Mutex<Vec<Held>>>);

/// One running turn's directories, and when it took them.
struct Held {
    dirs: Vec<PathBuf>,
    since: SystemTime,
}

impl InUse {
    /// Keep `dirs`, and whatever changes in the temporary directories from
    /// now on, from being cleared until the lease is dropped.
    pub fn lease(&self, dirs: Vec<PathBuf>) -> Lease {
        crate::sync::lock(&self.0).push(Held {
            dirs: dirs.clone(),
            since: SystemTime::now(),
        });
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
        crate::sync::lock(&self.in_use.0).retain(|held| held.dirs != self.dirs);
    }
}

/// Start the monitor thread. It reads the settings fresh every time, so a
/// repository just disabled has its clone counted as dead.
pub fn spawn(workspace: PathBuf, store: SharedSettings, in_use: InUse) -> Result<()> {
    // Where opencode lets agents write without asking, and where the prompt
    // sends them when /tmp is mounted noexec.
    let temps = [
        std::env::temp_dir().join("opencode"),
        PathBuf::from("/var/tmp/opencode"),
    ];
    std::thread::Builder::new()
        .name("disk".into())
        .spawn(move || {
            let mut last: Option<Instant> = None;
            loop {
                let pass = due(free_bytes(&workspace), last.map(|at| at.elapsed()));
                let forge = store.snapshot().0.runtime_forge();
                if let (Some(pass), Some(forge)) = (pass, forge) {
                    let items = items(&workspace, &forge, &temps);
                    clear(pass, items, &workspace, &in_use, SystemTime::now());
                    last = Some(Instant::now());
                    if let Some(free) = free_bytes(&workspace)
                        && pass == Pass::Everything
                        && free < MIN_FREE
                    {
                        warn!(
                            "the workspace still has only {} free after clearing \
                             everything no running turn is using",
                            gib(free)
                        );
                        std::thread::sleep(SHORT_POLL);
                        continue;
                    }
                }
                std::thread::sleep(POLL);
            }
        })?;
    Ok(())
}

/// What a pass clears.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Pass {
    /// What has gone unused for [`OLD`].
    Old,
    /// Everything no running turn is using.
    Everything,
}

/// The pass to make now, if any, going by the `free` bytes and how long ago
/// the last pass was. A free space that can't be read isn't taken as low.
fn due(free: Option<u64>, since_last: Option<Duration>) -> Option<Pass> {
    if free.is_some_and(|free| free < MIN_FREE) {
        return Some(Pass::Everything);
    }
    since_last
        .is_none_or(|elapsed| elapsed >= SWEEP)
        .then_some(Pass::Old)
}

/// The size of the filesystem holding `path`, and the bytes an unprivileged
/// writer may still use on it — the root reserve left out, since the runner
/// can't use it either. None when the filesystem can't be asked, which the
/// monitor doesn't treat as full and the host panel shows as a dash.
pub fn space(path: &Path) -> Option<(u64, u64)> {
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
    let (block, blocks, free) = (
        stat.f_frsize as u64,
        stat.f_blocks as u64,
        stat.f_bavail as u64,
    );
    Some((blocks * block, free * block))
}

/// The free half of [`space`], which is all the monitor goes by.
fn free_bytes(path: &Path) -> Option<u64> {
    space(path).map(|(_, free)| free)
}

/// Something that can be cleared.
#[derive(Debug, Clone, PartialEq)]
enum Item {
    /// The clone of an enabled repository: only its ignored files go, its
    /// build caches, which the next turn there rebuilds.
    Caches(PathBuf),
    /// The clone of a repository no turn will be drawn on again, removed
    /// whole.
    DeadClone(PathBuf),
    /// A turn's leftover scratch directory, or a file or directory in a
    /// temporary directory, removed whole.
    Leftover(PathBuf),
}

impl Item {
    fn path(&self) -> &Path {
        match self {
            Item::Caches(path) | Item::DeadClone(path) | Item::Leftover(path) => path,
        }
    }

    /// Whether it was used after `when`.
    fn used_since(&self, when: SystemTime) -> bool {
        match self {
            // The index is rewritten by every checkout and reset, so it dates
            // the last turn that prepared the clone; the directory stands in
            // for a clone that has none.
            Item::Caches(dir) | Item::DeadClone(dir) => [&dir.join(".git/index"), dir]
                .into_iter()
                .find_map(|path| path.metadata().and_then(|meta| meta.modified()).ok())
                .is_some_and(|used| used > when),
            Item::Leftover(path) => changed_since(path, when),
        }
    }

    fn clear(&self, workspace: &Path) -> Result<()> {
        let path = match self {
            Item::Caches(dir) => return crate::workspace::clean_ignored(workspace, dir),
            Item::DeadClone(path) | Item::Leftover(path) => path,
        };
        // A turn may have left a filesystem mounted there, and removing what
        // is on it could reach the host's own files.
        let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
        if holds_mount(&mounts, path) {
            bail!(
                "not removing {}: something is mounted in it",
                path.display()
            );
        }
        match path.symlink_metadata()?.is_dir() {
            true => std::fs::remove_dir_all(path),
            false => std::fs::remove_file(path),
        }
        .with_context(|| format!("failed to remove {}", path.display()))
    }
}

/// Whether anything at or under `path` changed after `when`; true when that
/// can't be told. Goes by the change time, which unlike the modification time
/// isn't set back by unpacking an archive or copying with times preserved.
fn changed_since(path: &Path, when: SystemTime) -> bool {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(err) => return err.kind() != std::io::ErrorKind::NotFound,
    };
    let changed = SystemTime::UNIX_EPOCH
        + Duration::new(meta.ctime().max(0) as u64, meta.ctime_nsec() as u32);
    if changed > when {
        return true;
    }
    meta.is_dir()
        && std::fs::read_dir(path).map_or(true, |mut entries| {
            entries.any(|entry| entry.map_or(true, |entry| changed_since(&entry.path(), when)))
        })
}

/// Whether `mounts`, in the format of `/proc/self/mounts`, has a mount point
/// at or under `path`.
fn holds_mount(mounts: &str, path: &Path) -> bool {
    // The kernel writes these characters in octal.
    let path = path
        .to_string_lossy()
        .replace('\\', "\\134")
        .replace(' ', "\\040")
        .replace('\t', "\\011")
        .replace('\n', "\\012");
    mounts
        .lines()
        .filter_map(|line| line.split(' ').nth(1))
        .any(|mount| Path::new(mount).starts_with(&path))
}

/// Everything there is to clear: the clones in the workspace, leftover
/// `scratch` directories, and what is in the temporary directories `temps`.
fn items(workspace: &Path, forge: &Forge, temps: &[PathBuf]) -> Vec<Item> {
    let mut found = clones(workspace, forge);
    let scratch = subdirs(&workspace.join(crate::workspace::SCRATCH));
    found.extend(scratch.into_iter().map(Item::Leftover));
    // SAFETY: always succeeds and touches no memory.
    let user = unsafe { libc::geteuid() };
    for temp in temps {
        // Anyone can create a name in /tmp, so one that is a symlink or
        // another user's directory is not ours to empty.
        if !temp
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_dir() && meta.uid() == user)
        {
            continue;
        }
        // Resolved, to compare with the paths things are mounted at.
        let entries = temp.canonicalize().and_then(std::fs::read_dir);
        let entries = entries.into_iter().flatten().flatten();
        found.extend(entries.map(|entry| Item::Leftover(entry.path())));
    }
    found
}

/// Every clone in the workspace, whichever forge it was made for: a clone
/// left from a forge the runner has since been pointed away from is as dead
/// as one of a disabled repository.
fn clones(workspace: &Path, forge: &Forge) -> Vec<Item> {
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
                found.push(match enabled {
                    true => Item::Caches(dir),
                    false => Item::DeadClone(dir),
                });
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

/// Clear those of `items` that `pass` covers as of `now`, leaving out what is
/// `in_use`. One that fails is logged and the rest still cleared.
fn clear(pass: Pass, items: Vec<Item>, workspace: &Path, in_use: &InUse, now: SystemTime) {
    let before = free_bytes(workspace);
    for item in items {
        let held = crate::sync::lock(&in_use.0);
        if held.iter().any(|h| h.dirs.iter().any(|d| d == item.path())) {
            continue;
        }
        let unused_since = match pass {
            Pass::Old => now - OLD,
            // Nothing says which turn a temporary file belongs to, so what
            // changed since the longest-running one began is taken as in use.
            Pass::Everything => held.iter().map(|h| h.since).min().unwrap_or(now),
        };
        if item.used_since(unused_since) {
            continue;
        }
        match item.clear(workspace) {
            Ok(()) => debug!("cleared {item:?}"),
            Err(err) => warn!("failed to clear space: {err:#}"),
        }
    }
    if let (Some(before), Some(after)) = (before, free_bytes(workspace))
        && after > before
    {
        info!(
            "cleared {} of files turns left, {} now free",
            gib(after - before),
            gib(after)
        );
    }
}

/// A byte count as GiB with one decimal, for the log.
fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / GIB as f64)
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    fn forge() -> Forge {
        Forge {
            kind: ForgeKind::Gitea,
            token: String::new(),
            login: String::new(),
            email: String::new(),
            url: String::new(),
            repos: [
                ("me/on".to_owned(), Default::default()),
                ("me/busy".to_owned(), Default::default()),
            ]
            .into(),
        }
    }

    /// A workspace with two enabled clones, a disabled one and two scratch
    /// directories, and a temporary directory with a tree and a file.
    fn populated() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let (ws, temp) = (base.join("ws"), base.join("opencode"));
        for repo in ["on", "busy", "off"] {
            let dir = ws.join("gitea/me").join(repo);
            std::fs::create_dir_all(dir.join("target")).unwrap();
            std::fs::write(dir.join("target/built"), "x").unwrap();
            std::fs::write(dir.join(".gitignore"), "target/\n").unwrap();
            for args in [&["init", "-q"][..], &["add", "."]] {
                let git = Command::new("git").current_dir(&dir).args(args).status();
                assert!(git.unwrap().success());
            }
        }
        for dir in [ws.join("scratch/1"), ws.join("scratch/2"), temp.join("a/b")] {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("file"), "x").unwrap();
        }
        std::fs::write(temp.join("notes.txt"), "x").unwrap();
        // File times are only as fine as the kernel's tick.
        tick();
        (root, ws, temp)
    }

    fn tick() {
        std::thread::sleep(Duration::from_millis(30));
    }

    fn run(pass: Pass, ws: &Path, temp: &Path, in_use: &InUse, now: SystemTime) {
        let items = items(ws, &forge(), &[temp.to_owned()]);
        clear(pass, items, ws, in_use, now);
    }

    #[test]
    fn age_decides_until_space_is_low() {
        assert_eq!(due(Some(MIN_FREE), None), Some(Pass::Old));
        assert_eq!(due(Some(MIN_FREE), Some(SWEEP)), Some(Pass::Old));
        assert_eq!(due(Some(MIN_FREE), Some(POLL)), None);
        assert_eq!(due(Some(MIN_FREE - 1), Some(POLL)), Some(Pass::Everything));
        assert_eq!(due(None, Some(POLL)), None);
    }

    /// Old files go however much space is free, and newer ones stay.
    #[test]
    fn only_what_is_old_goes_while_there_is_space() {
        let (_root, ws, temp) = populated();
        let in_use = InUse::default();
        let now = SystemTime::now();
        run(Pass::Old, &ws, &temp, &in_use, now + OLD / 2);
        for kept in ["gitea/me/on/target", "gitea/me/off", "scratch/1"] {
            assert!(ws.join(kept).exists(), "{kept}");
        }
        assert!(temp.join("a/b/file").exists() && temp.join("notes.txt").exists());

        // One new file deep in a tree keeps the whole of it.
        tick();
        let cutoff = SystemTime::now();
        tick();
        std::fs::write(temp.join("a/b/new"), "x").unwrap();
        run(Pass::Old, &ws, &temp, &in_use, cutoff + OLD);
        for gone in ["gitea/me/on/target", "gitea/me/off", "scratch/1"] {
            assert!(!ws.join(gone).exists(), "{gone}");
        }
        assert!(ws.join("gitea/me/on/.gitignore").exists());
        assert!(temp.join("a/b/file").exists());
        assert!(!temp.join("notes.txt").exists());
    }

    /// Low on space, all of it goes but the running turn's own directories
    /// and what changed in the temporary ones since it began; the rest
    /// follows once the turn is over.
    #[test]
    fn a_running_turn_keeps_what_it_uses() {
        let (_root, ws, temp) = populated();
        let in_use = InUse::default();
        let busy = ws.join("gitea/me/busy");
        let lease = in_use.lease(vec![busy.clone(), ws.join("scratch/2")]);
        tick();
        std::fs::write(temp.join("turn.log"), "x").unwrap();
        tick();
        run(Pass::Everything, &ws, &temp, &in_use, SystemTime::now());
        for gone in ["gitea/me/on/target", "gitea/me/off", "scratch/1"] {
            assert!(!ws.join(gone).exists(), "{gone}");
        }
        assert!(!temp.join("a").exists() && !temp.join("notes.txt").exists());
        assert!(busy.join("target/built").exists());
        assert!(ws.join("scratch/2/file").exists());
        assert!(temp.join("turn.log").exists());

        drop(lease);
        run(Pass::Everything, &ws, &temp, &in_use, SystemTime::now());
        assert!(!busy.join("target").exists());
        assert!(!ws.join("scratch/2").exists());
        assert!(!temp.join("turn.log").exists());
        assert!(temp.exists(), "the directory itself stays");
    }

    /// A symlink where a temporary directory would be isn't followed, and
    /// neither is one inside it.
    #[test]
    fn symlinks_are_not_followed() {
        let (root, ws, temp) = populated();
        let outside = root.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("precious"), "x").unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        std::os::unix::fs::symlink(&outside, temp.join("inside")).unwrap();
        tick();
        let in_use = InUse::default();
        run(Pass::Everything, &ws, &link, &in_use, SystemTime::now());
        run(Pass::Everything, &ws, &temp, &in_use, SystemTime::now());
        assert!(outside.join("precious").exists());
        assert!(temp.join("inside").symlink_metadata().is_err());
    }

    #[test]
    fn a_mount_is_found_at_or_under_a_path() {
        let mounts =
            "/dev/sda1 / ext4 rw 0 0\n/dev/loop0 /tmp/opencode/my\\040vm/mnt ext4 rw 0 0\n";
        for (path, holds) in [
            ("/tmp/opencode/my vm", true),
            ("/tmp/opencode/my vm/mnt", true),
            ("/tmp/opencode/my", false),
            ("/tmp/opencode/my vm/mnt/deeper", false),
        ] {
            assert_eq!(holds_mount(mounts, Path::new(path)), holds, "{path}");
        }
    }

    #[test]
    fn free_space_is_read_from_the_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        assert!(space(dir.path()).is_some_and(|(total, free)| total >= free && free > 0));
        assert!(space(&dir.path().join("missing")).is_none());
    }

    /// Clones are found under every forge's directory; only the configured
    /// forge's enabled repositories count as in use.
    #[test]
    fn clones_of_other_forges_and_disabled_repos_are_dead() {
        let root = tempfile::tempdir().unwrap();
        let dir = |name: &str| root.path().join(name);
        for name in ["gitea/me/on", "gitea/me/off", "github/me/on"] {
            std::fs::create_dir_all(dir(name)).unwrap();
        }
        // A stray file where an owner would be is no clone.
        std::fs::write(dir("gitea/README"), "x").unwrap();
        let mut found = clones(root.path(), &forge());
        found.sort_by(|a, b| a.path().cmp(b.path()));
        assert_eq!(
            found,
            [
                Item::DeadClone(dir("gitea/me/off")),
                Item::Caches(dir("gitea/me/on")),
                Item::DeadClone(dir("github/me/on")),
            ]
        );
    }
}
