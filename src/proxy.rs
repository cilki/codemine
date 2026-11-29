//! CLIProxyAPI health, as reported by its management API. The proxy owns the
//! subscription OAuth login and refreshes it continuously on its own —
//! codemine never touches tokens. Logins happen out-of-band, but they have to
//! happen where the proxy runs and against the config it was started with:
//! the login writes its tokens into that config's `oauth.auth-dir`, and a
//! login run anywhere else fills an auth directory this proxy never reads. In
//! the Docker image the proxy is the container's own, so the login is
//! `docker exec -it codemine cliproxyapi -config
//! /workspace/cliproxyapi/config.yaml -claude-login -no-browser` (or one of
//! the other providers' login flags) — the form the README gives. This module
//! only asks the proxy how the account it holds is doing, for the web UI's
//! card and the main loop's gate.

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::settings::{Problem, ProxySettings};

/// Where CLIProxyAPI listens by default; the provider-shaped APIs opencode
/// talks to and the management API all share it.
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:8317";

/// One of opencode's stock providers, pointed at the proxy instead of its
/// vendor. The proxy serves each vendor's own API shape, so the stock
/// provider keeps its native features (prompt caching, reasoning) rather
/// than everything going through a translated OpenAI-compatible shim.
pub struct Route {
    /// opencode's provider ID: the part of a `provider/model` ID before the
    /// slash.
    pub provider: &'static str,
    /// Where under the proxy's base URL that API shape is served, matching
    /// the version segment the provider's own default base URL ends in.
    pub path: &'static str,
    /// What CLIProxyAPI calls the logins that serve this provider's models,
    /// as its auth-files listing spells them.
    pub logins: &'static [&'static str],
}

/// Every provider routed through the proxy. Anything else opencode resolves
/// through its own auth, untouched.
pub const ROUTES: [Route; 3] = [
    Route {
        provider: "anthropic",
        path: "/v1",
        logins: &["claude"],
    },
    Route {
        provider: "openai",
        path: "/v1",
        logins: &["codex"],
    },
    Route {
        provider: "google",
        path: "/v1beta",
        logins: &["gemini", "antigravity", "vertex", "aistudio"],
    },
];

/// The opencode provider IDs routed through the proxy, for the settings
/// page's model selector.
pub fn providers() -> Vec<&'static str> {
    ROUTES.iter().map(|route| route.provider).collect()
}

/// The route a `provider/model` ID resolves through, when it is the proxy's.
fn route_of(model: &str) -> Option<&'static Route> {
    let (provider, _) = model.split_once('/')?;
    ROUTES.iter().find(|route| route.provider == provider)
}

/// The login whose usage windows the proxy card can show. Only Claude's
/// subscription reports them anywhere codemine knows to ask (see [`usage`]).
const USAGE_LOGIN: &str = "claude";

/// What the proxy should be told to log into, for messages that send the
/// operator there.
const LOGIN_HINT: &str = "for the Docker image, `docker exec -it codemine cliproxyapi \
     -config /workspace/cliproxyapi/config.yaml -claude-login -no-browser` \
     (or `-codex-device-login`, `-antigravity-login`)";

/// A point-in-time picture of the proxy and the account it holds for the web
/// UI and the main loop's gate. Without a management key only reachability
/// is known and the account fields stay empty.
#[derive(Clone, PartialEq, Serialize)]
pub struct AuthHealth {
    /// The proxy answered HTTP at all.
    pub proxy_up: bool,
    /// The fields below come from the management API rather than being
    /// assumed; false when no management key is configured.
    pub managed: bool,
    /// At least one live credential for a routed provider is logged into
    /// the proxy. Assumed true while unmanaged — turns find out the hard way.
    pub connected: bool,
    /// Which kind of login speaks for the account, as the proxy names it
    /// (`claude`, `codex`, `antigravity`, ...).
    pub login: Option<String>,
    pub email: Option<String>,
    pub last_refresh: Option<String>,
    /// The credential's own status is healthy; refreshing is the proxy's
    /// continuous background job, so false means the login needs redoing.
    pub refresh_ok: bool,
    pub success: Option<u64>,
    pub failed: Option<u64>,
    /// The management query itself failed (rejected key, unexpected shape);
    /// account fields fall back to assumptions while this is set.
    pub error: Option<String>,
    /// The proxy's own handle on the live credential, which is what a
    /// management `api-call` names to be made with it; see [`usage`]. Of no
    /// use to the page.
    #[serde(skip)]
    pub auth_index: Option<String>,
}

/// What blocks turns from running, tied to the field that fixes it; None
/// when the proxy looks usable and will serve `model`. A failed management
/// query does not block — inference may still work, and the error shows on
/// the card instead.
pub fn problem(proxy: &ProxySettings, model: &str) -> Option<Problem> {
    blocking(
        &proxy.base_url,
        model,
        &health(proxy, model),
        served_models(proxy).as_ref(),
    )
}

/// The decision behind [`problem`], kept pure (readings in, problem out) so
/// every arm is testable without a proxy to answer them.
fn blocking(
    base_url: &str,
    model: &str,
    health: &AuthHealth,
    served: Option<&BTreeSet<String>>,
) -> Option<Problem> {
    if !health.proxy_up {
        return Some(Problem::new(
            "proxy-card",
            format!("CLIProxyAPI is unreachable at {base_url}; is the service running?"),
        ));
    }
    if health.managed && !health.connected {
        return Some(Problem::new(
            "proxy-card",
            format!(
                "no account is logged into CLIProxyAPI; log in where the proxy \
                 runs, against the config it was started with — {LOGIN_HINT}"
            ),
        ));
    }
    // The settings page only offers models the proxy serves, but the one in
    // config.json was picked against whatever it served then — and opencode
    // lists undated aliases (`claude-sonnet-4-5`) that CLIProxyAPI answers
    // for only under their dated IDs, so configs written before this check
    // existed can name a model that was never servable. Left to the turn it
    // dies on `unknown provider for model ...`, which is also exactly what a
    // credential-less proxy says: the runner reads it as a proxy auth
    // failure, blames the login, and gates turns five minutes at a time
    // forever. Naming the model instead says what to fix.
    if let Some(served) = served
        && !servable(model, served)
    {
        return Some(Problem::new(
            "s-model",
            format!("CLIProxyAPI does not serve {model}; pick a model it lists"),
        ));
    }
    None
}

/// Whether CLIProxyAPI's listing covers a `provider/model` ID. Only the
/// providers in [`ROUTES`] are pointed at the proxy (see
/// [`crate::prompts::install_provider`]); any other provider resolves
/// through opencode's own auth, so its models are not the proxy's to serve
/// and pass regardless.
pub fn servable(id: &str, served: &BTreeSet<String>) -> bool {
    match (route_of(id), id.split_once('/')) {
        (Some(_), Some((_, model))) => served.contains(model),
        _ => true,
    }
}

/// How long a probe's answer stands before the proxy is asked again: the 5s
/// main loop and the 2s event stream both read both of them, and each probe
/// is a blocking request.
const PROBE_TTL: Duration = Duration::from_secs(10);

/// A probe's answer: when it was taken, the proxy settings it was taken
/// against, and what it found.
type Cached<T> = Mutex<Option<(Instant, String, T)>>;

/// The standing answer in `slot`, asking `probe` for a fresh one when it is
/// older than `ttl` or the settings behind it moved — `key` spells out
/// whatever of the settings the answer depends on, so a just-saved URL or key
/// is probed at once rather than waiting out the old answer's TTL.
fn cached<T: Clone>(
    slot: &Cached<T>,
    ttl: Duration,
    key: String,
    probe: impl FnOnce() -> T,
) -> T {
    let mut cached = crate::sync::lock(slot);
    if let Some((at, for_key, answer)) = &*cached
        && at.elapsed() < ttl
        && *for_key == key
    {
        return answer.clone();
    }
    let answer = probe();
    *cached = Some((Instant::now(), key, answer.clone()));
    answer
}

static HEALTH: Cached<AuthHealth> = Mutex::new(None);

/// The current health, probed through the management API when a key is
/// configured and by plain reachability otherwise; cached briefly. `model`
/// picks which login speaks for the account when the proxy holds several.
pub fn health(proxy: &ProxySettings, model: &str) -> AuthHealth {
    let key = format!("{}|{}|{model}", proxy.base_url, proxy.management_key);
    cached(&HEALTH, PROBE_TTL, key, || probe(proxy, model))
}

/// How long the proxy has to answer a probe. It is normally a loopback
/// service, and the probe sits on the event stream's tick.
const PROBE_TIMEOUT_SECS: u64 = 5;

static SERVED: Cached<Option<BTreeSet<String>>> = Mutex::new(None);

/// The model IDs the proxy will answer for, from its own listing; cached on
/// the same terms as the health reading, since the settings page and the
/// main loop both ask. None means the listing couldn't be read, and the
/// callers fall back to trusting whatever opencode offered: a probe that
/// failed is no grounds for narrowing the choice to nothing or for calling
/// a working model unservable.
pub fn served_models(proxy: &ProxySettings) -> Option<BTreeSet<String>> {
    let key = format!("{}|{}", proxy.base_url, proxy.api_key);
    cached(&SERVED, PROBE_TTL, key, || probe_served(proxy))
}

fn probe_served(proxy: &ProxySettings) -> Option<BTreeSet<String>> {
    let url = format!("{}/v1/models", proxy.base_url);
    // The client key, when there is one: a proxy with a nonempty `api-keys`
    // list rejects an unauthenticated listing, and a rejected listing would
    // read as a proxy that serves nothing.
    let key = (!proxy.api_key.is_empty()).then_some(("x-api-key", proxy.api_key.as_str()));
    match crate::http::get(&url, key, PROBE_TIMEOUT_SECS) {
        Ok((200, body)) => parse_served(&body),
        _ => None,
    }
}

/// The model IDs out of the proxy's OpenAI-shaped `/v1/models` answer. Kept
/// pure for tests, and None rather than an empty set when the answer isn't
/// that shape — an empty listing is indistinguishable from one this can't
/// read, and both have to mean "don't narrow" rather than "nothing works".
fn parse_served(body: &str) -> Option<BTreeSet<String>> {
    let listing: serde_json::Value = serde_json::from_str(body).ok()?;
    let ids: BTreeSet<String> = listing["data"]
        .as_array()?
        .iter()
        .filter_map(|entry| entry["id"].as_str().map(str::to_owned))
        .collect();
    (!ids.is_empty()).then_some(ids)
}

fn probe(proxy: &ProxySettings, model: &str) -> AuthHealth {
    if proxy.management_key.is_empty() {
        // Any HTTP answer at all proves the proxy is there; whether a login
        // is installed can't be known without the management API. Nothing
        // went wrong, so there is no error to carry.
        let up = crate::http::get(&proxy.base_url, None, PROBE_TIMEOUT_SECS).is_ok();
        return unmanaged(up, None);
    }
    let url = format!("{}/v0/management/auth-files", proxy.base_url);
    let header = ("X-Management-Key", proxy.management_key.as_str());
    match crate::http::get(&url, Some(header), PROBE_TIMEOUT_SECS) {
        Ok((200, body)) => match serde_json::from_str(&body) {
            Ok(files) => health_from(&files, model),
            Err(_) => unmanaged(true, Some("the management API returned unexpected output")),
        },
        Ok((status, _)) => unmanaged(
            true,
            Some(&format!("the management API answered HTTP {status}")),
        ),
        Err(_) => unmanaged(false, Some("the proxy is unreachable")),
    }
}

/// Health when the management API said nothing usable — or was never asked,
/// there being no key for it: reachability is all that's known, so the
/// account is assumed fine and whatever went wrong is surfaced. An error on
/// an unreachable proxy is dropped, since "unreachable" is already the whole
/// of what the card has to say.
fn unmanaged(proxy_up: bool, error: Option<&str>) -> AuthHealth {
    AuthHealth {
        proxy_up,
        managed: false,
        connected: proxy_up,
        login: None,
        email: None,
        last_refresh: None,
        refresh_ok: true,
        success: None,
        failed: None,
        error: error.filter(|_| proxy_up).map(str::to_owned),
        auth_index: None,
    }
}

/// Distill the management API's auth-files listing into health. Kept pure
/// (JSON in, health out) so the parse is testable against captured fixtures.
fn health_from(files: &serde_json::Value, model: &str) -> AuthHealth {
    // Only logins for a routed provider can serve a turn, and of those that
    // aren't disabled, the first for the configured model's provider speaks
    // for the account — or failing that, the first at all: codemine
    // deployments hold a login or two, not a load-balanced pool.
    let wanted = route_of(model).map(|route| route.provider);
    let live: Vec<(&serde_json::Value, &Route, &str)> = files["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| !entry["disabled"].as_bool().unwrap_or(false))
        .filter_map(|entry| login_of(entry).map(|(route, login)| (entry, route, login)))
        .collect();
    let chosen = live
        .iter()
        .find(|(_, route, _)| Some(route.provider) == wanted)
        .or_else(|| live.first());
    let live = chosen.map(|(entry, _, _)| *entry);
    AuthHealth {
        proxy_up: true,
        managed: true,
        connected: live.is_some(),
        login: chosen.map(|(_, _, login)| (*login).to_owned()),
        email: live.and_then(|entry| entry["email"].as_str().map(String::from)),
        // last_refresh is null until the proxy's first refresh; the auth
        // file's mtime moves on every rotation, so it stands in.
        last_refresh: live.and_then(|entry| {
            ["last_refresh", "modtime"]
                .iter()
                .find_map(|key| entry[key].as_str().map(String::from))
        }),
        refresh_ok: live.is_some_and(|entry| {
            // "active" is the healthy status; unknown ones get the benefit
            // of the doubt so a proxy upgrade can't read as a dead login.
            !entry["unavailable"].as_bool().unwrap_or(false)
                && !matches!(
                    entry["status"].as_str().unwrap_or("active"),
                    "error" | "failed" | "expired" | "invalid"
                )
        }),
        success: live.and_then(|entry| entry["success"].as_u64()),
        failed: live.and_then(|entry| entry["failed"].as_u64()),
        error: None,
        auth_index: live.and_then(|entry| entry["auth_index"].as_str().map(String::from)),
    }
}

/// One of the subscription's usage windows: how much of it is spent, and
/// when it starts over.
#[derive(Clone, PartialEq, Debug, Serialize)]
pub struct UsageWindow {
    /// Percent of the window's allowance used, as Anthropic reports it.
    pub utilization: f64,
    /// RFC 3339, as Anthropic writes it; None while the window hasn't been
    /// drawn on and so has no reset to name.
    pub resets_at: Option<String>,
}

/// The subscription's rolling usage windows, for the bars on the proxy card.
#[derive(Clone, PartialEq, Debug, Serialize)]
pub struct Usage {
    pub five_hour: Option<UsageWindow>,
    pub seven_day: Option<UsageWindow>,
}

/// What the page's proxy card shows: the account's health, and with a
/// management key, how much of the subscription's usage windows is spent.
#[derive(Serialize)]
pub struct Card {
    #[serde(flatten)]
    pub health: AuthHealth,
    pub usage: Option<Usage>,
    /// Whether the login is one whose usage windows can be read at all, so
    /// the page can tell a failed reading from one that was never possible
    /// and say nothing about the latter.
    pub usage_tracked: bool,
}

/// The proxy card's reading. The usage windows are asked for only once the
/// health says there is a logged-in account to ask about, and one whose
/// provider reports them.
pub fn card(proxy: &ProxySettings, model: &str) -> Card {
    let health = health(proxy, model);
    let usage_tracked = usage_tracked(&health);
    let usage = match &health.auth_index {
        Some(auth_index) if usage_tracked => usage(proxy, auth_index),
        _ => None,
    };
    Card {
        health,
        usage,
        usage_tracked,
    }
}

/// Whether the account `health` describes has usage windows to read.
fn usage_tracked(health: &AuthHealth) -> bool {
    health.connected && health.login.as_deref() == Some(USAGE_LOGIN)
}

/// How long a usage reading stands. The windows are hours and days wide, and
/// each reading is a request to Anthropic made with the subscription's own
/// credential, so it is asked for far less often than the proxy's health —
/// and a failed one is not retried any sooner.
const USAGE_TTL: Duration = Duration::from_secs(5 * 60);

/// How long the proxy has to relay the usage request to Anthropic and back.
const USAGE_TIMEOUT_SECS: u64 = 10;

/// Where the subscription reports its usage windows, and the beta header the
/// OAuth endpoints are served under.
const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const OAUTH_BETA: &str = "oauth-2025-04-20";

static USAGE: Cached<Option<Usage>> = Mutex::new(None);

/// The subscription's usage windows, or None when they can't be read.
///
/// The proxy has no reading of its own for them; Anthropic does, for whoever
/// holds the account's OAuth token. That token never leaves the proxy, so
/// the proxy is asked to make the request itself: its management `api-call`
/// sends one with a credential it holds, named by `auth_index`, filled in
/// where the header says `$TOKEN$`.
fn usage(proxy: &ProxySettings, auth_index: &str) -> Option<Usage> {
    let key = format!(
        "{}|{}|{auth_index}",
        proxy.base_url, proxy.management_key
    );
    cached(&USAGE, USAGE_TTL, key, || probe_usage(proxy, auth_index))
}

fn probe_usage(proxy: &ProxySettings, auth_index: &str) -> Option<Usage> {
    let url = format!("{}/v0/management/api-call", proxy.base_url);
    let header = ("X-Management-Key", proxy.management_key.as_str());
    let call = serde_json::json!({
        "auth_index": auth_index,
        "method": "GET",
        "url": USAGE_URL,
        "header": {
            "Authorization": "Bearer $TOKEN$",
            "anthropic-beta": OAUTH_BETA,
        },
    });
    let answer = crate::http::send(
        reqwest::Method::POST,
        &url,
        Some(header),
        Some(&call),
        USAGE_TIMEOUT_SECS,
    );
    match answer {
        Ok((200, body)) => usage_from(&body),
        _ => None,
    }
}

/// The usage windows out of the proxy's answer to the `api-call`: an
/// envelope carrying Anthropic's status and its body as a string. Kept pure
/// for tests. None for anything but a 200 from Anthropic naming at least one
/// of the two windows, so the page shows no bars rather than empty ones.
fn usage_from(answer: &str) -> Option<Usage> {
    let envelope: serde_json::Value = serde_json::from_str(answer).ok()?;
    if envelope["status_code"].as_u64() != Some(200) {
        return None;
    }
    let body: serde_json::Value = match &envelope["body"] {
        serde_json::Value::String(text) => serde_json::from_str(text).ok()?,
        body => body.clone(),
    };
    let window = |name: &str| {
        Some(UsageWindow {
            utilization: body[name]["utilization"].as_f64()?,
            resets_at: body[name]["resets_at"].as_str().map(String::from),
        })
    };
    let usage = Usage {
        five_hour: window("five_hour"),
        seven_day: window("seven_day"),
    };
    (usage.five_hour.is_some() || usage.seven_day.is_some()).then_some(usage)
}

/// Which routed provider an auth-files entry logs into, and the login's own
/// name for it; None for a login no route covers. The listing covers every
/// provider the proxy holds; entries are recognized by an explicit provider
/// field (`provider`, `type`, `channel`) naming the login or opencode's
/// provider, or else by a file name (`id`, `name`) prefixed with either —
/// whichever this proxy version spells, since the same test answers for all
/// of them. The fields are read first: a file name is only a prefix, and an
/// address like `codex-fan@...` in some other login's name mustn't win.
fn login_of(entry: &serde_json::Value) -> Option<(&'static Route, &'static str)> {
    let names = |route: &'static Route| {
        route
            .logins
            .iter()
            .map(move |login| (*login, *login))
            .chain(std::iter::once((route.provider, route.logins[0])))
    };
    let lookup = |keys: &[&str], hit: fn(&str, &str) -> bool| {
        keys.iter().find_map(|key| {
            let value = entry[key].as_str()?.to_ascii_lowercase();
            ROUTES.iter().find_map(|route| {
                names(route)
                    .find(|(name, _)| hit(&value, name))
                    .map(|(_, login)| (route, login))
            })
        })
    };
    lookup(&["provider", "type", "channel"], |value, name| {
        value.contains(name)
    })
    .or_else(|| lookup(&["id", "name"], |value, name| value.starts_with(name)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both readings come out of one memo now, so what it promises has to
    /// hold for both: an answer stands for the TTL instead of making a
    /// blocking request per caller, and a change to the settings it was
    /// taken against retires it there and then — which is what gets a
    /// just-saved URL or key probed on the next tick rather than up to ten
    /// seconds later.
    #[test]
    fn a_probe_stands_until_the_settings_it_was_taken_for_move() {
        static SLOT: Cached<u32> = Mutex::new(None);
        let probes = std::cell::Cell::new(0);
        let probe = |answer: u32| {
            probes.set(probes.get() + 1);
            answer
        };

        assert_eq!(cached(&SLOT, PROBE_TTL, "a".into(), || probe(1)), 1);
        // The same settings inside the TTL: the stored answer, unasked.
        assert_eq!(cached(&SLOT, PROBE_TTL, "a".into(), || probe(2)), 1);
        assert_eq!(probes.get(), 1);
        // Edited settings: asked again however fresh the old answer is.
        assert_eq!(cached(&SLOT, PROBE_TTL, "b".into(), || probe(3)), 3);
        assert_eq!(cached(&SLOT, PROBE_TTL, "b".into(), || probe(4)), 3);
        assert_eq!(probes.get(), 2);
        // And an answer that has outlived its TTL is asked for again.
        assert_eq!(cached(&SLOT, Duration::ZERO, "b".into(), || probe(5)), 5);
        assert_eq!(probes.get(), 3);
    }

    /// The usage windows come back inside the proxy's `api-call` envelope,
    /// with Anthropic's own answer (the one provider that reports them) as a
    /// string in it.
    #[test]
    fn usage_is_read_out_of_the_api_call_envelope() {
        let anthropic = serde_json::json!({
            "five_hour": { "utilization": 42.0, "resets_at": "2026-11-28T19:00:00+00:00" },
            "seven_day": { "utilization": 7, "resets_at": null },
            "seven_day_opus": null,
        });
        let envelope = |status: u64, body: serde_json::Value| {
            serde_json::json!({ "status_code": status, "header": {}, "body": body }).to_string()
        };
        let usage = usage_from(&envelope(200, anthropic.to_string().into())).unwrap();
        assert_eq!(
            usage.five_hour,
            Some(UsageWindow {
                utilization: 42.0,
                resets_at: Some("2026-11-28T19:00:00+00:00".into()),
            })
        );
        // A window that hasn't been drawn on has nothing to reset.
        assert_eq!(
            usage.seven_day,
            Some(UsageWindow {
                utilization: 7.0,
                resets_at: None,
            })
        );
        // A body handed over as JSON rather than as a string reads the same.
        assert_eq!(usage_from(&envelope(200, anthropic.clone())), Some(usage));

        // One window alone is still worth a bar.
        let partial = serde_json::json!({ "five_hour": { "utilization": 1.5 } });
        let usage = usage_from(&envelope(200, partial)).unwrap();
        assert!(usage.five_hour.is_some() && usage.seven_day.is_none());

        // Anthropic refusing, an answer that names neither window, and
        // anything that isn't the envelope at all are all no reading.
        assert_eq!(usage_from(&envelope(401, anthropic)), None);
        assert_eq!(usage_from(&envelope(200, serde_json::json!({}))), None);
        assert_eq!(usage_from(&envelope(200, "not json".into())), None);
        assert_eq!(usage_from("<html>"), None);
    }

    /// The card is the health with the usage beside it, flat, so the page
    /// reads the account's fields where it always has; the proxy's handle on
    /// the credential stays on the server.
    #[test]
    fn the_card_carries_the_health_flat_and_keeps_the_auth_index_back() {
        let files = serde_json::json!({ "files": [{
            "id": "claude-user@example.com.json",
            "auth_index": "a1b2c3d4e5f67890",
            "status": "active",
        }]});
        let health = health_from(&files, "anthropic/claude-opus-5-5");
        assert_eq!(health.auth_index.as_deref(), Some("a1b2c3d4e5f67890"));
        let card = serde_json::to_value(Card {
            health,
            usage: Some(Usage {
                five_hour: None,
                seven_day: Some(UsageWindow {
                    utilization: 12.5,
                    resets_at: None,
                }),
            }),
            usage_tracked: true,
        })
        .unwrap();
        assert_eq!(card["connected"], true);
        assert_eq!(card["login"], "claude");
        assert_eq!(card["usage_tracked"], true);
        assert_eq!(card["usage"]["seven_day"]["utilization"], 12.5);
        assert!(card["usage"]["five_hour"].is_null());
        assert!(card.get("auth_index").is_none());
    }

    #[test]
    fn health_reads_a_live_claude_entry() {
        // Trimmed from a real CLIProxyAPI 7.3.2 auth-files response.
        let files = serde_json::json!({ "files": [{
            "account": "user@example.com",
            "account_type": "oauth",
            "disabled": false,
            "email": "user@example.com",
            "failed": 1,
            "id": "claude-user@example.com.json",
            "last_refresh": null,
            "modtime": "2026-09-29T22:13:47.616218931-05:00",
            "provider": "claude",
            "status": "active",
            "status_message": "",
            "success": 12,
            "type": "claude",
            "unavailable": false,
        }], "observed_at": "2026-09-30T03:13:13Z" });
        let health = health_from(&files, "anthropic/claude-opus-5-5");
        assert!(health.proxy_up && health.managed && health.connected);
        assert!(health.refresh_ok);
        assert_eq!(health.login.as_deref(), Some("claude"));
        assert_eq!(health.email.as_deref(), Some("user@example.com"));
        // A null last_refresh falls back to the auth file's mtime.
        assert_eq!(
            health.last_refresh.as_deref(),
            Some("2026-09-29T22:13:47.616218931-05:00")
        );
        assert_eq!((health.success, health.failed), (Some(12), Some(1)));
        assert_eq!(health.error, None);
    }

    #[test]
    fn health_without_routed_entries_is_disconnected() {
        for files in [
            serde_json::json!({ "files": [] }),
            serde_json::json!({}),
            // A login for a provider opencode isn't routed through the proxy
            // for can't serve a turn.
            serde_json::json!({ "files": [{ "id": "kimi-x.json", "type": "kimi" }] }),
            // A disabled credential doesn't count either.
            serde_json::json!({ "files": [{ "id": "claude-x.json", "disabled": true }] }),
        ] {
            let health = health_from(&files, "anthropic/claude-opus-5-5");
            assert!(health.proxy_up && health.managed);
            assert!(!health.connected, "{files}");
            assert!(!health.refresh_ok);
            assert_eq!(health.login, None);
        }
    }

    /// A proxy holding logins for several providers answers for the one the
    /// configured model runs on, and any routed login at all beats none —
    /// whether that login serves the model is the listing's question.
    #[test]
    fn health_speaks_for_the_configured_models_login() {
        let files = serde_json::json!({ "files": [
            { "id": "claude-a.json", "type": "claude", "email": "a@example.com" },
            { "id": "codex-b.json", "type": "codex", "email": "b@example.com" },
            { "id": "antigravity-c.json", "type": "antigravity", "email": "c@example.com" },
        ]});
        for (model, login, email) in [
            ("anthropic/claude-opus-5-5", "claude", "a@example.com"),
            ("openai/gpt-6-astra", "codex", "b@example.com"),
            ("google/gemini-4-argon", "antigravity", "c@example.com"),
            // Unconfigured, or not a routed provider: the first one.
            ("", "claude", "a@example.com"),
            ("opencode/big-pickle", "claude", "a@example.com"),
        ] {
            let health = health_from(&files, model);
            assert!(health.connected, "{model}");
            assert_eq!(health.login.as_deref(), Some(login), "{model}");
            assert_eq!(health.email.as_deref(), Some(email), "{model}");
        }

        let codex_only = serde_json::json!({ "files": [{ "id": "codex-b.json", "type": "codex" }] });
        let health = health_from(&codex_only, "anthropic/claude-opus-5-5");
        assert!(health.connected);
        assert_eq!(health.login.as_deref(), Some("codex"));
    }

    #[test]
    fn health_flags_a_failing_credential() {
        for entry in [
            serde_json::json!({ "id": "claude-x.json", "status": "error" }),
            serde_json::json!({ "id": "claude-x.json", "status": "active", "unavailable": true }),
        ] {
            let health = health_from(&serde_json::json!({ "files": [entry] }), "");
            assert!(health.connected);
            assert!(!health.refresh_ok);
        }

        // An unknown status is not treated as failure.
        let files = serde_json::json!({ "files": [{
            "id": "claude-x.json",
            "status": "cooling",
            "disabled": false,
        }]});
        assert!(health_from(&files, "").refresh_ok);
    }

    /// Every reading that stops short of the management API comes out of one
    /// place, so they can't drift: nothing is claimed about the account, the
    /// proxy is taken at its reachability, and an error is shown only when
    /// there is a reachable proxy for it to be about.
    #[test]
    fn an_unmanaged_reading_claims_nothing_about_the_account() {
        // No key configured: reachable and nothing went wrong.
        let keyless = unmanaged(true, None);
        assert!(keyless.proxy_up && keyless.connected && keyless.refresh_ok);
        assert!(!keyless.managed);
        assert_eq!(keyless.error, None);
        assert_eq!(keyless.email, None);
        assert_eq!((keyless.success, keyless.failed), (None, None));

        // A key that got a useless answer: the reason shows on the card.
        let refused = unmanaged(true, Some("the management API answered HTTP 401"));
        assert_eq!(
            refused.error.as_deref(),
            Some("the management API answered HTTP 401")
        );

        // Nothing there at all: "unreachable" is the whole story, so the
        // card isn't given a second line saying the same thing.
        let down = unmanaged(false, Some("the proxy is unreachable"));
        assert!(!down.proxy_up && !down.connected);
        assert_eq!(down.error, None);
    }

    #[test]
    fn served_models_are_read_from_the_listing() {
        // Trimmed from a real CLIProxyAPI /v1/models answer.
        let listing = r#"{"data":[
            {"created":1759276800,"id":"claude-haiku-4-5-20251001","object":"model","owned_by":"anthropic"},
            {"created":1770318000,"id":"claude-opus-4-6","object":"model","owned_by":"anthropic"}
        ],"object":"list"}"#;
        assert_eq!(
            parse_served(listing),
            Some(
                ["claude-haiku-4-5-20251001", "claude-opus-4-6"]
                    .map(String::from)
                    .into()
            )
        );
        // Nothing to narrow by is not the same as nothing being servable, so
        // an unreadable or empty answer has to read as "don't narrow".
        for body in [r#"{"data":[]}"#, "{}", r#"{"data":"soon"}"#, "<html>", ""] {
            assert_eq!(parse_served(body), None, "{body}");
        }
    }

    #[test]
    fn only_the_proxys_own_providers_are_held_to_its_listing() {
        let served = ["claude-sonnet-4-5-20250929", "gpt-6-astra", "gemini-4-argon"]
            .map(String::from)
            .into();
        assert!(servable("anthropic/claude-sonnet-4-5-20250929", &served));
        assert!(servable("openai/gpt-6-astra", &served));
        assert!(servable("google/gemini-4-argon", &served));
        // opencode offers the undated alias; the proxy answers for it only
        // under the dated ID, and a turn on it dies instantly.
        assert!(!servable("anthropic/claude-sonnet-4-5", &served));
        // A routed provider's model the proxy holds no login for.
        assert!(!servable("openai/gpt-5", &served));
        assert!(!servable("google/gemini-2.5-pro", &served));
        // Every other provider resolves through opencode's own auth, so the
        // proxy's listing says nothing about it.
        assert!(servable("opencode/big-pickle", &served));
        assert!(servable("no-slash", &served));
    }

    #[test]
    fn an_unservable_model_is_blamed_on_the_model_not_the_login() {
        let healthy = AuthHealth {
            proxy_up: true,
            managed: true,
            connected: true,
            login: Some("claude".into()),
            email: None,
            last_refresh: None,
            refresh_ok: true,
            success: None,
            failed: None,
            error: None,
            auth_index: None,
        };
        let served: BTreeSet<String> = ["claude-sonnet-4-5-20250929"].map(String::from).into();

        let problem = blocking(
            "http://127.0.0.1:8317",
            "anthropic/claude-sonnet-4-5",
            &healthy,
            Some(&served),
        )
        .expect("a model the proxy won't answer for blocks turns");
        // The field is what the page marks: this is fixed in the model
        // selector, not by redoing the proxy login.
        assert_eq!(problem.field, "s-model");
        assert!(
            problem.message.contains("anthropic/claude-sonnet-4-5"),
            "{}",
            problem.message
        );

        // A model it does serve is no problem, and neither is a proxy whose
        // listing couldn't be read.
        assert!(
            blocking(
                "http://127.0.0.1:8317",
                "anthropic/claude-sonnet-4-5-20250929",
                &healthy,
                Some(&served),
            )
            .is_none()
        );
        assert!(
            blocking(
                "http://127.0.0.1:8317",
                "anthropic/claude-sonnet-4-5",
                &healthy,
                None,
            )
            .is_none()
        );

        // An unreachable proxy or a missing login still answers for itself,
        // and does so before the model is looked at.
        let down = AuthHealth {
            proxy_up: false,
            ..healthy.clone()
        };
        assert_eq!(
            blocking("http://nope:1", "anthropic/claude-sonnet-4-5", &down, None)
                .unwrap()
                .field,
            "proxy-card"
        );
        let logged_out = AuthHealth {
            connected: false,
            ..healthy.clone()
        };
        assert_eq!(
            blocking(
                "http://127.0.0.1:8317",
                "anthropic/claude-sonnet-4-5",
                &logged_out,
                Some(&served),
            )
            .unwrap()
            .field,
            "proxy-card"
        );
    }

    #[test]
    fn logins_are_recognized_by_field_or_name() {
        for (entry, provider, login) in [
            (serde_json::json!({ "provider": "claude" }), "anthropic", "claude"),
            (serde_json::json!({ "type": "claude" }), "anthropic", "claude"),
            (serde_json::json!({ "channel": "anthropic" }), "anthropic", "claude"),
            (serde_json::json!({ "id": "claude-user@example.com.json" }), "anthropic", "claude"),
            (serde_json::json!({ "name": "anthropic-main.json" }), "anthropic", "claude"),
            (serde_json::json!({ "type": "codex" }), "openai", "codex"),
            (serde_json::json!({ "id": "codex-user@example.com-pro.json" }), "openai", "codex"),
            (serde_json::json!({ "provider": "antigravity" }), "google", "antigravity"),
            (serde_json::json!({ "type": "gemini-cli" }), "google", "gemini"),
            (serde_json::json!({ "id": "vertex-project.json" }), "google", "vertex"),
            // The field wins over a file name that happens to start with
            // another login's name.
            (
                serde_json::json!({ "id": "codex-fan@example.com.json", "type": "claude" }),
                "anthropic",
                "claude",
            ),
        ] {
            let (route, found) = login_of(&entry).unwrap_or_else(|| panic!("{entry}"));
            assert_eq!((route.provider, found), (provider, login), "{entry}");
        }
        for entry in [
            serde_json::json!({ "type": "kimi" }),
            serde_json::json!({ "id": "xai-user.json" }),
            // A file name only counts as a prefix.
            serde_json::json!({ "id": "user-claude.json" }),
            serde_json::json!({}),
        ] {
            assert!(login_of(&entry).is_none(), "{entry}");
        }
    }

    /// Usage windows are Claude's alone to report, so another provider's
    /// login reads as one without them rather than as a failed reading.
    #[test]
    fn only_a_claude_login_has_usage_to_read() {
        let files = |kind: &str| {
            serde_json::json!({ "files": [{ "id": format!("{kind}-x.json"), "type": kind }] })
        };
        assert!(usage_tracked(&health_from(&files("claude"), "")));
        assert!(!usage_tracked(&health_from(&files("codex"), "")));
        assert!(!usage_tracked(&health_from(&files("antigravity"), "")));
        // Unmanaged: there is no login to ask about at all.
        assert!(!usage_tracked(&unmanaged(true, None)));
        // And a disabled Claude login is no login.
        let disabled = serde_json::json!({ "files": [{ "type": "claude", "disabled": true }] });
        assert!(!usage_tracked(&health_from(&disabled, "")));
    }

    /// The table is what both opencode's config and the page's model
    /// selector are built from; each provider in it has to be reachable.
    #[test]
    fn every_route_names_a_provider_a_path_and_a_login() {
        for route in &ROUTES {
            assert!(!route.provider.contains('/'), "{}", route.provider);
            assert!(route.path.starts_with('/'), "{}", route.path);
            assert!(!route.logins.is_empty(), "{}", route.provider);
        }
        assert_eq!(providers(), ["anthropic", "openai", "google"]);
    }
}
