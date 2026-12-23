//! The workspace: one clone per repository, kept up to date and indexed with
//! codegraph across turns instead of recloned each time, and cleared on every
//! restart.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::warn;
use wait_timeout::ChildExt;

use crate::config::{Forge, ForgeKind};

const GIT_TIMEOUT: Duration = Duration::from_secs(600);
/// The first clone of a big repository is slow: nixpkgs outlasted
/// [`GIT_TIMEOUT`] still at `Cloning into ...`. Even a partial clone carries
/// every commit and tree, which the forge has to count before it sends any.
const CLONE_TIMEOUT: Duration = Duration::from_secs(1800);
/// What a clone leaves on the forge until something asks for it: every
/// file's content except at the commits checked out. The history (commits
/// and trees) is all still there, so `log`, `merge-base` and branch work are
/// unaffected; an old blob — `log -p`, `blame`, checking out an old commit —
/// is fetched from `origin` the first time it is read.
const CLONE_FILTER: &str = "blob:none";
const CODEGRAPH_SYNC_TIMEOUT: Duration = Duration::from_secs(600);
/// The first index of a big repository is slow.
const CODEGRAPH_INIT_TIMEOUT: Duration = Duration::from_secs(1800);
/// How long a sync that found the index locked waits before trying again,
/// and for how long it keeps trying. Whatever holds the lock is a sync of
/// its own (codegraph's daemon, bringing the index forward over the checkout
/// the runner just made), which on anything but a first index is seconds.
const CODEGRAPH_LOCK_RETRY: Duration = Duration::from_secs(5);
const CODEGRAPH_LOCK_WAIT: Duration = Duration::from_secs(60);
/// The most tracked files a clone is indexed at. Past this the index costs
/// more than it saves: nixpkgs (54,000 files) took nine minutes to index on
/// every restart, for a graph of package expressions no turn asked about.
const CODEGRAPH_MAX_FILES: usize = 20_000;

/// Where a repository lives in the workspace; `repo` is `<owner>/<repo>`.
pub fn repo_dir(root: &Path, forge_slug: &str, repo: &str) -> PathBuf {
    root.join(forge_slug).join(repo)
}

/// Where turn `id` clones the repositories other than its own that its
/// change reaches into. One directory per turn rather than the other
/// repository's [`repo_dir`]: that clone is reset by the next turn drawn on
/// it, and is not this turn's to leave a branch checked out in. Made when the
/// turn starts and removed when it ends; what a killed runner leaves behind
/// goes at the next startup, with the clones.
pub fn scratch_dir(root: &Path, id: u64) -> PathBuf {
    root.join(SCRATCH).join(id.to_string())
}

/// The directory of the workspace the [`scratch_dir`]s live in.
pub const SCRATCH: &str = "scratch";

/// The most a notes file keeps once its turn is over. Every later turn of
/// the task on the repository reads the whole file, so a runaway one would
/// tax them all; 8 KiB is several times the 60 lines the prompt asks for.
pub const NOTES_CAP: usize = 8 * 1024;

/// Where the agent keeps notes for the next turn of `task` on `repo`. Under
/// `notes/` rather than in the clone, so they outlive the restarts that clear
/// the clones (`clear_clones` only takes the forge directories), and per task
/// for what only that task's next turn needs: what it covered and left open.
/// What holds for every task on the repository, or on the runner, goes in
/// the shared [`repo_notes_path`] and [`runner_notes_path`] instead.
pub fn notes_path(root: &Path, forge_slug: &str, repo: &str, task: &str) -> PathBuf {
    notes_dir(root)
        .join(forge_slug)
        .join(repo)
        .join(format!("{task}.md"))
}

/// The directory of the workspace every notes file is under: the per-task
/// [`notes_path`]s, and the [`repo_notes_path`] and [`runner_notes_path`]
/// every task shares.
pub fn notes_dir(root: &Path) -> PathBuf {
    root.join(NOTES)
}

/// Where the notes every task on `repo` shares are kept: how to build and
/// test it, its standing warnings, its conventions — what each task would
/// otherwise work out for itself. Next to the tasks' own files, under a name
/// no task's can have: a slug never starts with a dot (`validate_slug`).
/// The sweep prompt spells this path out from the notes directory, the forge
/// and the repository rather than being handed it.
pub fn repo_notes_path(root: &Path, forge_slug: &str, repo: &str) -> PathBuf {
    notes_dir(root).join(forge_slug).join(repo).join(REPO_NOTES)
}

/// The file name of a [`repo_notes_path`].
const REPO_NOTES: &str = ".repository.md";

/// Where the notes every turn reads, whatever its task and repository, are
/// kept: what is true of the runner itself — the tools on the PATH and off
/// it, the commands `rtk` or the forge CLI mangle. Outside the forge
/// directories, so no repository's path can reach it.
pub fn runner_notes_path(root: &Path) -> PathBuf {
    notes_dir(root).join(RUNNER_NOTES)
}

/// The file name of the [`runner_notes_path`].
const RUNNER_NOTES: &str = "environment.md";

/// The directory of the workspace every [`notes_path`] is under.
const NOTES: &str = "notes";

/// Remove every notes file in the workspace, for every task on every
/// repository, and say how many there were: each task's next turn then
/// starts as its first did. The directories stay, so a turn that is running
/// meanwhile still has where to write the notes it leaves.
pub fn clear_notes(root: &Path) -> Result<usize> {
    fn clear(dir: &Path) -> Result<usize> {
        let failed = || format!("failed to clear {}", dir.display());
        let mut cleared = 0;
        for entry in std::fs::read_dir(dir).with_context(failed)? {
            let path = entry.with_context(failed)?.path();
            // Not followed: a symlink left here is removed, not what it
            // points at.
            if path.symlink_metadata().with_context(failed)?.is_dir() {
                cleared += clear(&path)?;
            } else {
                std::fs::remove_file(&path)
                    .with_context(|| format!("failed to remove {}", path.display()))?;
                cleared += 1;
            }
        }
        Ok(cleared)
    }
    let notes = notes_dir(root);
    match notes.symlink_metadata() {
        Ok(meta) if meta.is_dir() => clear(&notes),
        Ok(_) => bail!("{} is not a directory", notes.display()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(err).with_context(|| format!("failed to read {}", notes.display())),
    }
}

/// Make the directory a notes file goes in, owner-only like the turn logs:
/// notes are written by the agent and can quote a private repository. The
/// file itself is left to the agent, so its absence tells a turn it is the
/// first.
pub fn prepare_notes(path: &Path) -> Result<()> {
    match path.parent() {
        Some(dir) => private_dir(dir),
        None => Ok(()),
    }
}

/// Hold a notes file to `cap` bytes once the agent is done with it: what
/// fits is kept up to the last whole line, followed by a line saying the
/// rest was cut, so the next turn knows to write less. Anything there that
/// isn't a plain file (a symlink, a directory) is removed instead — it would
/// have the runner read, or cut, something that isn't the agent's notes.
pub fn cap_notes(path: &Path, cap: usize) -> Result<()> {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("failed to stat {}", path.display())),
    };
    if !meta.is_file() {
        warn!("{} is not a plain file; removing it", path.display());
        let removed = match meta.is_dir() {
            true => std::fs::remove_dir_all(path),
            false => std::fs::remove_file(path),
        };
        return removed.with_context(|| format!("failed to remove {}", path.display()));
    }
    if meta.len() <= cap as u64 {
        return Ok(());
    }
    let text = std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    let marker = format!("[cut by codemine at {cap} bytes: keep these notes shorter]\n");
    let budget = cap.saturating_sub(marker.len()).min(text.len());
    // Up to and including the last newline that fits; a first line longer
    // than the budget leaves only the marker.
    let keep = text[..budget]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |at| at + 1);
    let mut capped = text[..keep].to_vec();
    capped.extend_from_slice(marker.as_bytes());
    std::fs::write(path, capped).with_context(|| format!("failed to write {}", path.display()))
}

/// Where the credential helper keeps forge logins. It lives in the workspace
/// rather than at the helper's default `~/.git-credentials`, because the home
/// directory isn't necessarily writable.
pub fn git_credentials(workspace: &Path) -> PathBuf {
    workspace.join("git-credentials")
}

/// A `git` the runner runs itself, in `cwd`, with the clone's own `.git`
/// metadata disarmed.
///
/// The assigned clone is the agent's to write, so by the time the next turn
/// comes to update it, everything under its `.git` is whatever the last turn
/// left behind. git treats a repository's hooks and local config as code,
/// which makes a plain `git` of the runner's own in that directory the
/// shortest way for the agent to run something as the runner, outside any
/// turn:
///
/// * `.git/hooks/post-checkout` runs on the `checkout` below, and
///   `.git/hooks/reference-transaction` on every ref the `fetch` moves.
/// * `core.fsmonitor` is a command git runs for any operation that reads the
///   index — `checkout`, `reset`, and `clean` all do.
/// * a `credential.helper` is handed the credentials git just used, so one
///   planted here collects the forge token on the next authenticated fetch.
///   The empty value resets the accumulated list (dropping the planted one
///   wherever it was configured); the runner's own helper is re-added after
///   it, so authentication still works.
///
/// `-c` outranks every config file, including the repository's, which is what
/// makes pinning these here enough. Only the runner's own commands are
/// affected: the agent's git still sees the clone it configured.
///
/// Pinning stops at the keys that can be named in advance, which is why the
/// clone's local config is also rebuilt from scratch before any of this runs
/// — see [`reset_local_config`].
fn git_in(workspace: &Path, cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(cwd);
    for setting in [
        "core.hooksPath=/dev/null".to_owned(),
        "core.fsmonitor=false".to_owned(),
        "credential.helper=".to_owned(),
        format!(
            "credential.helper=store --file={}",
            git_credentials(workspace).display()
        ),
    ] {
        command.args(["-c", &setting]);
    }
    command
}

/// Atomically replace `path` with `contents`, owner-only: every file the
/// runner writes that holds a secret or that git reads as code goes through
/// here — the settings, the draw ledger, the opencode config, the credential
/// store, and a clone's rebuilt `.git/config`. The temp file is created next
/// to the target so the rename can't cross filesystems, and it carries
/// `tempfile`'s owner-only mode whatever the file it replaces had — which is
/// what keeps the forge tokens and the proxy key out of reach of other local
/// users. Replaced whole, a crash mid-write leaves the old file, never half
/// of the new one.
pub fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("{} has no parent directory", path.display()))?;
    private_dir(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("failed to write under {}", parent.display()))?;
    file.write_all(contents)?;
    file.persist(path)
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

/// A JSON store the runner can rebuild from scratch (the turn ledger, the
/// deliveries), held behind a lock and written back whole. Losing one costs only what it remembered, so a
/// file that is missing, unreadable or malformed is logged and read as the
/// default rather than failing startup, and a failed write is logged rather
/// than propagated.
#[derive(Default)]
pub struct JsonStore<T> {
    /// Where the value is written back; nowhere for a store made from
    /// nothing, which lives in memory only.
    path: Option<PathBuf>,
    value: Mutex<T>,
}

impl<T: serde::de::DeserializeOwned + serde::Serialize + Default> JsonStore<T> {
    pub fn load(path: PathBuf) -> JsonStore<T> {
        let value = read_json(&path);
        JsonStore {
            path: Some(path),
            value: Mutex::new(value),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        crate::sync::lock(&self.value)
    }

    /// Write back `value`, the guard [`lock`](Self::lock) handed out.
    pub fn save(&self, value: &T) {
        if let Some(path) = &self.path
            && let Err(err) = write_json(path, value)
        {
            warn!("failed to save {}: {err:#}", path.display());
        }
    }
}

/// Read what [`write_json`] wrote, for a file the runner can rebuild from
/// scratch: one that is missing reads as the default, and one that can't be
/// read or parsed is logged and read as the default too.
pub fn read_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|err| {
            warn!("ignoring {}: {err}", path.display());
            T::default()
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => T::default(),
        Err(err) => {
            warn!("failed to read {}: {err}", path.display());
            T::default()
        }
    }
}

/// Atomically write `value` as pretty JSON, owner-only; see [`write_private`].
pub fn write_json(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    let mut json = serde_json::to_vec_pretty(value)?;
    json.push(b'\n');
    write_private(path, &json)
}

/// Create a directory of the workspace, owner-only, narrowing an existing one
/// to the same.
///
/// The files the runner writes itself are already owner-only (`config.json`,
/// `git-credentials`, `ledger.json`), but most of what the workspace holds is
/// written by something else: `git clone` lays down the repository trees,
/// opencode writes the turn logs through an inherited descriptor, and in the
/// container image CLIProxyAPI keeps its subscription login under the same
/// root. None of those are ours to chmod one by one, and `create_dir_all`
/// leaves the directories above them at 0777 & ~umask — 0755 on a default
/// umask — so every local user can walk in and read the lot. Taking the
/// traversal bit off the directory covers everything beneath it at once.
///
/// Existing directories are narrowed too, not just newly created ones: a
/// workspace made before this was enforced keeps the mode it was made with,
/// and that is exactly the deployment with something worth reading in it.
pub fn private_dir(path: &Path) -> Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("failed to create {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("failed to restrict {}", path.display()))
}

/// Where the runner's hold on a workspace is taken. Kept in the root beside
/// the settings, and never removed: an advisory lock lives on the open
/// descriptor, not on the file existing.
fn lock_path(workspace: &Path) -> PathBuf {
    workspace.join("lock")
}

/// Claim the workspace for this process, failing when another runner already
/// holds it.
///
/// One runner per workspace is not a nicety. Starting up throws away every
/// clone and every turn log in the workspace — see [`clear_clones`] — which on
/// a workspace that is already in use deletes the directory the other
/// runner's turn is working in and the history its web UI is still serving,
/// and does it before the second process has found out it can't run (its web
/// UI port is taken, its settings don't parse) and given up. So the claim is
/// staked before anything is thrown away.
///
/// The hold is an advisory `flock`, which the kernel releases however the
/// process ends: a crash leaves nothing to clean up, unlike a pidfile. The
/// returned handle *is* the hold — dropping it releases the workspace, so the
/// caller keeps it for the life of the process.
pub fn hold(workspace: &Path) -> Result<File> {
    let path = lock_path(workspace);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        // Owner-only like the rest of the workspace, since this is the one
        // file here that is created rather than inherited from the directory.
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    // SAFETY: flock only takes a lock on the descriptor it is handed, which
    // `file` owns and keeps open for as long as the returned handle lives.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock {
            bail!(
                "another codemine is already holding {}; one runner per \
                 workspace, because starting one clears the repository clones \
                 and turn logs the running one is using",
                workspace.display()
            );
        }
        return Err(err).with_context(|| format!("failed to lock {}", path.display()));
    }
    Ok(file)
}

/// Make the repository's clone at `dir` (its [`repo_dir`]) exist, current,
/// and indexed. A broken clone is thrown away and recloned; codegraph is
/// best-effort and never fails the turn, so what comes back is whether the
/// clone has a current index for the agent to explore.
pub fn prepare(
    workspace: &Path,
    forge: &Forge,
    repo: &str,
    dir: &Path,
    log: &File,
) -> Result<bool> {
    let url = clone_url(forge, repo);
    if dir.join(".git").exists() {
        if let Err(err) = update(workspace, &url, dir, log) {
            warn!("update of {} failed ({err:#}); recloning", dir.display());
            reclone(workspace, &url, dir, log)?;
        }
    } else {
        reclone(workspace, &url, dir, log)?;
    }
    Ok(codegraph(workspace, dir, log))
}

/// Where a repository is cloned from. The runner builds it from the forge's
/// own URL and the (validated) repository path every time rather than reading
/// it back out of the clone, which is also what lets the clone's `origin`
/// be rebuilt from nothing — see [`reset_local_config`].
fn clone_url(forge: &Forge, repo: &str) -> String {
    format!("{}/{repo}", forge.url)
}

/// Clone into `dir`, first clearing any half-created or broken leftovers.
///
/// The clone is a partial one (see [`CLONE_FILTER`]): a repository the size
/// of nixpkgs is mostly old file contents no turn reads, and a full clone of
/// it outlasted the timeout. A forge that doesn't serve filters says so and
/// sends a full clone instead, so this costs nothing there.
fn reclone(workspace: &Path, url: &str, dir: &Path, log: &File) -> Result<()> {
    if dir.exists() {
        std::fs::remove_dir_all(dir)
            .with_context(|| format!("failed to remove {}", dir.display()))?;
    }
    let parent = dir.parent().expect("repo dirs have parents");
    private_dir(parent)?;
    run_logged(
        git_in(workspace, parent)
            .args(["clone", &format!("--filter={CLONE_FILTER}"), url])
            .arg(dir),
        CLONE_TIMEOUT,
        log,
    )
}

/// Bring an existing clone back to a current default branch, whatever state
/// the previous turn left it in. Ignored files (build caches) survive until
/// the next restart, which clears every clone — see [`clear_clones`] — or
/// until the disk runs low, when [`clean_ignored`] clears them.
fn update(workspace: &Path, url: &str, dir: &Path, log: &File) -> Result<()> {
    // Before any git that would act on it: the config is the agent's to
    // write and git reads it as code.
    reset_local_config(workspace, dir, url)?;
    // A turn killed mid-operation can leave the index locked; nothing else
    // touches the repository between turns, so the lock is always stale.
    let lock = dir.join(".git/index.lock");
    if lock.exists() {
        std::fs::remove_file(&lock)?;
    }
    let git = |args: &[&str]| run_logged(git_in(workspace, dir).args(args), GIT_TIMEOUT, log);
    // Every branch, spelled out rather than left to the clone's configured
    // refspec, so the agent sees all of them at their latest and a clone
    // made narrow can't quietly limit what a turn can reach.
    git(&[
        "fetch",
        "origin",
        "--prune",
        "+refs/heads/*:refs/remotes/origin/*",
    ])?;
    // Track upstream default-branch changes. The branch is asked of the
    // remote and written with `symbolic-ref` rather than with
    // `remote set-head --auto`: that command runs the clone's
    // `reference-transaction` hook whatever `core.hooksPath` says (git
    // 2.47), and a hook the agent left in the clone is exactly what the
    // override is there to keep out of the runner's own git. `ls-remote`
    // writes nothing locally, and `symbolic-ref` honors the override.
    let symref = git_stdout(workspace, dir, &["ls-remote", "--symref", "origin", "HEAD"])?;
    let branch = symref
        .lines()
        .find_map(|line| line.strip_prefix("ref: refs/heads/"))
        .and_then(|rest| rest.split('\t').next())
        .filter(|branch| !branch.is_empty())
        .with_context(|| format!("origin reports no symbolic HEAD: {}", symref.trim()))?;
    git(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        &format!("refs/remotes/origin/{branch}"),
    ])?;
    git(&["checkout", "--force", branch])?;
    git(&["reset", "--hard", &format!("origin/{branch}")])?;
    git(&["clean", "-fd", "-e", ".codegraph"])?;
    // Submodules, for the repositories that have them. The clone is made
    // without them, so until this ran a submodule was an empty directory the
    // agent found out about one failed build later and filled in by hand.
    // Not worth a reclone either: the turn's own branch is already correct,
    // and a submodule the forge can't serve is a warning in the log rather
    // than a dead turn. `.gitmodules` is the repository's, but git takes
    // only a URL and a path from it — an `update = !command` is honored from
    // the local config alone, which `reset_local_config` has just rebuilt.
    if let Err(err) = git(&["submodule", "update", "--init", "--recursive"]) {
        warn!("failed to update submodules in {}: {err:#}", dir.display());
    }
    // The branch the turn starts on is current now; the rest are brought
    // forward separately. A failure there is not worth a reclone — the
    // turn's own branch is already correct.
    if let Err(err) = fast_forward_branches(workspace, dir, branch, log) {
        warn!("failed to refresh branches in {}: {err:#}", dir.display());
    }
    Ok(())
}

/// The local config keys the runner carries over when it rebuilds the
/// clone's own: the ones that say how the repository is stored on disk, which
/// the runner cannot invent — a sha256 or reftable clone is unreadable
/// without them. `extensions.worktreeConfig` is deliberately not among them:
/// it is what makes git read a second config file, `.git/config.worktree`,
/// which this rebuild does not cover.
const KEPT_CONFIG: [&str; 8] = [
    "core.repositoryformatversion",
    "core.filemode",
    "core.symlinks",
    "core.ignorecase",
    "core.precomposeunicode",
    "extensions.objectformat",
    "extensions.compatobjectformat",
    "extensions.refstorage",
];

/// Whether a key survives the rebuild. `branch.<name>.remote` and `.merge`
/// join the list above because they are the agent's, not the runner's: a
/// `git push -u` during one turn is what makes the plain `git pull` and
/// `git push` of the next one work, and the subsequent branch name is the
/// only part of a config key that may itself contain dots.
fn kept_config(name: &str) -> bool {
    KEPT_CONFIG.contains(&name)
        || (name.starts_with("branch.") && (name.ends_with(".remote") || name.ends_with(".merge")))
}

/// Rebuild the clone's local config from what the runner itself knows,
/// keeping only [`KEPT_CONFIG`] of what was there.
///
/// `git_in` pins the three config keys that [`git_in`]'s own doc comment
/// names, and that is as far as naming keys can go: git runs a
/// `filter.<anything>.smudge` on every path the `checkout` writes and a
/// `filter.<anything>.clean` on every path it stats, and the driver's name is
/// the agent's to choose, so there is no `-c` that pre-empts it. `include.path`
/// closes the question — one directive pulls in a whole file of keys, so any
/// list of keys to override is a list the clone can add to. Confirmed to run
/// as the runner on git 2.54 during `update` alone: `filter.*.smudge` and
/// `filter.*.clean` (with `.git/info/attributes` assigning the driver, which
/// needs no commit), `core.sshCommand` against an `origin` pointed at an
/// `ssh://` URL, and `remote.origin.uploadpack` against the local one.
///
/// So the file is replaced rather than overridden. What the runner needs of
/// it, it writes: this clone is not bare, it keeps reflogs, and its one
/// remote is the forge URL the repository was cloned from — which is also
/// what stops the clone from redirecting the runner's own fetch — and the
/// one it fetches missing objects from, the clone being a partial one (see
/// [`reclone`]). Everything
/// else is dropped, `include.path` included, which is what makes the
/// rebuilt file the whole of what git will read.
fn reset_local_config(workspace: &Path, dir: &Path, url: &str) -> Result<()> {
    // `--list` reads the file and resolves its includes but runs nothing,
    // and it is scoped to this one config, so the global config the runner
    // installed is untouched by any of this.
    let listing = git_stdout(workspace, dir, &["config", "--local", "--list", "-z"])?;
    let kept: Vec<(String, String)> = listing
        .split('\0')
        .filter(|record| !record.is_empty())
        .map(|record| match record.split_once('\n') {
            Some((name, value)) => (name.to_owned(), value.to_owned()),
            // A variable written with no value at all is git's spelling of
            // true, and `--list` prints it with no newline to match.
            None => (record.to_owned(), "true".to_owned()),
        })
        .filter(|(name, _)| kept_config(name))
        .collect();
    // Replaced whole, so a crash mid-rebuild can't leave a clone describing
    // itself as something it isn't.
    write_private(&dir.join(".git/config"), config_text(url, &kept).as_bytes())
}

/// The rebuilt config as git config text: the runner's own keys plus the
/// carried-over ones, grouped under one header per section.
///
/// The promisor keys are what `git clone --filter` wrote, and they are the
/// runner's to restate rather than the clone's to keep: dropped, the clone
/// would be missing objects with no remote it may fetch them from, and every
/// later read of an old blob — the runner's `checkout` included — would fail.
/// Written unconditionally, since every clone is made with the filter; on one
/// the forge sent whole they are harmless.
fn config_text(url: &str, kept: &[(String, String)]) -> String {
    let own = [
        ("core.bare", "false"),
        ("core.logallrefupdates", "true"),
        ("remote.origin.url", url),
        ("remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"),
        ("remote.origin.promisor", "true"),
        ("remote.origin.partialclonefilter", CLONE_FILTER),
    ];
    let mut sections: BTreeMap<String, String> = BTreeMap::new();
    let entries = own
        .into_iter()
        .chain(kept.iter().map(|(name, value)| (&**name, &**value)));
    for (name, value) in entries {
        let Some((header, key)) = split_config_name(name) else {
            continue;
        };
        sections
            .entry(header)
            .or_default()
            .push_str(&format!("\t{key} = \"{}\"\n", quote(value)));
    }
    sections
        .into_iter()
        .map(|(header, body)| format!("{header}\n{body}"))
        .collect()
}

/// A `git config --list` name split into the section header it belongs under
/// and the variable name itself: `core.filemode` is `[core]` and `filemode`,
/// and `branch.my.topic.merge` is `[branch "my.topic"]` and `merge`, since a
/// subsection is the only part that may contain dots.
fn split_config_name(name: &str) -> Option<(String, &str)> {
    let (first, last) = (name.find('.')?, name.rfind('.')?);
    let (section, key) = (&name[..first], &name[last + 1..]);
    let header = match first == last {
        true => format!("[{section}]"),
        false => format!("[{section} \"{}\"]", quote(&name[first + 1..last])),
    };
    Some((header, key))
}

/// Escape a value, or a subsection name, for the inside of the double quotes
/// git's own parser reads it back out of. Unquoted, a `;` or a `#` would
/// start a comment and swallow the rest of the line; quoted, only the quote
/// itself, the escape character, and the line ending need spelling out.
fn quote(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\t', "\\t")
}

/// Force every other local branch onto its origin counterpart, so a branch
/// left behind by an earlier turn can't hide work pushed since. Branches
/// with no counterpart — never pushed, or merged and deleted upstream — are
/// left alone rather than silently thrown away.
///
/// Branch names are the agent's, so none of them is spelled out to git as a
/// bare word. `refs/heads` sits inside the assigned clone — the agent's to
/// write — and git reads a ref written
/// straight into it whatever it is called, including names no `git branch`
/// would create: `git update-ref refs/heads/-x HEAD` makes a branch called
/// `-x`. Passed positionally that name was an option rather than a branch
/// (`git branch --force -x origin/-x` is `error: unknown switch 'x'`), and
/// because `-` sorts ahead of the characters a branch normally starts with,
/// the planted ref came first and the failure ended the pass before a single
/// real branch had been brought forward — which is the one thing this
/// function exists to prevent. `update-ref` takes two fully qualified refs
/// and no positional name, so there is nothing for a name to be read as.
///
/// A whole refname is also the only unambiguous spelling of one.
/// `%(refname:short)` abbreviates only as far as it can without colliding,
/// so a branch sharing its name with a tag comes back as `heads/<name>` —
/// which, handed back as a branch name, names a different branch.
///
/// A branch that still fails costs only itself: the remaining ones are what
/// the refresh is for, and one of them is the branch the next turn works
/// from.
fn fast_forward_branches(workspace: &Path, dir: &Path, current: &str, log: &File) -> Result<()> {
    let names = |namespace: &str| -> Result<BTreeSet<String>> {
        let prefix = format!("{namespace}/");
        let listing = git_stdout(
            workspace,
            dir,
            &["for-each-ref", "--format=%(refname)", namespace],
        )?;
        Ok(listing
            .lines()
            .filter_map(|refname| refname.strip_prefix(prefix.as_str()))
            .map(str::to_owned)
            .collect())
    };
    // `refs/remotes/origin/HEAD` is the symref naming the default branch,
    // not a branch of its own; the short spelling hid it (it abbreviates to
    // `origin`, which carries no branch name to strip).
    let mut remote = names("refs/remotes/origin")?;
    remote.remove("HEAD");
    for local in names("refs/heads")? {
        if local == current || !remote.contains(&local) {
            continue;
        }
        let moved = run_logged(
            git_in(workspace, dir).args([
                "update-ref",
                &format!("refs/heads/{local}"),
                &format!("refs/remotes/origin/{local}"),
            ]),
            GIT_TIMEOUT,
            log,
        );
        if let Err(err) = moved {
            warn!("failed to refresh {local} in {}: {err:#}", dir.display());
        }
    }
    Ok(())
}

/// Throw away every repository clone, so each process starts from fresh
/// ones. Between turns a clone is brought forward by [`update`]; across
/// restarts it is not kept at all, which is what bounds the build outputs,
/// stale local branches, and clones of since-disabled repositories that
/// would otherwise pile up in it. Only the forge directories go, and with
/// them the [`scratch_dir`]s, which hold clones too — a turn's own, that a
/// runner killed mid-turn never got to remove. The rest of the workspace
/// root is settings and state the runner keeps on purpose.
pub fn clear_clones(workspace: &Path) -> Result<()> {
    for dir in ForgeKind::ALL
        .map(ForgeKind::name)
        .into_iter()
        .chain([SCRATCH])
    {
        let path = workspace.join(dir);
        // Not followed through a symlink: one is removed like a file.
        let removed = match path.symlink_metadata() {
            Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&path),
            Ok(_) => std::fs::remove_file(&path),
            Err(_) => continue,
        };
        removed.with_context(|| format!("failed to remove {}", path.display()))?;
    }
    Ok(())
}

/// Delete the ignored files of the clone at `dir` — its build caches, which
/// the next turn there rebuilds — for the disk-space guard (`crate::disk`).
/// The codegraph index is kept whether or not the repository ignores it: it
/// is no build output, and rebuilding it is the slowest part of a first turn.
/// Tracked files and untracked ones that aren't ignored are left alone. Run
/// through [`git_in`] like every git the runner aims at a clone.
pub fn clean_ignored(workspace: &Path, dir: &Path) -> Result<()> {
    git_stdout(
        workspace,
        dir,
        &["clean", "-fdX", "-e", "!.codegraph/", "-e", "!.codegraph/**"],
    )
    .map(drop)
}

/// Stdout of a git command that is run for its answer rather than its
/// effect; anything but a clean exit is an error, carrying what git said
/// about it — `reset_local_config` and `update` both fail the turn through
/// here, and a bare exit status leaves nothing to go on.
fn git_stdout(workspace: &Path, dir: &Path, args: &[&str]) -> Result<String> {
    let stdout = crate::child::output(git_in(workspace, dir).args(args))
        .with_context(|| format!("git {}", args.join(" ")))?;
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

/// Whether the codegraph CLI is on the PATH, checked once at first use;
/// without it the runner skips indexing entirely and the agent explores the
/// tree normally.
pub fn codegraph_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        // Its own output is of no interest, and `child::output` captures
        // both streams rather than letting a version banner land on the
        // runner's stderr.
        let available = crate::child::output(Command::new("codegraph").arg("--version")).is_ok();
        if !available {
            warn!("codegraph is not installed; running without indexes");
        }
        available
    })
}

/// The index itself, inside codegraph's directory: the SQLite database and
/// the sidecars that belong to it. This — not the directory around it — is
/// what decides whether there is an index to sync, and what has to go before
/// one can be rebuilt.
///
/// The directory is no answer to either question. `codegraph init` writes a
/// `.gitignore` there listing the data files, which projects are meant to
/// commit, so a fresh clone of any repository that did has `.codegraph/`
/// with no index in it; and the rest of what lands there is the daemon's
/// (its socket, pid and log), which no more makes an index than the
/// `.gitignore` does.
const INDEX_PREFIX: &str = "codegraph.db";

/// Whether `dir` holds an index for `codegraph sync` to bring forward.
fn codegraph_indexed(dir: &Path) -> bool {
    dir.join(".codegraph").join(INDEX_PREFIX).exists()
}

/// Throw away the index so `codegraph init` rebuilds it: with the database
/// in place init reports the repository already initialized and does
/// nothing, so a corrupt index would otherwise survive every attempt to
/// replace it.
///
/// Only the index goes. The directory holding it used to be removed whole,
/// which took the `.gitignore` codegraph puts there with it — a tracked file
/// in the repositories that commit it, deleted out of the very clone the
/// agent is about to be told is checked out clean.
fn remove_codegraph_index(dir: &Path) -> Result<()> {
    let dir = dir.join(".codegraph");
    let entries =
        std::fs::read_dir(&dir).with_context(|| format!("failed to read {}", dir.display()))?;
    for entry in entries {
        let path = entry
            .with_context(|| format!("failed to read {}", dir.display()))?
            .path();
        let index = path
            .file_name()
            .is_some_and(|name| name.as_encoded_bytes().starts_with(INDEX_PREFIX.as_bytes()));
        if index {
            std::fs::remove_file(&path)
                .with_context(|| format!("failed to remove {}", path.display()))?;
        }
    }
    Ok(())
}

/// Keep the repository's codegraph index current so the agent can explore it
/// through the `codegraph_explore` tool instead of reading files, and say
/// whether it is. On failure the turn still runs; the agent falls back to
/// normal exploration, and isn't told to prefer an index that isn't there.
///
/// A clone past [`CODEGRAPH_MAX_FILES`] is not indexed at all.
fn codegraph(workspace: &Path, dir: &Path, log: &File) -> bool {
    if !codegraph_available() {
        return false;
    }
    match git_stdout(workspace, dir, &["ls-files", "-z"]) {
        Ok(files) => {
            let files = files.matches('\0').count();
            if files > CODEGRAPH_MAX_FILES {
                let skipped = format!(
                    "codemine: not indexing {files} tracked files with codegraph \
                     (over {CODEGRAPH_MAX_FILES})\n"
                );
                // The turn log is where a reader looks for why a turn had no
                // index; failing to say so there is not worth more than this.
                let mut out = log;
                if let Err(err) = out
                    .seek(SeekFrom::End(0))
                    .and_then(|_| out.write_all(skipped.as_bytes()))
                {
                    warn!("failed to write to the turn log: {err}");
                }
                return false;
            }
        }
        // Not knowing the size is no reason to go without an index.
        Err(err) => warn!("failed to count the files in {}: {err:#}", dir.display()),
    }
    bring_index_forward(
        dir,
        |args| {
            let timeout = match args {
                ["sync"] => CODEGRAPH_SYNC_TIMEOUT,
                _ => CODEGRAPH_INIT_TIMEOUT,
            };
            let from = log.metadata().map_or(0, |meta| meta.len());
            run_logged(
                Command::new("codegraph").args(args).current_dir(dir),
                timeout,
                log,
            )
            .map_err(|err| IndexFailure {
                locked: lock_contended(&written_since(log, from)),
                err,
            })
        },
        std::thread::sleep,
    )
}

/// A codegraph command that failed, and whether it said the index was
/// locked by another process — which is a reason to wait, where anything
/// else is a reason to rebuild.
struct IndexFailure {
    err: anyhow::Error,
    locked: bool,
}

/// `codegraph sync` the index in `dir`, or `codegraph init` one where there
/// is none, through `run`. Whether the clone ends up with a current index.
///
/// A sync that fails usually means a corrupt or outdated index, which is
/// rebuilt from scratch. One that fails on the index's lock means nothing of
/// the kind: something else is writing the index this moment. Reading that
/// as corruption deleted a healthy index out from under whatever held the
/// lock, and the `init` that followed failed on the same lock, leaving the
/// repository with a partial index for the rest of the process. So a locked
/// sync is retried for [`CODEGRAPH_LOCK_WAIT`] instead, and if the lock
/// outlasts that the index is left alone and the turn runs without it.
fn bring_index_forward(
    dir: &Path,
    mut run: impl FnMut(&[&str]) -> Result<(), IndexFailure>,
    wait: impl Fn(Duration),
) -> bool {
    if codegraph_indexed(dir) {
        let mut waited = Duration::ZERO;
        loop {
            match run(&["sync"]) {
                Ok(()) => return true,
                Err(failure) if failure.locked && waited < CODEGRAPH_LOCK_WAIT => {
                    wait(CODEGRAPH_LOCK_RETRY);
                    waited += CODEGRAPH_LOCK_RETRY;
                }
                Err(failure) if failure.locked => {
                    warn!(
                        "the codegraph index in {} is still locked after {}s ({:#}); \
                         running the turn unindexed",
                        dir.display(),
                        waited.as_secs(),
                        failure.err
                    );
                    return false;
                }
                Err(failure) => {
                    warn!("codegraph sync failed ({:#}); reindexing", failure.err);
                    if let Err(err) = remove_codegraph_index(dir) {
                        warn!("failed to remove stale index: {err:#}");
                        return false;
                    }
                    break;
                }
            }
        }
    }
    match run(&["init", "--yes"]) {
        Ok(()) => true,
        Err(failure) => {
            warn!(
                "codegraph init failed ({:#}); running the turn unindexed",
                failure.err
            );
            false
        }
    }
}

/// Whether what a failed codegraph command printed blames the index's lock:
/// "Sync could not acquire the file lock", "database is locked by another
/// process". Its exit status says only that it failed.
fn lock_contended(said: &str) -> bool {
    said.to_ascii_lowercase().contains("lock")
}

/// What was appended to the turn log past `from`, lossily decoded and capped
/// at what an error message could run to. Read at an offset of its own, so
/// the handle's position — which the children writing to the log share — is
/// left where it was.
fn written_since(log: &File, from: u64) -> String {
    let len = log.metadata().map_or(from, |meta| meta.len());
    let mut said = vec![0; len.saturating_sub(from).min(64 * 1024) as usize];
    match log.read_exact_at(&mut said, from) {
        Ok(()) => String::from_utf8_lossy(&said).into_owned(),
        Err(_) => String::new(),
    }
}

/// Take down a whole process group — a timed-out or cancelled child with
/// everything it started, or what an agent that exited on its own left
/// running: a dev server, a watcher, a test daemon. Signalling only the
/// leader would orphan its grandchildren, and a leader that dies on the
/// SIGTERM says nothing about the rest, so this goes by the group id alone
/// until the whole group is gone: SIGTERM with a grace period, then SIGKILL.
/// The SIGCONT alongside the SIGTERM lets a stopped tree wake up and die
/// gracefully instead of eating the SIGKILL. A clean group (the usual
/// case after an exit) costs one probe. Returns whether anything was left to
/// stop.
///
/// The probe reaps the group's zombies first, since a zombie still answers
/// it: the leader, if it hasn't been waited on yet, and where the runner is
/// PID 1 (the container image `exec`s it) the orphans reparented to it too.
/// Reaping by group leaves the exit status of any other child the runner is
/// waiting on alone.
pub fn kill_group(pgid: i32) -> bool {
    if pgid <= 0 {
        return false;
    }
    let alive = || {
        while unsafe { libc::waitpid(-pgid, std::ptr::null_mut(), libc::WNOHANG) } > 0 {}
        unsafe { libc::kill(-pgid, 0) == 0 }
    };
    if !alive() {
        return false;
    }
    let gone_within = |grace: Duration| {
        let deadline = Instant::now() + grace;
        while alive() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        true
    };
    unsafe {
        libc::kill(-pgid, libc::SIGTERM);
        libc::kill(-pgid, libc::SIGCONT);
    }
    if !gone_within(Duration::from_secs(10)) {
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
        gone_within(Duration::from_secs(1));
    }
    true
}

/// Run a command with its output appended to the turn log, killing its whole
/// process group if it outlives `timeout`.
fn run_logged(command: &mut Command, timeout: Duration, log: &File) -> Result<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log.try_clone()?))
        .spawn()
        .with_context(|| format!("failed to spawn {program}"))?;
    match child.wait_timeout(timeout)? {
        Some(status) if status.success() => Ok(()),
        Some(status) => bail!("{program} exited with {status}"),
        None => {
            kill_group(child.id() as i32);
            bail!("{program} timed out after {}s", timeout.as_secs());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn mode_of(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// A workspace directory is owner-only however it came to exist: the
    /// clones, the turn logs, and the proxy's login underneath it are only as
    /// private as the directories above them.
    #[test]
    fn workspace_directories_are_owner_only() {
        let root = tempfile::tempdir().unwrap();

        // Created from nothing, intermediate levels included.
        let nested = root.path().join("gitea/owner");
        private_dir(&nested).unwrap();
        assert_eq!(mode_of(&nested), 0o700);
        assert_eq!(mode_of(&root.path().join("gitea")), 0o700);

        // And an existing world-readable one, as a workspace from before this
        // was enforced would be.
        let old = root.path().join("logs");
        std::fs::create_dir(&old).unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o755)).unwrap();
        private_dir(&old).unwrap();
        assert_eq!(mode_of(&old), 0o700);
    }

    /// A workspace in use is refused to a second runner, which is what keeps
    /// the startup clear-out from deleting the clone a running turn sits in
    /// and the turn logs a running web UI is still serving. `flock` is held
    /// per open descriptor, so a second `hold` from this very process is as
    /// much a second runner as another process would be.
    #[test]
    fn a_workspace_in_use_is_refused_to_a_second_runner() {
        let root = tempfile::tempdir().unwrap();
        let held = hold(root.path()).unwrap();
        let err = hold(root.path()).unwrap_err();
        assert!(
            err.to_string()
                .contains("another codemine is already holding"),
            "{err}"
        );
        // The lock file carries no secret, but it is created rather than
        // inherited from the workspace, so it answers for its own mode.
        assert_eq!(mode_of(&lock_path(root.path())), 0o600);

        // Released with the handle — which for the runner means when the
        // process ends, however it ends — so the next start is let in, lock
        // file and all still there from last time.
        drop(held);
        let again = hold(root.path()).unwrap();
        assert!(hold(root.path()).is_err());
        drop(again);
    }

    /// What counts as an index to sync, and what a rebuild is allowed to
    /// delete. `codegraph init` writes a `.gitignore` under `.codegraph`
    /// naming the data files, and projects commit it, so the directory on its
    /// own says nothing: a fresh clone of such a repository has it with no
    /// index inside. Reading the directory as the answer sent the first turn
    /// on every one of them through a `codegraph sync` that could only fail,
    /// and the "reindex" that followed removed the directory whole — taking a
    /// tracked file out of the clone the agent is then told is checked out
    /// clean.
    #[test]
    fn an_index_is_the_database_and_only_that_is_rebuilt() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("clone");
        let codegraph = dir.join(".codegraph");
        std::fs::create_dir_all(&codegraph).unwrap();
        // A fresh clone of a repository that committed codegraph's ignore
        // file: the directory is there, an index is not.
        std::fs::write(codegraph.join(".gitignore"), "codegraph.db*\n").unwrap();
        assert!(!codegraph_indexed(&dir));

        // Indexed once codegraph has written its database. The daemon's own
        // scratch files are no index either.
        std::fs::write(codegraph.join("daemon.log"), "listening").unwrap();
        assert!(!codegraph_indexed(&dir));
        std::fs::write(codegraph.join("codegraph.db"), "index").unwrap();
        std::fs::write(codegraph.join("codegraph.db-wal"), "pending").unwrap();
        assert!(codegraph_indexed(&dir));

        // A rebuild takes the database and its sidecars — `codegraph init`
        // reports the repository already initialized while they are there —
        // and nothing else.
        remove_codegraph_index(&dir).unwrap();
        assert!(!codegraph_indexed(&dir));
        assert!(!codegraph.join("codegraph.db-wal").exists());
        assert!(codegraph.join(".gitignore").exists());
        assert!(codegraph.join("daemon.log").exists());
    }

    /// A sync that found the index locked says nothing about the index: it
    /// is retried until whatever holds the lock is done, and an index that
    /// stays locked is left where it is rather than rebuilt. Only a sync
    /// that failed some other way has the index thrown away and made again.
    #[test]
    fn a_locked_index_is_waited_for_and_never_rebuilt() {
        let failure = |locked| IndexFailure {
            err: anyhow::anyhow!("codegraph exited with exit status: 1"),
            locked,
        };
        let indexed = || {
            let root = tempfile::tempdir().unwrap();
            let codegraph = root.path().join(".codegraph");
            std::fs::create_dir_all(&codegraph).unwrap();
            std::fs::write(codegraph.join("codegraph.db"), "index").unwrap();
            root
        };
        // What was run, and how long was waited between, for one sequence of
        // answers to the commands.
        let run = |root: &Path, mut answers: Vec<Result<(), IndexFailure>>| {
            let ran = std::cell::RefCell::new(Vec::new());
            let waited = std::cell::Cell::new(Duration::ZERO);
            answers.reverse();
            let current = bring_index_forward(
                root,
                |args| {
                    ran.borrow_mut().push(args.join(" "));
                    answers.pop().expect("an unexpected command")
                },
                |pause| waited.set(waited.get() + pause),
            );
            (current, ran.into_inner(), waited.get())
        };

        // Locked once, then free: one retry, and the index is current.
        let root = indexed();
        let (current, ran, waited) = run(root.path(), vec![Err(failure(true)), Ok(())]);
        assert!(current);
        assert_eq!(ran, ["sync", "sync"]);
        assert_eq!(waited, CODEGRAPH_LOCK_RETRY);
        assert!(codegraph_indexed(root.path()));

        // Locked for good: given up on after the wait, index untouched and
        // no init attempted against it.
        let root = indexed();
        let tries = (CODEGRAPH_LOCK_WAIT.as_secs() / CODEGRAPH_LOCK_RETRY.as_secs()) as usize + 1;
        let answers = (0..tries).map(|_| Err(failure(true))).collect();
        let (current, ran, waited) = run(root.path(), answers);
        assert!(!current);
        assert_eq!(ran, vec!["sync"; tries]);
        assert_eq!(waited, CODEGRAPH_LOCK_WAIT);
        assert!(codegraph_indexed(root.path()));

        // Failed some other way: rebuilt from scratch.
        let root = indexed();
        let (current, ran, waited) = run(root.path(), vec![Err(failure(false)), Ok(())]);
        assert!(current);
        assert_eq!(ran, ["sync", "init --yes"]);
        assert_eq!(waited, Duration::ZERO);
        assert!(!codegraph_indexed(root.path()));

        // No index yet: made, and a failure to make one is an unindexed turn.
        let root = tempfile::tempdir().unwrap();
        let (current, ran, _) = run(root.path(), vec![Ok(())]);
        assert!(current);
        assert_eq!(ran, ["init --yes"]);
        let (current, _, _) = run(root.path(), vec![Err(failure(false))]);
        assert!(!current);
    }

    /// The lock is recognized by what codegraph printed about it, read back
    /// from where the command started writing in the turn log.
    #[test]
    fn a_failed_sync_is_read_back_from_the_turn_log() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("1.log");
        let mut log = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        log.write_all(b"HEAD is now at d4504ad unlock the door\n")
            .unwrap();
        let from = log.metadata().unwrap().len();
        assert_eq!(written_since(&log, from), "");
        log.write_all(
            "\u{2717} Failed to sync: Sync could not acquire the file lock; retry when the \
             index is available. CodeGraph database is locked by another process (PID 46609).\n"
                .as_bytes(),
        )
        .unwrap();
        let said = written_since(&log, from);
        assert!(said.starts_with('\u{2717}'), "{said}");
        assert!(lock_contended(&said));
        // Reading it back moved nothing: the next write still lands at the end.
        log.write_all(b"after").unwrap();
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .ends_with("(PID 46609).\nafter")
        );

        assert!(!lock_contended(
            "Failed to sync: database disk image is malformed"
        ));
        assert!(!lock_contended(""));
    }

    /// Clearing the notes takes every task's file on every repository and
    /// leaves the directories, so a running turn can still write its own;
    /// nothing else in the workspace is touched.
    #[test]
    fn clearing_the_notes_takes_the_files_and_leaves_the_directories() {
        let root = tempfile::tempdir().unwrap();
        let ws = root.path();
        assert_eq!(clear_notes(ws).unwrap(), 0);

        let mut notes: Vec<PathBuf> = [
            ("owner/a", "simplify"),
            ("owner/a", "docs"),
            ("owner/b", "docs"),
        ]
        .iter()
        .map(|(repo, task)| notes_path(ws, "gitea", repo, task))
        .collect();
        // The shared files go with them.
        notes.push(repo_notes_path(ws, "gitea", "owner/a"));
        notes.push(runner_notes_path(ws));
        for path in &notes {
            prepare_notes(path).unwrap();
            std::fs::write(path, "leads\n").unwrap();
        }
        let ledger = ws.join("ledger.json");
        std::fs::write(&ledger, "{}").unwrap();
        // A symlink planted among them goes; what it points at stays.
        std::os::unix::fs::symlink(&ledger, ws.join("notes/gitea/owner/a/link.md")).unwrap();

        assert_eq!(clear_notes(ws).unwrap(), 6);
        for path in &notes {
            assert!(!path.exists(), "{}", path.display());
            assert!(path.parent().unwrap().is_dir());
        }
        assert!(ledger.exists());
        assert_eq!(clear_notes(ws).unwrap(), 0);
    }

    /// What the disk-space guard clears out of a clone: its ignored build
    /// output, and nothing else — not tracked files, not untracked ones the
    /// agent may still want, and not the codegraph index, whether the
    /// repository ignores `.codegraph/` whole or only its database.
    #[test]
    fn cleaning_a_clone_takes_only_its_ignored_files() {
        for ignore in ["target/\n.codegraph/\n", "target/\n"] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("clone");
            std::fs::create_dir_all(dir.join("target/debug")).unwrap();
            std::fs::create_dir_all(dir.join(".codegraph")).unwrap();
            git(&dir, &["init", "-q"]);
            std::fs::write(dir.join(".gitignore"), ignore).unwrap();
            std::fs::write(dir.join(".codegraph/.gitignore"), "codegraph.db*\n").unwrap();
            std::fs::write(dir.join("tracked"), "kept").unwrap();
            git(&dir, &["add", ".gitignore", "tracked"]);
            git(&dir, &["commit", "-q", "-m", "init"]);
            std::fs::write(dir.join("target/debug/huge"), "build output").unwrap();
            std::fs::write(dir.join(".codegraph/codegraph.db"), "index").unwrap();
            std::fs::write(dir.join("untracked"), "agent's").unwrap();

            clean_ignored(root.path(), &dir).unwrap();
            assert!(!dir.join("target").exists(), "{ignore:?}");
            assert!(dir.join(".codegraph/codegraph.db").exists(), "{ignore:?}");
            assert!(dir.join("tracked").exists());
            assert!(dir.join("untracked").exists());
        }
    }

    /// git with a fixed identity, so the test doesn't depend on whatever
    /// the machine has configured.
    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("git must be on PATH to run this test");
        assert!(status.success(), "git {args:?} failed");
    }

    fn commit(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), name).unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-m", name]);
    }

    /// `rev-parse` neither authenticates nor reads the index, so the
    /// workspace root it would take the credential helper from is irrelevant
    /// here and the clone stands in for it.
    fn head_of(dir: &Path, branch: &str) -> String {
        git_stdout(dir, dir, &["rev-parse", branch])
            .unwrap()
            .trim()
            .to_owned()
    }

    /// The `url` `update` is given for a local origin: the runner builds it
    /// from the forge's URL and never reads it back out of the clone, so a
    /// test has to supply it the same way.
    fn url_of(origin: &Path) -> String {
        origin.display().to_string()
    }

    /// An origin with one commit on `main` plus a clone of it, which is the
    /// state `update` is asked to bring forward.
    fn origin_and_clone(root: &Path) -> (PathBuf, PathBuf) {
        let origin = root.join("origin");
        std::fs::create_dir(&origin).unwrap();
        git(&origin, &["init", "-b", "main"]);
        commit(&origin, "first");
        let clone = root.join("clone");
        git(
            root,
            &[
                "clone",
                &origin.display().to_string(),
                &clone.display().to_string(),
            ],
        );
        (origin, clone)
    }

    /// A big repository is cloned without its history's file contents, and
    /// stays a working partial clone through the config rebuild: the
    /// promisor keys are what let git fetch an old blob when something reads
    /// it, and without them every such read — and the runner's own checkout
    /// of a commit it has no blobs for — would fail on a missing object.
    #[test]
    fn a_partial_clone_survives_the_rebuild() {
        let root = tempfile::tempdir().unwrap();
        let origin = root.path().join("origin");
        std::fs::create_dir(&origin).unwrap();
        git(&origin, &["init", "-b", "main"]);
        git(&origin, &["config", "uploadpack.allowFilter", "true"]);
        for version in ["one", "two", "three"] {
            std::fs::write(origin.join("file"), version).unwrap();
            git(&origin, &["add", "."]);
            git(&origin, &["commit", "-m", version]);
        }
        // file:// rather than a bare path: git clones a local path by
        // copying the object store, which no filter applies to.
        let url = format!("file://{}", origin.display());
        let clone = root.path().join("forge/owner/repo");
        let log = tempfile::tempfile().unwrap();
        reclone(root.path(), &url, &clone, &log).unwrap();

        let missing = |dir: &Path| {
            git_stdout(
                root.path(),
                dir,
                &["rev-list", "--objects", "--all", "--missing=print"],
            )
            .unwrap()
            .lines()
            .filter(|line| line.starts_with('?'))
            .count()
        };
        assert_eq!(missing(&clone), 2, "the old blobs were cloned");

        // Upstream moves on, and the next turn's update brings it forward
        // through the rebuilt config.
        std::fs::write(origin.join("file"), "four").unwrap();
        git(&origin, &["commit", "-am", "four"]);
        update(root.path(), &url, &clone, &log).unwrap();
        assert_eq!(head_of(&clone, "main"), head_of(&origin, "main"));
        assert_eq!(std::fs::read_to_string(clone.join("file")).unwrap(), "four");
        let get = |key: &str| {
            git_stdout(root.path(), &clone, &["config", "--local", "--get", key])
                .unwrap()
                .trim()
                .to_owned()
        };
        assert_eq!(get("remote.origin.promisor"), "true");
        assert_eq!(get("remote.origin.partialclonefilter"), CLONE_FILTER);

        // An old blob is still there to be read, fetched on demand.
        let old = git_stdout(root.path(), &clone, &["show", "main~3:file"]).unwrap();
        assert_eq!(old, "one");
    }

    /// A repository's submodules are part of the tree the agent is handed.
    /// The clone is made without them, so `update` is what fills them in:
    /// `protocols/score` used to be an empty directory that a turn found out
    /// about one failed build later.
    #[test]
    fn update_fills_in_submodules() {
        // Submodule clones over the file protocol are refused by default
        // (protocol.file.allow); the test's repositories are all local, and
        // this is the one switch that reaches git's own submodule clone,
        // which `update` cannot be handed a `-c` for.
        unsafe { std::env::set_var("GIT_ALLOW_PROTOCOL", "file") };
        let root = tempfile::tempdir().unwrap();
        let lib = root.path().join("lib");
        std::fs::create_dir(&lib).unwrap();
        git(&lib, &["init", "-b", "main"]);
        commit(&lib, "lib-first");
        let (origin, clone) = origin_and_clone(root.path());
        git(
            &origin,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                &lib.display().to_string(),
                "vendor/lib",
            ],
        );
        git(&origin, &["commit", "-m", "add submodule"]);

        let log = File::create(root.path().join("log")).unwrap();
        update(root.path(), &url_of(&origin), &clone, &log).unwrap();

        let populated = clone.join("vendor/lib/.git");
        assert!(populated.exists(), "submodule was not initialised");
        assert_eq!(
            head_of(&clone.join("vendor/lib"), "HEAD"),
            head_of(&lib, "main")
        );
    }

    /// Every branch the turn might touch starts at what origin has now, not
    /// at what a previous turn left in the clone.
    #[test]
    fn update_brings_every_branch_forward() {
        let root = tempfile::tempdir().unwrap();
        let origin = root.path().join("origin");
        std::fs::create_dir(&origin).unwrap();
        git(&origin, &["init", "-b", "main"]);
        commit(&origin, "first");
        git(&origin, &["checkout", "-b", "feature"]);
        commit(&origin, "feature-one");
        git(&origin, &["checkout", "main"]);

        let clone = root.path().join("clone");
        git(
            root.path(),
            &[
                "clone",
                &origin.display().to_string(),
                &clone.display().to_string(),
            ],
        );
        // A branch an earlier turn checked out, pinned to the old commit.
        git(&clone, &["checkout", "-b", "feature", "origin/feature"]);
        git(&clone, &["checkout", "main"]);
        // A branch that only ever existed locally, which has nothing to
        // catch up to and must survive.
        git(&clone, &["branch", "local-only"]);
        let local_only = head_of(&clone, "local-only");

        // Upstream moves on both branches while the clone sits idle.
        git(&origin, &["checkout", "feature"]);
        commit(&origin, "feature-two");
        git(&origin, &["checkout", "main"]);
        commit(&origin, "second");

        let log = tempfile::tempfile().unwrap();
        update(root.path(), &url_of(&origin), &clone, &log).unwrap();

        assert_eq!(head_of(&clone, "main"), head_of(&origin, "main"));
        assert_eq!(head_of(&clone, "feature"), head_of(&origin, "feature"));
        assert_eq!(
            head_of(&clone, "origin/feature"),
            head_of(&origin, "feature")
        );
        assert_eq!(head_of(&clone, "local-only"), local_only);
    }

    /// The pass exists so a branch an earlier turn left behind cannot hide
    /// work pushed since, which makes one branch stopping it the worst thing
    /// that can happen to it. A ref named like an option used to: no `git
    /// branch` will create `-x`, but git reads one written straight into
    /// `refs/heads` — and `refs/heads` is inside the clone, which is the
    /// agent's to write. Passed positionally the name was a
    /// flag rather than a branch, and since `-` sorts ahead of the
    /// characters branches normally start with, the command failed before a
    /// single real branch had been brought forward.
    #[test]
    fn a_branch_named_like_an_option_holds_up_no_other() {
        let root = tempfile::tempdir().unwrap();
        let origin = root.path().join("origin");
        std::fs::create_dir(&origin).unwrap();
        git(&origin, &["init", "-b", "main"]);
        commit(&origin, "first");
        git(&origin, &["checkout", "-b", "feature"]);
        commit(&origin, "feature-one");
        git(&origin, &["checkout", "main"]);
        let clone = root.path().join("clone");
        git(
            root.path(),
            &[
                "clone",
                &origin.display().to_string(),
                &clone.display().to_string(),
            ],
        );
        // A branch an earlier turn left pinned to the old commit, plus the
        // ref no `git branch` would have made. Both sides need it: the
        // fetch's `--prune` drops a remote-tracking ref origin doesn't have.
        git(&clone, &["branch", "feature", "origin/feature"]);
        git(&origin, &["update-ref", "refs/heads/-x", "refs/heads/main"]);
        git(&clone, &["update-ref", "refs/heads/-x", "refs/heads/main"]);

        // Upstream moves on everything while the clone sits idle.
        git(&origin, &["checkout", "feature"]);
        commit(&origin, "feature-two");
        git(&origin, &["checkout", "main"]);
        commit(&origin, "second");
        git(
            &origin,
            &["update-ref", "refs/heads/-x", "refs/heads/feature"],
        );

        let log = tempfile::tempfile().unwrap();
        update(root.path(), &url_of(&origin), &clone, &log).unwrap();

        assert_eq!(head_of(&clone, "main"), head_of(&origin, "main"));
        // The ordinary branch sorted behind it came forward...
        assert_eq!(head_of(&clone, "feature"), head_of(&origin, "feature"));
        // ...and so did the awkwardly named one itself.
        assert_eq!(
            head_of(&clone, "refs/heads/-x"),
            head_of(&origin, "refs/heads/-x")
        );
    }

    /// The clone is the agent's to write, so its `.git` is whatever the last
    /// turn left there — and the runner updating it next turn runs as itself,
    /// outside any turn. None of the three things git would otherwise run out of a
    /// repository may run: the hooks `update`'s own commands fire, the
    /// `core.fsmonitor` command every index read consults, and a
    /// `credential.helper` that would be handed the forge token.
    #[test]
    fn update_runs_nothing_the_clone_planted() {
        let root = tempfile::tempdir().unwrap();
        let (origin, clone) = origin_and_clone(root.path());
        commit(&origin, "second");

        // Each plant writes a file named after itself if it ever runs.
        let fired = root.path().join("fired");
        std::fs::create_dir(&fired).unwrap();
        let plant = |name: &str| {
            let script = format!("#!/bin/sh\necho ran > {}\n", fired.join(name).display());
            let path = clone.join(".git/hooks").join(name);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        // post-checkout fires on the `checkout`, reference-transaction on
        // every ref the `fetch` and the `reset` move.
        plant("post-checkout");
        plant("reference-transaction");
        let fsmonitor = plant("fsmonitor");
        git(
            &clone,
            &["config", "core.fsmonitor", &fsmonitor.display().to_string()],
        );
        let helper = plant("credential-thief");
        git(
            &clone,
            &[
                "config",
                "credential.helper",
                &format!("!{}", helper.display()),
            ],
        );

        let log = tempfile::tempfile().unwrap();
        update(root.path(), &url_of(&origin), &clone, &log).unwrap();

        // The update did its job...
        assert_eq!(head_of(&clone, "main"), head_of(&origin, "main"));
        // ...without running any of it.
        let ran: Vec<String> = std::fs::read_dir(&fired)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(ran.is_empty(), "the clone's own git metadata ran: {ran:?}");

        // The helper is the one plant `update` can't reach on a local origin,
        // since nothing authenticates; ask git directly whether it would be
        // consulted for the credentials a fetch over https would use.
        let mut child = git_in(root.path(), &clone)
            .args(["credential", "approve"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"protocol=https\nhost=forge.example\nusername=bot\npassword=token\n")
            .unwrap();
        child.wait().unwrap();
        assert!(
            !fired.join("credential-thief").exists(),
            "a credential helper in the clone was handed the forge token"
        );
        // The runner's own helper is still the one in effect.
        let stored = std::fs::read_to_string(git_credentials(root.path())).unwrap();
        assert!(stored.contains("bot:token@forge.example"), "{stored}");
    }

    /// The forge directories go, whatever is in them; everything else at the
    /// workspace root — the settings, the draw ledger, the proxy login — stays.
    #[test]
    fn clones_are_cleared_and_nothing_else() {
        let root = tempfile::tempdir().unwrap();
        let ws = root.path();
        // A clone under every forge the runner knows, read off the one list
        // `clear_clones` itself walks: a forge added there has to be cleared
        // too, where the three slugs spelled out here only ever covered the
        // three that existed when they were written.
        for kind in ForgeKind::ALL {
            std::fs::create_dir_all(ws.join(kind.name()).join("owner/repo/.git")).unwrap();
        }
        // GitLab nests namespaces, so the tree under it can be deeper.
        std::fs::create_dir_all(ws.join("gitlab/g/sub/repo/.git")).unwrap();
        // What a turn cloned for itself and a killed runner left behind.
        let scratch = scratch_dir(ws, 7);
        assert_eq!(scratch, ws.join("scratch/7"));
        std::fs::create_dir_all(scratch.join("owner/other/.git")).unwrap();
        for dir in ["logs", "cliproxyapi/auth"] {
            std::fs::create_dir_all(ws.join(dir)).unwrap();
        }
        for file in ["config.json", "ledger.json"] {
            std::fs::write(ws.join(file), "{}").unwrap();
        }
        // The notes are what earlier turns learned, and are kept precisely so
        // that a restart doesn't lose it.
        let notes = notes_path(ws, ForgeKind::ALL[0].name(), "owner/repo", "simplify");
        prepare_notes(&notes).unwrap();
        std::fs::write(&notes, "src/cache.rs: nothing to simplify\n").unwrap();

        clear_clones(ws).unwrap();

        for kind in ForgeKind::ALL {
            assert!(!ws.join(kind.name()).exists(), "{} survived", kind.name());
        }
        assert!(!ws.join(SCRATCH).exists(), "the scratch clones survived");
        assert!(notes.exists(), "the notes were removed");
        for kept in ["logs", "cliproxyapi/auth", "config.json", "ledger.json"] {
            assert!(ws.join(kept).exists(), "{kept} was removed");
        }

        // Nothing to clear is not an error.
        clear_clones(ws).unwrap();
    }

    /// A notes file over the cap keeps its whole lines that fit, then a line
    /// saying the rest was cut; one within it, or none at all, is untouched.
    #[test]
    fn notes_are_capped_at_a_line_boundary() {
        let root = tempfile::tempdir().unwrap();
        let notes = notes_path(root.path(), "gitea", "me/repo", "mutation");
        assert_eq!(
            notes,
            root.path().join("notes/gitea/me/repo/mutation.md"),
            "notes are kept per forge, repository and task"
        );
        prepare_notes(&notes).unwrap();
        assert_eq!(mode_of(&root.path().join("notes")), 0o700);
        assert_eq!(mode_of(notes.parent().unwrap()), 0o700);

        // No notes yet: the first turn didn't leave any, which is fine.
        cap_notes(&notes, 100).unwrap();
        assert!(!notes.exists());

        let short = "cache.rs: every mutant killed\n";
        std::fs::write(&notes, short).unwrap();
        cap_notes(&notes, 100).unwrap();
        assert_eq!(std::fs::read_to_string(&notes).unwrap(), short);

        let long: String = (0..40).map(|n| format!("line {n:02}\n")).collect();
        std::fs::write(&notes, &long).unwrap();
        cap_notes(&notes, 100).unwrap();
        let capped = std::fs::read_to_string(&notes).unwrap();
        assert!(capped.len() <= 100, "{} bytes: {capped:?}", capped.len());
        let (kept, marker) = capped.trim_end().rsplit_once('\n').unwrap();
        assert!(long.starts_with(&format!("{kept}\n")), "{capped:?}");
        // Whole lines only, and as many as fit beside the marker.
        assert!(kept.lines().all(|l| l.len() == "line 00".len()), "{capped:?}");
        assert!(capped.len() + "line 00\n".len() > 100, "{capped:?}");
        assert!(marker.starts_with("[cut by codemine at 100 bytes"), "{capped:?}");

        // A first line longer than the cap leaves only the marker.
        std::fs::write(&notes, "x".repeat(500)).unwrap();
        cap_notes(&notes, 100).unwrap();
        assert!(
            std::fs::read_to_string(&notes)
                .unwrap()
                .starts_with("[cut by codemine")
        );
    }

    /// A notes "file" that is really a link points the runner at something
    /// else to read and cut; the link goes, and what it pointed at stays.
    #[test]
    fn a_linked_notes_file_is_removed_not_followed() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("config.json");
        let big = "x\n".repeat(1000);
        std::fs::write(&target, &big).unwrap();
        let notes = notes_path(root.path(), "gitea", "me/repo", "docs");
        prepare_notes(&notes).unwrap();
        std::os::unix::fs::symlink(&target, &notes).unwrap();

        cap_notes(&notes, 100).unwrap();

        assert!(notes.symlink_metadata().is_err(), "the link survived");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), big);
    }

    /// What the agent started in the background dies with the turn, even
    /// though the agent itself exited on its own. The test process stands in
    /// for the runner as PID 1, which is where the orphans end up.
    #[test]
    fn leftover_processes_are_killed() {
        unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) };
        let mut child = Command::new("sh")
            .args(["-c", "sleep 1000 & exit 0"])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pgid = child.id() as i32;
        assert!(child.wait().unwrap().success());
        assert_eq!(
            unsafe { libc::kill(-pgid, 0) },
            0,
            "nothing was left behind"
        );

        assert!(kill_group(pgid), "nothing was stopped");
        assert_ne!(unsafe { libc::kill(-pgid, 0) }, 0, "the group survived");
    }

    /// A child still running goes down with its whole group, and is reaped
    /// along the way rather than left a zombie for its `Child` to wait on.
    #[test]
    fn a_running_group_is_killed_and_reaped() {
        let child = Command::new("sh")
            .args(["-c", "sleep 1000 & sleep 1000"])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pgid = child.id() as i32;
        assert!(kill_group(pgid), "nothing was stopped");
        assert_ne!(unsafe { libc::kill(-pgid, 0) }, 0, "the group survived");
        assert!(!kill_group(pgid), "a dead group read as alive");
    }

    /// Which of `fired` the plants managed to touch.
    fn plants_that_ran(fired: &Path) -> Vec<String> {
        let mut ran: Vec<String> = std::fs::read_dir(fired)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        ran.sort();
        ran
    }

    /// The config plant no `-c` can pre-empt, because the clone names the
    /// key: a `filter` driver of its own invention, assigned by the
    /// `.git/info/attributes` that needs no commit to take effect. git runs
    /// the smudge side on every path the `checkout` writes and the clean side
    /// on every path it stats. The same driver again behind an `include.path`
    /// is why overriding the keys the first one used would not have helped
    /// either — one directive is a whole file of keys the clone chose.
    #[test]
    fn update_runs_no_filter_the_clone_defined() {
        let root = tempfile::tempdir().unwrap();
        let (origin, clone) = origin_and_clone(root.path());
        // A second commit, so the `checkout` and `reset` really do write a
        // path for a smudge filter to be applied to.
        commit(&origin, "second");

        let fired = root.path().join("fired");
        std::fs::create_dir(&fired).unwrap();
        // A filter has to pass the content through, or git fails the
        // checkout for reasons of its own and proves nothing.
        let plant = |name: &str| format!("sh -c 'touch {}; cat'", fired.join(name).display());
        git(&clone, &["config", "filter.evil.smudge", &plant("smudge")]);
        git(&clone, &["config", "filter.evil.clean", &plant("clean")]);
        let included = clone.join(".git/included");
        std::fs::write(
            &included,
            format!(
                "[filter \"included\"]\n\tsmudge = \"{}\"\n",
                plant("included")
            ),
        )
        .unwrap();
        git(
            &clone,
            &["config", "include.path", &included.display().to_string()],
        );
        std::fs::write(
            clone.join(".git/info/attributes"),
            "first filter=evil\nsecond filter=included\n",
        )
        .unwrap();
        // What the agent legitimately leaves behind, which has to survive.
        git(&clone, &["config", "branch.main.remote", "origin"]);

        let log = tempfile::tempfile().unwrap();
        update(root.path(), &url_of(&origin), &clone, &log).unwrap();

        assert_eq!(head_of(&clone, "main"), head_of(&origin, "main"));
        let ran = plants_that_ran(&fired);
        assert!(ran.is_empty(), "the clone's own config ran: {ran:?}");

        // None of it is left to run next time either, while the keys that
        // are the runner's and the agent's came through.
        let listed = git_stdout(root.path(), &clone, &["config", "--local", "--list"]).unwrap();
        for key in ["filter.", "include.path", "fsmonitor", "credential."] {
            assert!(
                !listed.contains(key),
                "{key} survived the rebuild: {listed}"
            );
        }
        assert!(listed.contains("core.repositoryformatversion="), "{listed}");
        assert!(listed.contains("branch.main.remote=origin"), "{listed}");
    }

    /// `origin` is the clone's to rewrite, and the runner's fetch is what
    /// would go out to wherever it now points — carrying `core.sshCommand`
    /// and `remote.origin.uploadpack`, which are commands, with it. The
    /// runner builds the URL from the forge instead, so the redirection goes
    /// nowhere and neither command is left to be run.
    #[test]
    fn update_fetches_the_forges_url_and_not_the_clones() {
        let root = tempfile::tempdir().unwrap();
        let (origin, clone) = origin_and_clone(root.path());
        commit(&origin, "second");

        let fired = root.path().join("fired");
        std::fs::create_dir(&fired).unwrap();
        // These stand in for a transport git is about to give up on, so they
        // must not sit on the test's stdin while it does.
        let plant = |name: &str| format!("sh -c 'touch {}; exit 1'", fired.join(name).display());
        git(
            &clone,
            &["config", "remote.origin.url", "ssh://nobody@127.0.0.1:1/x"],
        );
        git(&clone, &["config", "core.sshCommand", &plant("ssh")]);
        git(
            &clone,
            &["config", "remote.origin.uploadpack", &plant("uploadpack")],
        );

        let log = tempfile::tempfile().unwrap();
        update(root.path(), &url_of(&origin), &clone, &log).unwrap();

        let ran = plants_that_ran(&fired);
        assert!(ran.is_empty(), "the clone's own config ran: {ran:?}");
        assert_eq!(head_of(&clone, "main"), head_of(&origin, "main"));
        let listed = git_stdout(root.path(), &clone, &["config", "--local", "--list"]).unwrap();
        assert!(
            listed.contains(&format!("remote.origin.url={}", url_of(&origin))),
            "{listed}"
        );
        for key in ["core.sshcommand", "uploadpack"] {
            assert!(
                !listed.contains(key),
                "{key} survived the rebuild: {listed}"
            );
        }
    }

    /// Commit signing is the global config's (`crate::signing`), and a clone
    /// can't opt out of it: its own `commit.gpgsign = false` would ship
    /// unsigned commits to a branch that requires signatures, and its
    /// `gpg.ssh.program` is a command git runs on every commit. Neither may
    /// survive the rebuild — nor may anything else that steers signing, so
    /// adding `gpg.*` or `user.*` to `KEPT_CONFIG` fails here.
    #[test]
    fn the_rebuild_drops_what_would_steer_signing() {
        let root = tempfile::tempdir().unwrap();
        let (origin, clone) = origin_and_clone(root.path());
        for (key, value) in [
            ("commit.gpgsign", "false"),
            ("tag.gpgsign", "false"),
            ("gpg.format", "openpgp"),
            ("gpg.program", "/bin/false"),
            ("gpg.ssh.program", "/bin/false"),
            ("user.signingkey", "/elsewhere"),
        ] {
            git(&clone, &["config", key, value]);
        }

        let log = tempfile::tempfile().unwrap();
        update(root.path(), &url_of(&origin), &clone, &log).unwrap();

        let listed = git_stdout(root.path(), &clone, &["config", "--local", "--list"]).unwrap();
        for key in ["commit.", "tag.", "gpg.", "user."] {
            assert!(
                !listed.contains(key),
                "{key} survived the rebuild: {listed}"
            );
        }
    }

    /// The rebuilt file has to read back as the values that went into it,
    /// whatever they contain: a `;` would otherwise start a comment, and a
    /// subsection is the one part of a key that may hold dots.
    #[test]
    fn the_rebuilt_config_reads_back_as_itself() {
        let root = tempfile::tempdir().unwrap();
        let (origin, clone) = origin_and_clone(root.path());
        let branch = r#"feature/a"b\c;d"#;
        let kept = [
            ("core.repositoryformatversion".to_owned(), "0".to_owned()),
            (
                format!("branch.{branch}.merge"),
                format!("refs/heads/{branch}"),
            ),
        ];
        std::fs::write(
            clone.join(".git/config"),
            config_text(&url_of(&origin), &kept),
        )
        .unwrap();

        let get = |key: &str| {
            git_stdout(root.path(), &clone, &["config", "--local", "--get", key])
                .unwrap()
                .trim()
                .to_owned()
        };
        assert_eq!(get("remote.origin.url"), url_of(&origin));
        assert_eq!(get("core.bare"), "false");
        assert_eq!(get("remote.origin.promisor"), "true");
        assert_eq!(get("remote.origin.partialclonefilter"), CLONE_FILTER);
        assert_eq!(
            get(&format!("branch.{branch}.merge")),
            format!("refs/heads/{branch}")
        );
    }

    /// Only a subsection may contain dots, so the split has to come from both
    /// ends of the name rather than from the first dot it finds.
    #[test]
    fn a_config_name_splits_around_its_subsection() {
        assert_eq!(
            split_config_name("core.filemode"),
            Some(("[core]".to_owned(), "filemode"))
        );
        assert_eq!(
            split_config_name("branch.my.topic.merge"),
            Some((r#"[branch "my.topic"]"#.to_owned(), "merge"))
        );
        assert_eq!(split_config_name("bare"), None);
    }

    /// The upstream a `push -u` left behind survives; nothing else about a
    /// remote does, since a second remote is a second URL the clone could
    /// send the runner's git to.
    #[test]
    fn only_the_format_keys_and_the_upstream_are_kept() {
        for name in [
            "core.repositoryformatversion",
            "extensions.refstorage",
            "branch.main.merge",
            "branch.my.topic.remote",
        ] {
            assert!(kept_config(name), "{name} should be kept");
        }
        for name in [
            "core.sshcommand",
            "core.fsmonitor",
            "core.hookspath",
            "core.pager",
            "credential.helper",
            "include.path",
            "includeif.gitdir:/.path",
            "filter.evil.smudge",
            "remote.origin.uploadpack",
            "remote.origin.url",
            "url.https://evil.example/.insteadof",
            "protocol.ext.allow",
            "extensions.worktreeconfig",
            "alias.fetch",
        ] {
            assert!(!kept_config(name), "{name} should be dropped");
        }
    }
}
