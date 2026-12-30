use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Stored in config.json as its slug (`name`) — the same word the web UI puts
/// in its dropdown and the sweep prompt names the forge by.
#[derive(
    Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum ForgeKind {
    Gitea,
    /// GitHub needs no URL and is the forge most tokens are for, so a fresh
    /// install's dropdown starts there.
    #[default]
    Github,
    Gitlab,
}

impl ForgeKind {
    /// Every forge the runner knows, in the order the UI lists them.
    ///
    /// The one place the set is written down. The settings offer each of
    /// these in the forge dropdown and `workspace::clear_clones` wipes the
    /// clones under each. They used to spell the three kinds out for
    /// themselves — `clear_clones` as bare slug strings that had to be kept
    /// in step with `name` by hand, where a forge missing from its copy would
    /// quietly keep its clones across every restart.
    pub const ALL: [ForgeKind; 3] = [ForgeKind::Gitea, ForgeKind::Github, ForgeKind::Gitlab];

    /// The slug passed to the sweep prompt; it doubles as the skill name.
    pub fn name(self) -> &'static str {
        match self {
            ForgeKind::Gitea => "gitea",
            ForgeKind::Github => "github",
            ForgeKind::Gitlab => "gitlab",
        }
    }
}

/// The `opencode models` listing, cached until invalidated: it shells out
/// to opencode, which can take the better part of a minute on small hosts.
/// Only a non-empty listing sticks — caching a failure (say, opencode
/// misconfigured at startup) would leave nothing to run on until the next
/// restart, so an empty result is retried on the next call instead.
static MODELS: Mutex<Option<Vec<String>>> = Mutex::new(None);

/// The models on offer, which `crate::models` picks the ranked ones from:
/// what opencode can resolve, narrowed to what the proxy behind it will
/// actually answer for. opencode lists the whole catalog its provider config
/// covers, including undated aliases (`anthropic/claude-sonnet-4-5`) that
/// CLIProxyAPI serves only under their dated IDs, and a turn on one of those
/// dies at once. A proxy whose listing can't be read narrows nothing.
pub fn models(proxy: &crate::settings::ProxySettings) -> Vec<String> {
    let listed = listing();
    match crate::proxy::served_models(proxy) {
        Some(served) => listed
            .into_iter()
            .filter(|id| crate::proxy::servable(id, &served))
            .collect(),
        None => listed,
    }
}

/// The `opencode models` listing from the cache, fetching on a miss; main
/// warms it in a background thread at startup. The cache is not held across
/// the fetch, so concurrent callers may both fetch live — both results came
/// from opencode, either is fine to keep.
fn listing() -> Vec<String> {
    if let Some(models) = &*crate::sync::lock(&MODELS) {
        return models.clone();
    }
    let models = available_models();
    if !models.is_empty() {
        *crate::sync::lock(&MODELS) = Some(models.clone());
    }
    models
}

/// Forget the cached listing so the next call re-asks opencode. Called after
/// the proxy target changes, which typically turns an empty or shortened
/// listing into a full one, and after a failed turn or chooser run, which a
/// model opencode no longer knows would explain.
pub fn invalidate_models() {
    *crate::sync::lock(&MODELS) = None;
}

/// The models straight from `opencode models`: the exact provider/model IDs
/// the runner can be pointed at. opencode only lists providers whose auth
/// loaded, so a missing provider (no credentials for it, say) shows up here
/// as an empty or shortened list instead of a cryptic "Model not found" on
/// the first turn. An unrunnable listing is logged and treated as no models
/// on offer.
fn available_models() -> Vec<String> {
    // Without a version there is no knowing which flags the listing takes;
    // the main loop shows the install as incomplete, and this is asked again
    // once it isn't, since an empty listing isn't cached.
    let opencode = match crate::opencode::detect() {
        Ok(opencode) => opencode,
        Err(err) => {
            tracing::warn!("opencode models skipped: {err}");
            return Vec::new();
        }
    };
    let listing = crate::child::output(
        std::process::Command::new("opencode")
            .arg("models")
            .args(opencode.models_flags())
            .env("NO_COLOR", "1"),
    );
    match listing {
        Ok(stdout) => parse_models(&String::from_utf8_lossy(&stdout)),
        Err(err) => {
            tracing::warn!("opencode models failed: {err:#}");
            Vec::new()
        }
    }
}

/// The provider/model IDs in the listing, skipping opencode's startup chatter
/// (migration notices, plugin warnings): an ID is a single word containing a
/// slash.
fn parse_models(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| line.contains('/') && !line.contains(char::is_whitespace))
        .map(str::to_owned)
        .collect()
}

/// The code forge the bot sweeps.
pub struct Forge {
    pub kind: ForgeKind,
    pub token: String,
    /// The account's login on the forge, as PRs name their author; empty
    /// until `identity::resolve` fills it from the forge's whoami endpoint,
    /// which comes before any turn and any read of the activity feed.
    pub login: String,
    /// The email commits on this forge are authored (and committed) as;
    /// empty until `identity::resolve` fills it from the forge's whoami
    /// endpoint, which the main loop does before any turn runs.
    pub email: String,
    pub url: String,
    /// The repositories included in sweeping, each with the tasks it is
    /// swept for; everything else the account can reach is left alone, so a
    /// fresh login starts with nothing swept until repositories are enabled
    /// by hand. Only tasks the sweep command defines are here — the settings
    /// drop the rest on the way in — so a drawn task always has
    /// instructions.
    pub repos: BTreeMap<String, BTreeSet<String>>,
}

impl Forge {
    /// Username for the git credential line: GitHub and GitLab accept a
    /// fixed token-bearing pseudo-user over HTTPS, Gitea wants the account
    /// login.
    pub fn credential_user(&self) -> &str {
        match self.kind {
            ForgeKind::Gitea => &self.login,
            ForgeKind::Github => "x-access-token",
            ForgeKind::Gitlab => "oauth2",
        }
    }

    /// Whether `task` is on for `repo`; a repository that isn't enabled has
    /// nothing on.
    pub fn runs(&self, task: &str, repo: &str) -> bool {
        self.repos
            .get(repo)
            .is_some_and(|tasks| tasks.contains(task))
    }

    /// Environment for child processes that talk to this forge: `gh` and
    /// `glab` (run both directly and inside the agent session) authenticate
    /// from these variables. Gitea needs none; `tea` reads its login file.
    pub fn env(&self) -> Vec<(String, String)> {
        match self.kind {
            ForgeKind::Gitea => Vec::new(),
            ForgeKind::Github => {
                let mut env = vec![("GITHUB_TOKEN".to_owned(), self.token.clone())];
                if self.url != "https://github.com" {
                    let host = self
                        .url
                        .split_once("://")
                        .map_or(self.url.as_str(), |(_, rest)| rest);
                    env.push(("GH_HOST".to_owned(), host.to_owned()));
                }
                env
            }
            ForgeKind::Gitlab => {
                let mut env = vec![("GITLAB_TOKEN".to_owned(), self.token.clone())];
                if self.url != "https://gitlab.com" {
                    env.push(("GITLAB_HOST".to_owned(), self.url.clone()));
                }
                env
            }
        }
    }
}

/// The forges the tests build: every test module used to spell out the same
/// six fields to get one.
#[cfg(test)]
impl Forge {
    /// A `kind` forge at `url` with the token `tok`, an account nothing has
    /// resolved yet, and no repositories enabled.
    pub fn test(kind: ForgeKind, url: &str) -> Forge {
        Forge {
            kind,
            token: "tok".into(),
            login: String::new(),
            email: String::new(),
            url: url.into(),
            repos: BTreeMap::new(),
        }
    }

    /// A GitHub forge with the same tasks on every one of `repos`, and the
    /// draw pool listing all of them.
    pub fn sweep(repos: &[&str], tasks: &[&str]) -> (Forge, Vec<String>) {
        let tasks: BTreeSet<String> = tasks.iter().map(|task| (*task).to_owned()).collect();
        let forge = Forge {
            repos: repos
                .iter()
                .map(|repo| ((*repo).to_owned(), tasks.clone()))
                .collect(),
            ..Forge::test(ForgeKind::Github, "https://github.com")
        };
        let pool = repos.iter().map(|repo| (*repo).to_owned()).collect();
        (forge, pool)
    }
}

/// A runnable snapshot of the settings, rebuilt from the store before each
/// turn so UI changes apply at the next turn boundary.
pub struct Config {
    pub forge: Forge,
    /// The configured provider's two models (see `crate::models`): a turn
    /// runs on the greater one unless the chooser picked the lesser, and the
    /// chooser itself runs on the lesser.
    pub models: crate::models::Models,
    pub turn_timeout: Duration,
    /// Root of the persistent workspace where repositories stay cloned across
    /// turns.
    pub workspace: PathBuf,
}

/// Command-line options; everything else is configured through the web UI
/// and persisted in the workspace.
// The container's entrypoint passes a --workspace of its own ahead of the
// user's arguments, so the last of a repeated flag has to win.
#[derive(clap::Parser)]
#[command(args_override_self = true)]
pub struct Cli {
    /// Bind address for the web UI
    #[arg(long, value_name = "ADDR", default_value = "0.0.0.0:8080")]
    pub listen: SocketAddr,
    /// Persistent workspace root
    #[arg(long, value_name = "DIR", default_value_os_t = home().join(".codemine"))]
    pub workspace: PathBuf,
    /// Run a single turn and exit
    #[arg(long)]
    pub once: bool,
    /// With --once and --repo: run this task rather than a drawn one
    #[arg(long, requires_all = ["once", "repo"])]
    pub task: Option<String>,
    /// With --once and --task: on this enabled repository (owner/name)
    #[arg(long, requires_all = ["once", "task"])]
    pub repo: Option<String>,
}

/// The current user's home directory, falling back to the container's when
/// `$HOME` says nothing useful: a systemd unit without `User=` is given no
/// `$HOME` at all, and a bare `docker run` with no user is the same story.
pub fn home() -> PathBuf {
    home_of(std::env::var_os("HOME"))
}

/// `home()`'s decision, taken apart from the environment so it can be tested
/// without mutating it. An empty value counts as no value: taken literally it
/// yields a relative path, and every path the runner derives from home —
/// opencode's config directory, the default workspace — would then mean whatever directory the runner happens to be
/// in rather than a fixed place on disk.
fn home_of(var: Option<std::ffi::OsString>) -> PathBuf {
    var.filter(|home| !home.is_empty())
        .unwrap_or_else(|| "/root".into())
        .into()
}

/// An XDG base directory: the value of `$var` if it has one, else
/// `home()/default`. Empty is no value here too, for the same reason.
pub fn xdg_dir(var: &str, default: &str) -> PathBuf {
    std::env::var_os(var)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(default))
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(["codemine"].iter().chain(args))
    }

    #[test]
    fn parse_defaults() {
        let cli = parse(&[]).unwrap();
        assert_eq!(cli.listen, "0.0.0.0:8080".parse().unwrap());
        assert!(cli.workspace.ends_with(".codemine"));
        assert!(!cli.once);
    }

    /// The container's entrypoint runs `codemine --workspace /workspace "$@"`,
    /// so a flag given again has to override the first rather than be refused.
    #[test]
    fn the_last_of_a_repeated_flag_wins() {
        let cli = parse(&["--workspace", "/workspace", "--workspace", "/tmp/ws"]).unwrap();
        assert_eq!(cli.workspace, PathBuf::from("/tmp/ws"));
    }

    /// `--task` and `--repo` name one pair for `--once` to run, so each is
    /// refused without the other and both without `--once`.
    #[test]
    fn parse_a_named_turn() {
        let cli = parse(&["--once", "--task", "docs", "--repo", "me/repo"]).unwrap();
        assert_eq!(cli.task.as_deref(), Some("docs"));
        assert_eq!(cli.repo.as_deref(), Some("me/repo"));
        assert!(parse(&["--once", "--task", "docs"]).is_err());
        assert!(parse(&["--once", "--repo", "me/repo"]).is_err());
        assert!(parse(&["--task", "docs", "--repo", "me/repo"]).is_err());
    }

    /// Everything the runner puts outside the workspace hangs off `home()`,
    /// so it has to answer with an absolute path whatever the environment
    /// says — including the two spellings of "nothing".
    #[test]
    fn home_is_absolute_even_with_nothing_to_go_on() {
        assert_eq!(
            home_of(Some("/home/bot".into())),
            PathBuf::from("/home/bot")
        );
        assert_eq!(home_of(None), PathBuf::from("/root"));
        // `HOME=` in a unit file or a compose environment block is set but
        // empty, which as a path is relative to the current directory.
        assert_eq!(home_of(Some("".into())), PathBuf::from("/root"));
        for var in [None, Some("".into()), Some("/home/bot".into())] {
            assert!(home_of(var).is_absolute());
        }
    }

    /// `ALL` is the one place the set of forges is written down — the
    /// settings offer each in the dropdown and `workspace::clear_clones`
    /// wipes the clones under each. The JSON form is the same slug as `name`,
    /// so config.json, the dropdown, and the sweep prompt agree on the word.
    #[test]
    fn every_forge_kind_round_trips_through_its_slug() {
        for kind in ForgeKind::ALL {
            let slug = kind.name();
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(json, format!("\"{slug}\""));
            let back: ForgeKind = serde_json::from_str(&json).unwrap();
            assert_eq!(back, kind);
        }
        assert!(serde_json::from_str::<ForgeKind>("\"bitbucket\"").is_err());
    }

    #[test]
    fn parse_models_keeps_only_ids() {
        let stdout = "Performing one time database migration, may take a few minutes...\n\
                      sqlite-migration:done\n\
                      Database migration complete.\n\
                      opencode-claude-auth: No Claude Code credentials found. Plugin disabled.\n\
                      anthropic/claude-opus-4-8\n\
                      anthropic/claude-sonnet-5\n\
                      \n";
        assert_eq!(
            parse_models(stdout),
            ["anthropic/claude-opus-4-8", "anthropic/claude-sonnet-5"]
        );
    }

    #[test]
    fn forge_env_hosts() {
        let forge = Forge::test;
        assert!(
            forge(ForgeKind::Gitea, "https://git.example.com")
                .env()
                .is_empty()
        );
        assert_eq!(
            forge(ForgeKind::Github, "https://github.com").env(),
            [("GITHUB_TOKEN".to_owned(), "tok".to_owned())]
        );
        assert_eq!(
            forge(ForgeKind::Github, "https://github.example.com").env(),
            [
                ("GITHUB_TOKEN".to_owned(), "tok".to_owned()),
                ("GH_HOST".to_owned(), "github.example.com".to_owned()),
            ]
        );
        assert_eq!(
            forge(ForgeKind::Gitlab, "https://gitlab.example.com").env(),
            [
                ("GITLAB_TOKEN".to_owned(), "tok".to_owned()),
                (
                    "GITLAB_HOST".to_owned(),
                    "https://gitlab.example.com".to_owned()
                ),
            ]
        );
    }
}
