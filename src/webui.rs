//! The always-on web UI: one background thread running axum on a
//! current-thread tokio runtime. Serves the status page, the event stream it
//! updates from, and the settings API the runner is configured through.
//!
//! The UI is unauthenticated and binds 0.0.0.0 by default, so everything
//! here — settings, forge tokens, the proxy keys — is writable by
//! anyone who can reach the port. Tokens never travel back to the browser,
//! but the bind address should still be a loopback or trusted network.

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use serde_json::json;
use tokio_stream::wrappers::ReceiverStream;

use crate::config::ForgeKind;
use crate::deliveries::Deliveries;
use crate::events::{Focus, Pending, Request, SharedPending};
use crate::settings::{Settings, SharedSettings};
use crate::status::{Activity, Shared, Status, epoch_now};

/// How often the live log tail is re-read and the host details refreshed.
/// Status updates are pushed the moment they happen; a log file growing or a
/// temperature moving signals nothing, so they need a timer.
const LOG_INTERVAL: Duration = Duration::from_secs(2);

/// How much of a log the live view shows. The page keeps the same window, so
/// a reader who joins mid-turn and one who has been watching since it started
/// see the same thing.
const LOG_WINDOW: u64 = 16 * 1024;

static INDEX_HTML: &str = include_str!("webui.html");

#[derive(Clone)]
struct AppState {
    status: Shared,
    settings: SharedSettings,
    /// Where a requested turn is queued for the turn runner, and what the
    /// page's queued rows are read from.
    pending: SharedPending,
    /// What turns delivered, for the turn rows' links.
    deliveries: Arc<Deliveries>,
    /// The workspace root: the disk figures in the host details describe the
    /// filesystem it sits on, and the commit signing key lives under it.
    workspace: PathBuf,
}

/// Bind and serve on a background thread. Binding happens synchronously so a
/// bad address fails startup instead of silently serving nothing; the bound
/// address is returned for logging.
pub fn spawn(
    addr: SocketAddr,
    status: Shared,
    settings: SharedSettings,
    pending: SharedPending,
    deliveries: Arc<Deliveries>,
    workspace: PathBuf,
) -> Result<SocketAddr> {
    let listener = std::net::TcpListener::bind(addr)
        .with_context(|| format!("failed to bind webui on {addr}"))?;
    let local = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    std::thread::Builder::new()
        .name("webui".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                // Time as well as IO: the event stream sleeps between log
                // reads and its keep-alive runs on a timer.
                .enable_all()
                .build()
                .expect("failed to build webui runtime");
            runtime
                .block_on(serve(
                    listener,
                    AppState {
                        status,
                        settings,
                        pending,
                        deliveries,
                        workspace,
                    },
                ))
                .expect("webui server failed");
        })?;
    Ok(local)
}

async fn serve(listener: std::net::TcpListener, state: AppState) -> Result<()> {
    let app = axum::Router::new()
        .route("/", get(index))
        .route("/emblem.svg", get(emblem))
        .route("/favicon.svg", get(favicon))
        .route("/api/status", get(api_status))
        .route("/api/turns/{id}/log", get(api_turn_log))
        .route("/api/events", get(api_events))
        .route("/api/settings", get(api_settings).put(api_put_settings))
        .route("/api/paused", axum::routing::put(api_put_paused))
        .route("/api/cancel", axum::routing::post(api_post_cancel))
        .route("/api/run", axum::routing::post(api_post_run))
        .route("/api/unqueue", axum::routing::post(api_post_unqueue))
        .route("/api/notes", axum::routing::delete(api_delete_notes))
        .route("/api/options", get(api_options))
        .route("/api/repos", get(api_repos))
        .with_state(state);
    let listener = tokio::net::TcpListener::from_std(listener)?;
    axum::serve(listener, app).await?;
    Ok(())
}

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

/// The codemine emblem the page shows in place of a textual title.
async fn emblem() -> Response {
    svg(&crate::emblem::SVG)
}

/// The emblem's icon alone, as the tab favicon.
async fn favicon() -> Response {
    svg(&crate::emblem::ICON)
}

fn svg(body: &'static str) -> Response {
    ([(axum::http::header::CONTENT_TYPE, "image/svg+xml")], body).into_response()
}

/// An API refusal: the status with the reason as `{"error": …}`, which is
/// the one shape the page knows how to show.
fn error(status: StatusCode, reason: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "error": reason.to_string() }))).into_response()
}

/// The whole status, turn list included: nothing polls this, so the one-off
/// cost of the history is worth paying to keep the endpoint a complete view
/// of the state. The event stream is where the two are kept apart.
async fn api_status(State(state): State<AppState>) -> impl IntoResponse {
    let status = stamped(&status_json(&state.status, &state.pending));
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        with_member(&status, "turns", &turns_json(&state.status)),
    )
}

/// One finished turn's full log, identified by the turn's id. Served raw,
/// ANSI escapes and all; the page renders them.
async fn api_turn_log(State(state): State<AppState>, Path(id): Path<u64>) -> Response {
    let path = state
        .status
        .lock()
        .turns
        .iter()
        .find(|record| record.id == id)
        .map(|record| record.log_path.clone());
    let Some(path) = path else {
        return (StatusCode::NOT_FOUND, "no such turn").into_response();
    };
    match std::fs::read(&path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned().into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "the turn's log is gone").into_response(),
    }
}

/// Push state to the page so it never has to poll: a `status` event on every
/// change to the shared state, a `turns` event whenever a turn joins or
/// leaves the history, a `deliveries` event when what became of a turn's PRs
/// and issues moves (each one's state, by the `forge:repo:kind:number` key
/// the page builds from a turn row), a `log` or `log-append` event whenever
/// the tail moves, and `proxy`, `forge` and `host` events as those readings
/// drift. All carry JSON, which keeps a log line's own newlines and carriage
/// returns out of the SSE framing.
async fn api_events(State(state): State<AppState>) -> impl IntoResponse {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    tokio::spawn(pump(state, tx));
    Sse::new(ReceiverStream::new(rx)).keep_alive(KeepAlive::default())
}

type Events = tokio::sync::mpsc::Sender<Result<Event, Infallible>>;

/// Feed one page's event stream until it hangs up, which is the only way
/// this returns.
async fn pump(state: AppState, tx: Events) -> Option<()> {
    let mut changes = state.status.subscribe();
    // All start as None so the first pass always sends a full snapshot,
    // even when the log tail is legitimately empty.
    let (mut sent_status, mut sent_proxy, mut sent_forge) = (None, None, None);
    // The newest turn's id, or None for an empty list, once sent.
    let mut sent_turns: Option<Option<u64>> = None;
    let mut sent_deliveries: Option<u64> = None;
    let mut log_cursor = None;
    #[cfg(feature = "hostinfo")]
    let mut sent_host = None;
    loop {
        // Status is compared without the server timestamp, which moves on
        // its own and would make every state look new, but sent with it;
        // the host and proxy events compare and send the same JSON. The
        // log carries its own memory of what the page has been told, so
        // it can send what was appended rather than the window again.
        let snapshot = status_json(&state.status, &state.pending);
        let status = stamped(&snapshot);
        let log = log_update(&state.status, &mut log_cursor);
        #[cfg(feature = "hostinfo")]
        let host = serde_json::to_string(&crate::host::snapshot(&state.workspace))
            .unwrap_or_else(|_| "{}".into());
        // Re-derived each tick, like the host snapshot: the main loop is
        // inside a turn for hours at a time, so proxy health can't ride
        // the status it owns. The probes make blocking requests (behind
        // their caches), so they run off this current-thread runtime.
        let settings = state.settings.snapshot().0;
        // The forge's reachability, for the dot on its card. Never
        // blocks: the probe runs on a thread of its own.
        let forge = serde_json::to_string(&crate::identity::health(&settings))
            .unwrap_or_else(|_| "{}".into());
        let (proxy_settings, provider) = (settings.proxy, settings.provider);
        let proxy = tokio::task::spawn_blocking(move || {
            serde_json::to_string(&crate::proxy::card(&proxy_settings, &provider))
                .unwrap_or_else(|_| "null".into())
        })
        .await
        .unwrap_or_else(|_| "null".into());
        // The history rides an event of its own so a status that only
        // moved its token sample doesn't drag 44 KB of finished turns
        // along with it, and goes out ahead of the status so the page's
        // first status event already has rows to render beside it. The
        // newest turn's id is what decides whether to send, rather than
        // the JSON the others compare: building those 44 KB every tick
        // just to find them unchanged is the cost this is here to avoid.
        // A turn joins the list at the front and ids never repeat, across
        // restarts included (`turn::next_id`), so the front id moves exactly
        // when the list does; ageing out only trims the back.
        let revision = state.status.lock().turns.front().map(|turn| turn.id);
        if sent_turns != Some(revision) {
            send(&tx, "turns", &turns_json(&state.status)).await?;
            sent_turns = Some(revision);
        }
        // Likewise what turns delivered, which moves when a turn ends
        // or an hourly recheck finds a PR merged or closed.
        let revision = state.deliveries.revision();
        if sent_deliveries != Some(revision) {
            let states =
                serde_json::to_string(&state.deliveries.view()).unwrap_or_else(|_| "{}".into());
            send(&tx, "deliveries", &states).await?;
            sent_deliveries = Some(revision);
        }
        #[cfg_attr(not(feature = "hostinfo"), allow(unused_mut))]
        let mut channels = vec![
            ("status", &snapshot, &status, &mut sent_status),
            ("proxy", &proxy, &proxy, &mut sent_proxy),
            ("forge", &forge, &forge, &mut sent_forge),
        ];
        #[cfg(feature = "hostinfo")]
        channels.push(("host", &host, &host, &mut sent_host));
        for (name, key, payload, sent) in channels {
            if sent.as_ref() == Some(key) {
                continue;
            }
            send(&tx, name, payload).await?;
            *sent = Some(key.clone());
        }
        if let Some((name, text)) = log {
            let data = serde_json::to_string(&text).unwrap_or_else(|_| "\"\"".into());
            send(&tx, name, &data).await?;
        }
        // Wake on the next state change, or on the log timer.
        tokio::select! {
            _ = changes.changed() => {}
            _ = tokio::time::sleep(LOG_INTERVAL) => {}
        }
    }
}

/// Queue one event; None means the page hung up and the stream is done.
async fn send(tx: &Events, name: &str, data: &str) -> Option<()> {
    tx.send(Ok(Event::default().event(name).data(data)))
        .await
        .ok()
}

/// The status as JSON, which is what both its readers start from: the event
/// stream compares it to tell a real change from the clock ticking, and
/// `stamped` turns it into what the page consumes. The finished-turn list is
/// not in it — see [`turns_json`]. What is waiting for a turn is, read
/// straight off the queues the turn runner takes it from, so the page can
/// list what is coming next: `requested` is the pairs asked for by name, from
/// the page or a forge comment, and `notified` the repositories the watcher
/// saw a notification land on, whose task is settled only when the turn
/// starts. The chooser's own queue is a member of `/api/status` and the
/// stream alike, `picked`, each with the reason it gave.
fn status_json(status: &Shared, pending: &Pending) -> String {
    let json = serde_json::to_string(&*status.lock()).unwrap_or_else(|_| "{}".into());
    let requested = serde_json::to_string(&pending.requests()).unwrap_or_else(|_| "[]".into());
    let notified: Vec<_> = pending
        .activity()
        .into_iter()
        .map(|(kind, repo)| json!({ "forge": kind, "repo": repo }))
        .collect();
    let notified = serde_json::Value::from(notified).to_string();
    let (kind, turns) = pending.all_picked();
    let picked: Vec<_> = turns
        .into_iter()
        .map(|turn| {
            json!({ "forge": kind, "repo": turn.repo, "task": turn.task, "picked": true,
                    "why": turn.why })
        })
        .collect();
    let picked = serde_json::Value::from(picked).to_string();
    let json = with_member(&json, "picked", &picked);
    let json = with_member(&json, "notified", &notified);
    with_member(&json, "requested", &requested)
}

/// The finished turns as JSON, serialized apart from the status they live in.
///
/// The list is almost the whole of a status's bytes — 200 records is 44 KB
/// against 0.6 KB for every other field together — and it moves only when a
/// turn finishes, perhaps three times an hour. The rest of the status moves
/// every few seconds for the whole of a running turn, because the token
/// sample lands on it, and the stream used to answer each of those samples
/// with the entire history again: a minute of a running turn pushed 538 KB
/// to every open page, 31 MB an hour, for the dozen token counts that had
/// actually changed.
fn turns_json(status: &Shared) -> String {
    serde_json::to_string(&status.lock().turns).unwrap_or_else(|_| "[]".into())
}

/// The status as the page consumes it, stamped with server time so elapsed
/// and remaining are computed without trusting the browser clock.
fn stamped(status: &str) -> String {
    with_member(status, "now", &epoch_now().to_string())
}

/// One more member spliced onto the front of a serialized object's own, the
/// way the server stamp, the queues and the turn list reach the page's view
/// of a status.
///
/// Spliced rather than serialized alongside the status, because both of its
/// callers want the status more than one way — the event stream with the
/// stamp to send and without it to compare, `/api/status` with the turn list
/// the stream carries separately — and each is just one more member of the
/// object a status already serializes as. Building those copies through a
/// `serde_json::Value` instead cost a second full serialization plus the
/// whole value tree, which on a runner with a few hundred turns behind it
/// was the most expensive thing on the stream's tick.
///
/// Anything that isn't an object is passed through untouched: there is
/// nothing to splice into, and a half-object would be worse than a status
/// without a clock on it.
fn with_member(object: &str, name: &str, value: &str) -> String {
    let Some(fields) = object.strip_prefix('{') else {
        return object.to_owned();
    };
    // A status always has fields, but an empty object would otherwise come
    // back with a trailing comma in it.
    let separator = if fields.starts_with('}') { "" } else { "," };
    format!("{{\"{name}\":{value}{separator}{fields}")
}

/// How far the page has been told the log goes, so the next tick can send
/// what was added instead of the whole window again.
enum LogCursor {
    /// Tailing a running turn's log: which file, and the offset the page has
    /// been sent everything up to.
    Live { path: PathBuf, offset: u64 },
    /// No turn running: the stored tail, as it was last sent.
    Idle(String),
}

/// What to tell the page about the log on this tick, as the SSE event name
/// and payload, or None when there is nothing to say: `log` is the whole
/// window, which the page shows instead of what it had, and `log-append` is
/// what was appended since the last tick, which it adds to the end.
///
/// A log only ever grows while the turn that owns it runs, so resending the
/// whole window every two seconds sent the same sixteen kilobytes over and
/// over for the handful of bytes the agent had actually written. Only the
/// new bytes go now, and the window is restated solely when the page cannot
/// append to what it has: the first tick of a stream, a turn starting or
/// ending, a log replaced by the next turn's, or one that shrank.
fn log_update(status: &Shared, cursor: &mut Option<LogCursor>) -> Option<(&'static str, String)> {
    // The running turn's log file if there is one, and the last finished
    // turn's stored tail to fall back on when there isn't (or when the file
    // can't be opened).
    let (log_path, fallback) = {
        let status = status.lock();
        let path = match &status.activity {
            Activity::Running { log_path, .. } => Some(log_path.clone()),
            _ => None,
        };
        (path, status.log_tail.clone())
    };
    let open = log_path.and_then(|path| {
        let file = std::fs::File::open(&path).ok()?;
        let len = file.metadata().ok()?.len();
        Some((path, file, len))
    });
    let Some((path, mut file, len)) = open else {
        // Nothing running: the idle page shows the last turn's stored tail,
        // restated only when it changes.
        if matches!(cursor, Some(LogCursor::Idle(sent)) if *sent == fallback) {
            return None;
        }
        *cursor = Some(LogCursor::Idle(fallback.clone()));
        return Some(("log", fallback));
    };
    // Appending is only possible against this very file, read no further
    // than it now reaches, and only while what was added still fits in the
    // window — a turn that dumped more than that in one tick would have
    // every byte of the overflow trimmed off the page the moment it landed,
    // so the window itself is the cheaper thing to send. Anything else and
    // the page starts over.
    let appendable = match cursor {
        Some(LogCursor::Live { path: seen, offset }) => {
            (*seen == path && *offset <= len && len - *offset <= LOG_WINDOW).then_some(*offset)
        }
        _ => None,
    };
    // Either way the page is sent what lies past an offset, and told it has
    // everything up to where that read stopped — not up to the length taken
    // above, which bytes written since would have the next tick send twice.
    let (name, from) = match appendable {
        Some(offset) if offset == len => return None,
        Some(offset) => ("log-append", offset),
        None => ("log", len.saturating_sub(LOG_WINDOW)),
    };
    let (text, reached) = appended(&mut file, from).ok()?;
    // An append that produced nothing usable (a lone continuation byte
    // mid-write) leaves the cursor where it was for the next tick; a window
    // is restated even when empty, so the page drops what it had.
    if name == "log-append" && text.is_empty() {
        return None;
    }
    *cursor = Some(LogCursor::Live {
        path,
        offset: reached,
    });
    Some((name, text))
}

/// The text appended to `file` past `offset`, and the offset it was read up
/// to. A tick can land in the middle of a multi-byte character the agent is
/// still writing, so an incomplete one at the end is left behind for the
/// next read rather than decoded into a replacement character the page would
/// then be stuck with.
fn appended(file: &mut std::fs::File, offset: u64) -> std::io::Result<(String, u64)> {
    use std::io::{Read, Seek, SeekFrom};

    file.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    let consumed = match std::str::from_utf8(&buf) {
        Ok(_) => buf.len(),
        // `error_len` is None only for a sequence cut short by the end of
        // the buffer, which is the half-written character; anything else is
        // a byte the log will never make valid (or a window that starts
        // mid-character), decoded lossily.
        Err(err) if err.error_len().is_none() => err.valid_up_to(),
        Err(_) => buf.len(),
    };
    buf.truncate(consumed);
    Ok((
        String::from_utf8_lossy(&buf).into_owned(),
        offset + consumed as u64,
    ))
}

/// The choices the settings form renders: the providers routed through the
/// proxy, each with the models to pick from, best first (the ones in
/// `ranking.txt` out of an `opencode models` listing fetched once and cached,
/// narrowed to what the proxy serves), the efforts those have between them,
/// and the two its turns run on when none is picked, or why there are none;
/// every effort there is, lowest first; and the tasks, which come from the
/// embedded sweep command so the per-repository toggles can't drift from the
/// prompt.
async fn api_options(State(state): State<AppState>) -> Json<serde_json::Value> {
    let proxy = state.settings.snapshot().0.proxy;
    // A cache miss shells out to opencode, and the narrowing makes a blocking
    // request to the proxy; keep both off the current-thread runtime so status
    // polling stays responsive meanwhile.
    let offered = tokio::task::spawn_blocking(move || crate::config::models(&proxy))
        .await
        .unwrap_or_default();
    let providers: Vec<serde_json::Value> = crate::proxy::providers()
        .into_iter()
        .map(
            |provider| match crate::models::resolve(
                provider,
                &Default::default(),
                &offered,
                &Default::default(),
            ) {
                Ok(models) => json!({
                    "id": provider,
                    "models": {
                        "greater": models.greater.model,
                        "lesser": models.lesser.model,
                    },
                    "choices": crate::models::choices(provider, &offered),
                    "efforts": crate::models::efforts(provider, &offered),
                }),
                Err(reason) => json!({ "id": provider, "unavailable": reason }),
            },
        )
        .collect();
    Json(json!({
        "providers": providers,
        "efforts": crate::models::EFFORTS,
        "tasks": crate::prompts::tasks(),
    }))
}

/// The settings with tokens redacted to a `token_set` flag; tokens are
/// write-only and never leave the server.
async fn api_settings(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(settings_view(&state.settings.snapshot().0, &state.workspace))
}

/// The settings as the page gets them: secrets redacted, and while signing
/// is on, the public key to register on the forge under `signing_key` — or
/// why there is none. Asked for here rather than left to the main loop, which
/// may be hours into a turn, so the key shows the moment signing is turned
/// on; the generation is shared, so both end up with the same key.
fn settings_view(settings: &Settings, workspace: &std::path::Path) -> serde_json::Value {
    let mut value = settings.redacted();
    if settings.sign_commits {
        value["signing_key"] = match crate::signing::ensure_key(workspace) {
            Ok(public) => json!({ "public": public }),
            Err(err) => json!({ "error": format!("{err:#}") }),
        };
    }
    value
}

/// Replace the settings. An empty or absent secret (forge token, proxy key)
/// keeps the stored one; a nonempty one overwrites it.
async fn api_put_settings(
    State(state): State<AppState>,
    Json(incoming): Json<Settings>,
) -> Response {
    let before = state.settings.snapshot().0.proxy;
    match state
        .settings
        .update(|settings| settings.apply_update(incoming))
    {
        Ok(()) => {
            let (settings, _) = state.settings.snapshot();
            // A changed proxy target rewires opencode's provider config and
            // refetches the model listing against it, off the request path
            // like the startup warmup. This must happen here rather than at
            // the next turn boundary: with no models listed the settings
            // can't even become runnable.
            if (&settings.proxy.base_url, &settings.proxy.api_key)
                != (&before.base_url, &before.api_key)
            {
                let proxy = settings.proxy.clone();
                std::thread::Builder::new()
                    .name("provider".into())
                    .spawn(move || {
                        if let Err(err) = crate::prompts::install_provider(
                            &crate::prompts::opencode_config_dir(),
                            &proxy,
                        ) {
                            tracing::error!("failed to update opencode's provider config: {err:#}");
                            return;
                        }
                        crate::config::invalidate_models();
                        drop(crate::config::models(&proxy));
                    })
                    .ok();
            }
            // The main loop is inside a turn for hours at a time, so the new
            // limit has to land now rather than at the next turn boundary,
            // for the page to show it against the completions on record.
            // This is the loop's own window, so it needs nothing else.
            Status::update(&state.status, |s| {
                s.allowance.set_limit(settings.rate_limit)
            });
            Json(settings_view(&settings, &state.workspace)).into_response()
        }
        Err(err) => error(StatusCode::UNPROCESSABLE_ENTITY, format!("{err:#}")),
    }
}

#[derive(serde::Deserialize)]
struct Paused {
    paused: bool,
}

/// Pause or resume the runner. Paused, the running turn (if any) is left to
/// finish and no turn starts after it — drawn, queued from the page, or asked
/// for from the forge — until it is resumed; the queues keep what arrives
/// meanwhile. The main loop reads the flag before every pass and within a
/// second of it changing. The state is not persisted, so a restart always
/// starts running.
async fn api_put_paused(State(state): State<AppState>, Json(incoming): Json<Paused>) -> Response {
    let was = Status::update(&state.status, |s| {
        std::mem::replace(&mut s.paused, incoming.paused)
    });
    match (was, incoming.paused) {
        (false, true) => tracing::info!("paused from the web UI; no new turns will start"),
        (true, false) => tracing::info!("resumed from the web UI"),
        _ => {}
    }
    Json(json!({ "paused": incoming.paused })).into_response()
}

/// Cancel the running turn and move on to the next: the flag is picked up at
/// the turn runner's next wait hop (within seconds), which kills the agent's
/// process tree, records the turn as canceled, and skips the between-turn
/// sleep.
async fn api_post_cancel(State(state): State<AppState>) -> Response {
    let mut status = state.status.lock();
    let Activity::Running {
        cancel_requested, ..
    } = &mut status.activity
    else {
        return error(StatusCode::CONFLICT, "no turn is running");
    };
    *cancel_requested = true;
    Json(json!({ "canceled": true })).into_response()
}

#[derive(serde::Deserialize)]
struct RunNow {
    task: String,
    repo: String,
}

/// Queue one named (task, repository) pair as the next turn; the page's
/// tasks dialog asks through here. The task must
/// be one the runner defines and the repository one the settings enable on
/// the configured forge; the task needn't be ticked for it, so a new task
/// can be tried before it is turned on. Nothing is probed here: whether the
/// forge still lists the repository and whether the task's precondition
/// holds are the turn runner's to check when it takes the request, which it
/// does as soon as the running turn (if any) is over and the rate limit has
/// room — the schedule's window does not hold it.
async fn api_post_run(State(state): State<AppState>, Json(incoming): Json<RunNow>) -> Response {
    let Some(task) = crate::prompts::task(&incoming.task) else {
        return error(
            StatusCode::BAD_REQUEST,
            format!("no task is called {}", incoming.task),
        );
    };
    let (settings, _) = state.settings.snapshot();
    let Some(forge) = settings.runtime_forge() else {
        return error(
            StatusCode::CONFLICT,
            format!("{} is not configured", settings.forge.kind.name()),
        );
    };
    if !forge.repos.contains_key(&incoming.repo) {
        return error(
            StatusCode::NOT_FOUND,
            format!(
                "{} is not an enabled {} repository",
                incoming.repo,
                forge.kind.name()
            ),
        );
    }
    tracing::info!(
        "run now: {} on {} queued from the web UI",
        incoming.task,
        incoming.repo
    );
    state.pending.request(Request {
        kind: forge.kind,
        repo: incoming.repo,
        task: &task.slug,
        focus: None,
    });
    // Nothing on the status moved, but the page's view of the queue did:
    // wake the event stream rather than leave it to the next tick.
    Status::update(&state.status, |_| ());
    Json(json!({ "requested": state.pending.requests() })).into_response()
}

/// One of the page's queued rows, as the status listed it: a pair asked for
/// by name (with the comment that asked, if one did), a pair the chooser
/// `picked`, or with no task a repository a forge notification landed on.
#[derive(serde::Deserialize)]
struct Queued {
    forge: ForgeKind,
    repo: String,
    #[serde(default)]
    task: Option<String>,
    #[serde(default)]
    focus: Option<Focus>,
    #[serde(default)]
    picked: bool,
}

/// Take a waiting turn off the queue: the cancel on a queued row. A pair
/// asked for by name is simply dropped, and so is one the chooser picked,
/// which is told of it the next time it is asked. A repository queued by a forge
/// notification is only a wake-up call for the chooser, which would be shown
/// the same unread threads at the next pass, so those are marked read as well —
/// that is what keeps the turn from happening. A turn the runner has already
/// taken is not waiting any more, and has the running row's cancel instead.
async fn api_post_unqueue(State(state): State<AppState>, Json(incoming): Json<Queued>) -> Response {
    let Queued {
        forge: kind,
        repo,
        task,
        focus,
        picked,
    } = incoming;
    let gone = || error(StatusCode::NOT_FOUND, "that turn is not waiting any more");
    let read = match task {
        Some(task) => {
            let pending = &state.pending;
            let waiting = match picked {
                true => pending.cancel_picked(kind, &repo, &task, epoch_now()),
                false => pending.cancel_request(kind, &repo, &task, focus.as_ref()),
            };
            if !waiting {
                return gone();
            }
            tracing::info!("{task} on {repo} taken off the queue from the web UI");
            None
        }
        None => {
            if !state.pending.cancel_activity(kind, &repo) {
                return gone();
            }
            // The forge may have been switched since the entry was queued;
            // then there is nowhere to mark anything, and nothing that would
            // draw the turn either.
            let forge = state
                .settings
                .snapshot()
                .0
                .runtime_forge()
                .filter(|forge| forge.kind == kind);
            let read = match forge {
                Some(mut forge) => {
                    let on = repo.clone();
                    // Two forge round trips at least; off the runtime the
                    // event stream shares.
                    let marked = tokio::task::spawn_blocking(move || {
                        crate::identity::resolve(&mut forge)?;
                        crate::events::dismiss(&forge, &on)
                    });
                    match marked.await {
                        Ok(Ok(read)) => read,
                        failed => {
                            // Back where it was: with its threads still
                            // unread the turn is coming either way, and the
                            // page should keep saying so.
                            state.pending.push(kind, repo.clone());
                            Status::update(&state.status, |_| ());
                            let why = match failed {
                                Ok(Err(err)) => format!("{err:#}"),
                                Err(err) => err.to_string(),
                                Ok(Ok(_)) => unreachable!("matched above"),
                            };
                            return error(
                                StatusCode::BAD_GATEWAY,
                                format!("could not mark {repo}'s notifications read: {why}"),
                            );
                        }
                    }
                }
                None => 0,
            };
            tracing::info!(
                "{repo}'s notification taken off the queue from the web UI; \
                 marked {read} of its threads read"
            );
            Some(read)
        }
    };
    // The queue moved and nothing on the status did: wake the event stream.
    Status::update(&state.status, |_| ());
    Json(json!({ "canceled": true, "read": read })).into_response()
}

/// Remove every turn's notes, for every task on every repository: the
/// settings page's button. Each task's next turn starts as its first did.
async fn api_delete_notes(State(state): State<AppState>) -> Response {
    match crate::workspace::clear_notes(&state.workspace) {
        Ok(cleared) => {
            tracing::info!("cleared {cleared} turn notes from the web UI");
            Json(json!({ "cleared": cleared })).into_response()
        }
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")),
    }
}

/// The repositories the picker offers for one forge, sorted: everything the
/// forge lists, plus the enabled ones it didn't list, so a repository that
/// was renamed or fell out of the token's reach can't silently drop out of
/// the settings. Archived repositories are never offered, even enabled ones;
/// their names stay in the settings, so unarchiving one brings it back
/// already enabled.
fn repo_choices(listing: crate::turn::Listing, enabled: &BTreeSet<String>) -> BTreeSet<String> {
    let archived = listing.archived;
    listing
        .repos
        .into_iter()
        .chain(
            enabled
                .iter()
                .filter(|repo| !archived.contains(*repo))
                .cloned(),
        )
        .collect()
}

/// Live repository listing for the configured forge, merged with the enabled
/// set so the UI can render the picker (see `repo_choices`): names only,
/// since which of them are enabled the page already knows from the settings
/// it is editing. The forge is named in the answer so a listing that arrives
/// after the dropdown moved on can be told apart from the new forge's.
async fn api_repos(State(state): State<AppState>) -> Response {
    let (settings, _) = state.settings.snapshot();
    let Some(forge) = settings.runtime_forge() else {
        return error(
            StatusCode::CONFLICT,
            format!("{} is not configured", settings.forge.kind.name()),
        );
    };
    let kind = forge.kind;
    let enabled: BTreeSet<String> = forge.repos.keys().cloned().collect();
    // The listing shells out to the forge CLI; keep it off the current-thread
    // runtime so status polling stays responsive meanwhile.
    let listed = tokio::task::spawn_blocking(move || crate::turn::list_repos(&forge)).await;
    match listed {
        Ok(Ok(listing)) => {
            let repos = repo_choices(listing, &enabled);
            Json(json!({ "forge": kind.name(), "repos": repos })).into_response()
        }
        Ok(Err(err)) => error(StatusCode::BAD_GATEWAY, format!("{err:#}")),
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::SettingsStore;
    use crate::status::Status;
    use std::io::{Read, Write};
    use std::sync::Arc;

    fn request(addr: SocketAddr, method: &str, path: &str, body: &str) -> String {
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }

    fn body_json(response: &str) -> serde_json::Value {
        let body = response.split("\r\n\r\n").nth(1).unwrap();
        serde_json::from_str(body).unwrap()
    }

    /// A server over a fresh workspace, sharing `status` with the test so it
    /// can stage a running turn or a history and watch the page's side of it.
    fn serve_in_tempdir(status: &Shared) -> (SocketAddr, tempfile::TempDir) {
        serve_config(status, &Pending::new(), &json!({}))
    }

    /// The same over a workspace whose stored settings are `config`, with
    /// the turn queue shared too.
    fn serve_config(
        status: &Shared,
        pending: &SharedPending,
        config: &serde_json::Value,
    ) -> (SocketAddr, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, config.to_string()).unwrap();
        let addr = spawn(
            "127.0.0.1:0".parse().unwrap(),
            status.clone(),
            Arc::new(SettingsStore::load(path).unwrap()),
            pending.clone(),
            Arc::new(Deliveries::load(dir.path().join("deliveries.json"))),
            dir.path().to_path_buf(),
        )
        .unwrap();
        (addr, dir)
    }

    /// One page's event stream, just opened.
    fn open_events(addr: SocketAddr) -> std::net::TcpStream {
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        write!(stream, "GET /api/events HTTP/1.1\r\nHost: test\r\n\r\n").unwrap();
        stream
    }

    /// A turn under way, as the runner would show it, writing `log_path`.
    fn running(log_path: &std::path::Path) -> Activity {
        Activity::Running {
            task: "simplify".into(),
            repo: "o/r".into(),
            forge: "github".into(),
            log_path: log_path.to_path_buf(),
            cancel_requested: false,
            id: 1,
            started: 0,
            tokens: None,
            rtk: None,
        }
    }

    #[test]
    fn serves_page_and_status() {
        let (addr, _dir) = serve_in_tempdir(&Shared::new());

        let response = request(addr, "GET", "/api/status", "");
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let value = body_json(&response);
        assert_eq!(value["activity"]["state"], "starting");
        assert!(value["now"].is_u64());

        assert!(request(addr, "GET", "/", "").contains("<html"));

        let response = request(addr, "GET", "/emblem.svg", "");
        assert!(response.contains("image/svg+xml"), "{response}");
        assert!(response.contains("<svg"), "{response}");

        let response = request(addr, "GET", "/favicon.svg", "");
        assert!(response.contains("image/svg+xml"), "{response}");
        assert!(response.contains("<svg"), "{response}");
        assert!(!response.contains("<?xml"), "{response}");
    }

    #[test]
    fn settings_round_trip_redacts_tokens() {
        let (addr, dir) = serve_in_tempdir(&Shared::new());

        let response = request(addr, "GET", "/api/settings", "");
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let value = body_json(&response);
        assert_eq!(value["forge"]["kind"], "github");
        assert_eq!(value["forge"]["token_set"], false);
        assert!(value["forge"].get("token").is_none());

        let update = json!({
            "forge": {
                "kind": "gitlab",
                "token": "secret",
                "repos": { "me/repo": { "enabled": true, "tasks": ["docs"] } },
            },
            "provider": "anthropic",
            "models": { "greater": null, "lesser": "anthropic/claude-haiku-5-5" },
            "efforts": { "lowest": "low", "highest": null },
            "rate_limit": { "tasks": 1, "hours": 2 },
        });
        let response = request(addr, "PUT", "/api/settings", &update.to_string());
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");

        // The rate limit lands in the status right away, not at the next
        // turn boundary, with no completions on record yet.
        let status = body_json(&request(addr, "GET", "/api/status", ""));
        assert_eq!(status["allowance"]["tasks"], 1);
        assert_eq!(status["allowance"]["hours"], 2);
        assert_eq!(status["allowance"]["completions"], json!([]));
        let value = body_json(&response);
        assert_eq!(value["models"], update["models"]);
        assert_eq!(value["efforts"], update["efforts"]);
        assert_eq!(value["forge"]["kind"], "gitlab");
        assert_eq!(value["forge"]["token_set"], true);
        assert!(value["forge"].get("token").is_none());
        assert_eq!(value["forge"]["repos"]["me/repo"]["tasks"], json!(["docs"]));
        assert!(!response.contains("secret"));

        // An edited limit replaces the old one in the status at once, and
        // a cleared one shows as no limit at all.
        let mut raised = update.clone();
        raised["rate_limit"] = json!({ "tasks": 4, "hours": 1 });
        assert!(
            request(addr, "PUT", "/api/settings", &raised.to_string()).starts_with("HTTP/1.1 200")
        );
        let status = body_json(&request(addr, "GET", "/api/status", ""));
        assert_eq!(status["allowance"]["tasks"], 4);
        assert_eq!(status["allowance"]["hours"], 1);
        let mut cleared = update.clone();
        cleared["rate_limit"] = json!(null);
        assert!(
            request(addr, "PUT", "/api/settings", &cleared.to_string()).starts_with("HTTP/1.1 200")
        );
        let status = body_json(&request(addr, "GET", "/api/status", ""));
        assert!(status["allowance"].is_null());

        // A range of efforts that holds none is refused.
        let mut crossed = update.clone();
        crossed["efforts"] = json!({ "lowest": "high", "highest": "low" });
        let response = request(addr, "PUT", "/api/settings", &crossed.to_string());
        assert!(response.starts_with("HTTP/1.1 422"), "{response}");

        // So is a limit of no tasks at all, and neither is stored.
        let mut zero = update.clone();
        zero["rate_limit"] = json!({ "tasks": 0, "hours": 1 });
        let response = request(addr, "PUT", "/api/settings", &zero.to_string());
        assert!(response.starts_with("HTTP/1.1 422"), "{response}");
        let reason = body_json(&response)["error"].clone();
        assert!(reason.as_str().unwrap().contains("rate limit"), "{reason}");

        // Persisted to the workspace, and the token survives a token-less PUT
        // to the same forge.
        let stored = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        assert!(stored.contains("secret"), "{stored}");
        let mut tokenless = update.clone();
        tokenless["forge"]["token"] = json!("");
        let response = request(addr, "PUT", "/api/settings", &tokenless.to_string());
        assert_eq!(body_json(&response)["forge"]["token_set"], true);

        // Switching forge is a clean slate: the old forge's token goes.
        tokenless["forge"]["kind"] = json!("github");
        let response = request(addr, "PUT", "/api/settings", &tokenless.to_string());
        assert_eq!(body_json(&response)["forge"]["kind"], "github");
        assert_eq!(body_json(&response)["forge"]["token_set"], false);
    }

    /// Pausing is the runner's, not the running turn's: the flag goes on the
    /// status for the main loop and the page to read, with or without a turn
    /// under way, and the turn that is running is left to finish.
    #[test]
    fn pause_holds_the_runner_and_leaves_the_running_turn_alone() {
        let status = Shared::new();
        let (addr, dir) = serve_in_tempdir(&status);
        let paused = |addr| body_json(&request(addr, "GET", "/api/status", ""))["paused"].clone();
        assert_eq!(paused(addr), false);

        // Nothing running: the pause still takes, for the turns to come.
        let response = request(addr, "PUT", "/api/paused", r#"{"paused":true}"#);
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert_eq!(paused(addr), true);
        let response = request(addr, "PUT", "/api/paused", r#"{"paused":false}"#);
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert_eq!(paused(addr), false);

        Status::update(&status, |s| s.activity = running(&dir.path().join("log")));
        let response = request(addr, "PUT", "/api/paused", r#"{"paused":true}"#);
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let status = status.lock();
        assert!(status.paused);
        assert!(matches!(
            status.activity,
            Activity::Running {
                cancel_requested: false,
                ..
            }
        ));
    }

    #[test]
    fn cancel_flags_the_running_turn() {
        let status = Shared::new();
        let (addr, dir) = serve_in_tempdir(&status);

        // Nothing running: nothing to cancel.
        let response = request(addr, "POST", "/api/cancel", "");
        assert!(response.starts_with("HTTP/1.1 409"), "{response}");

        Status::update(&status, |s| {
            s.activity = running(&dir.path().join("log"))
        });
        let response = request(addr, "POST", "/api/cancel", "");
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(matches!(
            status.lock().activity,
            Activity::Running {
                cancel_requested: true,
                ..
            }
        ));
    }

    /// Read from an open stream until `needle` shows up or it goes quiet, so
    /// a never-delivered event fails the test instead of hanging it.
    fn read_until(stream: &mut std::net::TcpStream, needle: &str) -> String {
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut seen = String::new();
        let mut buf = [0u8; 4096];
        while !seen.contains(needle) {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => seen.push_str(&String::from_utf8_lossy(&buf[..n])),
            }
        }
        seen
    }

    #[test]
    fn events_stream_opens_with_a_full_snapshot() {
        let (addr, _dir) = serve_in_tempdir(&Shared::new());
        let mut stream = open_events(addr);

        // Every event arrives on connect, before anything has changed; the
        // log closes the tick.
        let seen = read_until(&mut stream, "event: log");
        assert!(seen.starts_with("HTTP/1.1 200"), "{seen}");
        assert!(seen.contains("content-type: text/event-stream"), "{seen}");
        assert!(seen.contains("event: status\n"), "{seen}");
        assert!(seen.contains("event: proxy\n"), "{seen}");
        assert!(seen.contains(r#""connected":"#), "{seen}");
        // The one forge's reading, not a map keyed by forge: the page has
        // one dot to paint.
        assert!(seen.contains("event: forge\n"), "{seen}");
        assert!(seen.contains(r#""state":"no-token""#), "{seen}");
        // JSON payloads, so a log line's own newlines can't break the framing.
        assert!(seen.contains(r#""state":"starting""#), "{seen}");
        assert!(seen.contains("data: \"\""), "{seen}");
    }

    /// A record filled out the way a real one is, so what the history costs
    /// on the wire is what it costs in the test too.
    fn record(started: u64) -> crate::status::TurnRecord {
        crate::status::TurnRecord {
            task: "benchmark".into(),
            repo: "cilki/codemine".into(),
            forge: "gitea".into(),
            id: started,
            started,
            duration_secs: 987,
            outcome: crate::status::Outcome::Completed,
            tokens: Some(crate::status::TokenUsage {
                input: 123_456,
                output: 7_890,
                reasoning: 0,
                cache_read: 9_876_543,
                cache_write: 123_456,
            }),
            deliveries: Vec::new(),
            log_path: std::path::PathBuf::from("/nonexistent"),
        }
    }

    /// The finished-turn history goes out on its own event, so a status that
    /// only moved its token sample doesn't drag the whole list along with
    /// it. A full history is 44 KB against 0.6 KB for the rest of the
    /// status, and the sample moves every five seconds for the whole of a
    /// turn — carried on the status, that was half a megabyte a minute to
    /// every open page for a dozen token counts.
    #[test]
    fn the_history_is_sent_once_and_not_on_every_token_sample() {
        let status = Shared::new();
        let (addr, dir) = serve_in_tempdir(&status);
        // The running turn's token count moving, as the sampler moves it.
        let sample = |n: u64| {
            Status::update(&status, |s| {
                if let Activity::Running { tokens, .. } = &mut s.activity {
                    *tokens = Some(crate::status::TokenUsage {
                        input: n,
                        ..Default::default()
                    });
                }
            })
        };
        Status::update(&status, |s| {
            s.activity = running(&dir.path().join("turn.log"));
            // A full history, which is what the stream used to re-send.
            for n in 0..200 {
                s.record_turn(record(1_760_000_000 - n * 1200), None);
            }
        });
        sample(1);
        let mut stream = open_events(addr);

        // The history leads, so the page's first status event already has
        // rows to render beside it. The log event closes the tick.
        let first = read_until(&mut stream, "event: log");
        let turns = first.find("event: turns").expect("no history event");
        assert!(turns < first.find("event: status").unwrap(), "{first}");
        assert!(first.contains(r#""duration_secs":987"#), "{first}");
        let history = first.len();

        // A minute's worth of token samples, each waited out so the stream
        // answers them one at a time the way five seconds apart would.
        let mut samples = String::new();
        for n in 2..=12 {
            sample(n);
            samples.push_str(&read_until(&mut stream, "event: status"));
        }
        // Each sample is answered, and none of them restates the history.
        assert_eq!(samples.matches("event: status").count(), 11, "{samples}");
        assert!(!samples.contains("event: turns"), "{samples}");
        assert!(!samples.contains(r#""duration_secs":987"#), "{samples}");
        // Eleven samples used to cost the history eleven times over; what is
        // left is the statuses themselves, under a single copy of it.
        assert!(samples.len() < history, "{} bytes", samples.len());

        // A turn finishing is what moves the list, and that does go out.
        Status::update(&status, |s| {
            s.activity = Activity::Sleeping { until: 0 };
            s.record_turn(record(1_760_009_999), None);
        });
        let finished = read_until(&mut stream, "event: turns");
        assert!(finished.contains(r#""started":1760009999"#), "{finished}");
    }

    /// `/api/status` is nobody's poll, so it stays a complete view: the turn
    /// list the stream carries separately is spliced back into it.
    #[test]
    fn the_status_endpoint_still_carries_the_history() {
        let status = Shared::new();
        let (addr, _dir) = serve_in_tempdir(&status);
        Status::update(&status, |s| s.record_turn(record(1_760_000_000), None));
        let value = body_json(&request(addr, "GET", "/api/status", ""));
        assert!(value["now"].as_u64().unwrap() > 1_700_000_000);
        assert_eq!(value["turns"][0]["started"], 1_760_000_000);
        assert_eq!(value["turns"][0]["duration_secs"], 987);
        assert_eq!(value["activity"]["state"], "starting");
    }

    /// A turn's log is asked for by the turn's id, not when it started: two
    /// turns that began in the same second are still two logs.
    #[test]
    fn turn_log_serves_full_file_by_turn_id() {
        let status = Shared::new();
        let (addr, dir) = serve_in_tempdir(&status);
        let first = dir.path().join("1.log");
        let second = dir.path().join("2.log");
        std::fs::write(&first, "\x1b[32mall good\x1b[0m\n").unwrap();
        std::fs::write(&second, "the other turn\n").unwrap();
        Status::update(&status, |s| {
            for (id, path) in [(1, &first), (2, &second)] {
                let mut turn = record(1_760_000_000);
                turn.id = id;
                turn.log_path = path.clone();
                s.record_turn(turn, None);
            }
        });

        // The full log comes back raw, ANSI escapes included.
        let response = request(addr, "GET", "/api/turns/1/log", "");
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("\x1b[32mall good\x1b[0m"), "{response:?}");
        assert!(!response.contains("the other turn"), "{response:?}");
        let response = request(addr, "GET", "/api/turns/2/log", "");
        assert!(response.contains("the other turn"), "{response:?}");

        // The start second is no longer an id.
        assert!(request(addr, "GET", "/api/turns/1760000000/log", "").starts_with("HTTP/1.1 404"));
        std::fs::remove_file(&first).unwrap();
        assert!(request(addr, "GET", "/api/turns/1/log", "").starts_with("HTTP/1.1 404"));
    }

    #[test]
    fn options_lists_providers_and_tasks() {
        let (addr, _dir) = serve_in_tempdir(&Shared::new());
        let value = body_json(&request(addr, "GET", "/api/options", ""));
        // The providers are the proxy's. Which models they resolve to
        // depends on what this machine's opencode lists, but each comes with
        // either its models or why it has none.
        let providers = value["providers"].as_array().unwrap();
        let ids: Vec<&str> = providers.iter().filter_map(|p| p["id"].as_str()).collect();
        assert_eq!(ids, crate::proxy::providers());
        assert!(providers.iter().all(|provider| {
            let models = &provider["models"];
            match models.is_object() {
                true => [&models["greater"], &models["lesser"]]
                    .iter()
                    .all(|id| provider["choices"].as_array().unwrap().contains(id)),
                false => provider["unavailable"].is_string(),
            }
        }));
        let tasks = value["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), crate::prompts::tasks().len());
        // Each task carries the instructions it selects, for the UI tooltip.
        assert!(tasks.iter().all(|task| {
            task["slug"].as_str().is_some_and(|slug| !slug.is_empty())
                && task["description"]
                    .as_str()
                    .is_some_and(|d| d.starts_with("- "))
        }));
    }

    #[test]
    fn repos_endpoint_guards() {
        let (addr, _dir) = serve_in_tempdir(&Shared::new());
        // No token stored, so there is no forge to list.
        let response = request(addr, "GET", "/api/repos", "");
        assert!(response.starts_with("HTTP/1.1 409"), "{response}");
        assert!(response.contains("github is not configured"), "{response}");
        // A forge the dropdown doesn't offer is refused at the door.
        let update = json!({ "forge": { "kind": "bitbucket" } });
        let response = request(addr, "PUT", "/api/settings", &update.to_string());
        assert!(response.starts_with("HTTP/1.1 4"), "{response}");
    }

    /// A requested turn is refused for an unknown task, an unconfigured
    /// forge or a repository the settings don't enable, and otherwise queued
    /// — even for a task not ticked on the repository — and shown on the
    /// status, where the page lists it as queued.
    #[test]
    fn run_now_validates_and_queues() {
        let (addr, _dir) = serve_in_tempdir(&Shared::new());
        let run = |addr, task: &str, repo: &str| {
            let body = json!({ "task": task, "repo": repo }).to_string();
            request(addr, "POST", "/api/run", &body)
        };
        let response = run(addr, "docs", "me/repo");
        assert!(response.starts_with("HTTP/1.1 409"), "{response}");

        let config = json!({ "forge": { "kind": "github", "token": "t", "repos": {
            "me/repo": { "enabled": true, "tasks": ["review"] },
            "me/off": { "enabled": false, "tasks": ["docs"] },
        } } });
        let pending = Pending::new();
        let (addr, _dir) = serve_config(&Shared::new(), &pending, &config);

        let response = run(addr, "no-such-task", "me/repo");
        assert!(response.starts_with("HTTP/1.1 400"), "{response}");
        let response = run(addr, "docs", "me/off");
        assert!(response.starts_with("HTTP/1.1 404"), "{response}");
        let response = run(addr, "docs", "me/elsewhere");
        assert!(response.starts_with("HTTP/1.1 404"), "{response}");
        assert!(pending.is_empty());

        let response = run(addr, "docs", "me/repo");
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let queued = crate::events::Request {
            kind: crate::config::ForgeKind::Github,
            repo: "me/repo".into(),
            task: "docs",
            focus: None,
        };
        assert_eq!(pending.requests(), [queued]);
        let value = body_json(&request(addr, "GET", "/api/status", ""));
        assert_eq!(
            value["requested"],
            json!([{ "forge": "github", "repo": "me/repo", "task": "docs" }])
        );
        assert_eq!(value["notified"], json!([]));

        // A notification the watcher saw is listed beside it, with no task:
        // which of the forge-driven ones it gets is settled when it is drawn.
        pending.push(crate::config::ForgeKind::Github, "me/repo".into());
        let value = body_json(&request(addr, "GET", "/api/status", ""));
        assert_eq!(
            value["notified"],
            json!([{ "forge": "github", "repo": "me/repo" }])
        );
        // The runner's own state keeps the name it has always had.
        assert_eq!(value["activity"]["state"], "starting");
    }

    /// A queued turn is cancelled by what its row shows. One asked for by
    /// name just leaves the queue; one a forge notification queued has that
    /// repository's unread threads marked read too, or the next draw would
    /// take the turn anyway. Neither can be cancelled twice.
    #[test]
    fn a_queued_turn_is_cancelled_off_the_queue() {
        let feed = r#"[
            {"id": 7, "repository": {"full_name": "me/repo"}, "updated_at": "t1",
             "subject": {"type": "Pull", "state": "open"}},
            {"id": 8, "repository": {"full_name": "me/repo"}, "updated_at": "t2",
             "subject": {"type": "Commit"}},
            {"id": 9, "repository": {"full_name": "me/other"}, "updated_at": "t3",
             "subject": {"type": "Issue", "state": "open"}}
        ]"#;
        let account = r#"{"login": "bot", "email": "bot@example.com"}"#;
        let (forge_url, forge_requests) = crate::precheck::tests::serve(vec![
            ("200 OK", account),
            ("200 OK", feed),
            ("200 OK", "{}"),
        ]);
        let config = json!({ "forge": { "kind": "gitea", "token": "t", "url": forge_url, "repos": {
            "me/repo": { "enabled": true, "tasks": ["respond"] },
            "me/other": { "enabled": true, "tasks": ["respond"] },
        } } });
        let pending = Pending::new();
        let (addr, _dir) = serve_config(&Shared::new(), &pending, &config);
        let unqueue =
            |row: serde_json::Value| request(addr, "POST", "/api/unqueue", &row.to_string());

        let asked = json!({ "task": "docs", "repo": "me/repo" });
        let response = request(addr, "POST", "/api/run", &asked.to_string());
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        pending.push(ForgeKind::Gitea, "me/repo".into());
        let value = body_json(&request(addr, "GET", "/api/status", ""));
        let (requested, notified) = (value["requested"][0].clone(), value["notified"][0].clone());

        // The chooser's pick of the same pair is a row of its own.
        pending.set_picked(
            ForgeKind::Gitea,
            false,
            vec![crate::chooser::Chosen {
                task: "docs".into(),
                repo: "me/repo".into(),
                lesser: false,
                threads: Vec::new(),
                why: "due".into(),
            }],
            0,
        );
        let value = body_json(&request(addr, "GET", "/api/status", ""));
        let picked = value["picked"][0].clone();
        assert_eq!(
            picked,
            json!({ "forge": "gitea", "repo": "me/repo", "task": "docs", "picked": true,
                    "why": "due" })
        );
        let response = unqueue(picked.clone());
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(pending.picked(ForgeKind::Gitea).is_empty());
        assert_eq!(pending.requests().len(), 1);
        assert!(unqueue(picked).starts_with("HTTP/1.1 404"));

        // Another pair, or the same one on another forge, is nobody's row.
        let other = json!({ "forge": "gitea", "repo": "me/repo", "task": "bump" });
        assert!(unqueue(other).starts_with("HTTP/1.1 404"));
        let other = json!({ "forge": "github", "repo": "me/repo" });
        assert!(unqueue(other).starts_with("HTTP/1.1 404"));

        let response = unqueue(requested.clone());
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert_eq!(
            body_json(&response),
            json!({ "canceled": true, "read": null })
        );
        assert!(pending.requests().is_empty());
        assert!(unqueue(requested).starts_with("HTTP/1.1 404"));
        assert_eq!(pending.activity().len(), 1);

        let response = unqueue(notified.clone());
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert_eq!(body_json(&response), json!({ "canceled": true, "read": 1 }));
        assert!(pending.is_empty());
        // The repository's PR thread, and not its commit thread or the other
        // repository's issue.
        let asked: Vec<String> = forge_requests
            .join()
            .unwrap()
            .iter()
            .map(|request| request.lines().next().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(
            asked,
            [
                "GET /api/v1/user HTTP/1.1",
                "GET /api/v1/notifications HTTP/1.1",
                "PATCH /api/v1/notifications/threads/7 HTTP/1.1"
            ]
        );
        assert!(unqueue(notified.clone()).starts_with("HTTP/1.1 404"));

        // A forge that can't be asked leaves the row where it was: the turn
        // is still coming.
        pending.push(ForgeKind::Gitea, "me/repo".into());
        let response = unqueue(notified);
        assert!(response.starts_with("HTTP/1.1 502"), "{response}");
        assert_eq!(
            pending.activity(),
            [(ForgeKind::Gitea, "me/repo".to_owned())]
        );
    }

    /// The settings page's button clears every notes file in the workspace
    /// and says how many there were.
    #[test]
    fn notes_are_cleared_on_request() {
        let (addr, dir) = serve_in_tempdir(&Shared::new());
        let notes = crate::workspace::notes_path(dir.path(), "gitea", "me/repo", "simplify");
        crate::workspace::prepare_notes(&notes).unwrap();
        std::fs::write(&notes, "skip unless master moves\n").unwrap();

        let response = request(addr, "DELETE", "/api/notes", "");
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert_eq!(body_json(&response), json!({ "cleared": 1 }));
        assert!(!notes.exists());
        let response = request(addr, "DELETE", "/api/notes", "");
        assert_eq!(body_json(&response), json!({ "cleared": 0 }));
        // Only a DELETE clears them.
        let response = request(addr, "GET", "/api/notes", "");
        assert!(response.starts_with("HTTP/1.1 405"), "{response}");
    }

    /// The picker never offers an archived repository, enabled or not, but
    /// an enabled repository the forge merely stopped listing stays on offer
    /// so it can't silently drop out of the settings.
    #[test]
    fn archived_repositories_are_never_offered() {
        let names = |repos: &[&str]| -> BTreeSet<String> {
            repos.iter().map(|repo| (*repo).to_owned()).collect()
        };
        let listing = crate::turn::Listing {
            repos: vec!["me/live".into(), "me/new".into()],
            archived: names(&["me/old", "me/shelved"]),
        };
        let enabled = names(&["me/live", "me/old", "me/renamed"]);
        assert_eq!(
            repo_choices(listing, &enabled),
            names(&["me/live", "me/new", "me/renamed"])
        );
    }

    /// Stamping has to leave JSON behind whatever it is handed, since the
    /// page parses the result: the stamp joins the members a status already
    /// has, and a status that somehow serialized to something else is passed
    /// through rather than corrupted into a half-object.
    #[test]
    fn stamping_adds_a_clock_without_breaking_the_json() {
        let json = stamped(r#"{"activity":{"state":"starting"},"paused":false}"#);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(value["now"].as_u64().unwrap() > 1_700_000_000);
        assert_eq!(value["activity"]["state"], "starting");
        assert_eq!(value["paused"], false);

        // An object with no members of its own takes the stamp alone.
        let value: serde_json::Value = serde_json::from_str(&stamped("{}")).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 1);
        assert!(value["now"].is_u64());

        // Not an object: nothing to stamp, and nothing is invented.
        assert_eq!(stamped("null"), "null");
    }

    /// The stream sends a status event only when the status itself moved, so
    /// the JSON it compares must not carry the clock the one it sends does.
    #[test]
    fn the_compared_status_carries_no_clock() {
        let (status, pending) = (Shared::new(), crate::events::Pending::new());
        let snapshot = status_json(&status, &pending);
        assert!(!snapshot.contains("\"now\""), "{snapshot}");
        assert_eq!(snapshot, status_json(&status, &pending));
        assert!(stamped(&snapshot).contains("\"now\""));
    }

    /// What the page is told about the log, tick by tick. A running turn's
    /// log only grows, so after the window has been stated once only what
    /// was added goes out; the window is restated solely when there is
    /// nothing for the page to append to.
    #[test]
    fn the_log_window_is_stated_once_and_then_only_grown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turn.log");
        std::fs::write(&path, "first\n").unwrap();
        let status = Shared::new();
        let append = |path: &std::path::Path, text: &str| {
            let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
            file.write_all(text.as_bytes()).unwrap();
        };
        let mut cursor = None;
        let update = |cursor: &mut Option<LogCursor>| log_update(&status, cursor);

        // Idle: the last finished turn's stored tail, stated once.
        Status::update(&status, |s| s.log_tail = "from the last turn".into());
        assert_eq!(
            update(&mut cursor),
            Some(("log", "from the last turn".to_owned()))
        );
        assert_eq!(update(&mut cursor), None);

        // A turn starts: the window it has so far, then only what it adds.
        Status::update(&status, |s| s.activity = running(&path));
        assert_eq!(update(&mut cursor), Some(("log", "first\n".to_owned())));
        assert_eq!(update(&mut cursor), None);
        append(&path, "second\n");
        assert_eq!(
            update(&mut cursor),
            Some(("log-append", "second\n".to_owned()))
        );
        assert_eq!(update(&mut cursor), None);

        // A character the agent is halfway through writing is left for the
        // next tick rather than sent as a replacement character.
        let snowman = "☃".as_bytes();
        append(&path, "x");
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&snowman[..2])
            .unwrap();
        assert_eq!(update(&mut cursor), Some(("log-append", "x".to_owned())));
        assert_eq!(update(&mut cursor), None);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&snowman[2..])
            .unwrap();
        assert_eq!(update(&mut cursor), Some(("log-append", "☃".to_owned())));

        // The next turn's log is a different file, so there is nothing to
        // append to and the window is stated again.
        let next = dir.path().join("next.log");
        std::fs::write(&next, "next turn\n").unwrap();
        Status::update(&status, |s| s.activity = running(&next));
        assert_eq!(update(&mut cursor), Some(("log", "next turn\n".to_owned())));

        // And so is a log that shrank under the page: whatever it holds is
        // no longer a prefix of what it was sent.
        std::fs::write(&next, "cut\n").unwrap();
        assert_eq!(update(&mut cursor), Some(("log", "cut\n".to_owned())));

        // A burst longer than the window is sent as the window: everything
        // before its last bytes would be trimmed off the page anyway.
        append(&next, &"z".repeat(LOG_WINDOW as usize + 10));
        let Some((name, text)) = update(&mut cursor) else {
            panic!("the burst went unreported")
        };
        assert_eq!(name, "log");
        assert_eq!(text.len(), LOG_WINDOW as usize);

        // The turn ends: back to the stored tail.
        Status::update(&status, |s| {
            s.activity = Activity::Sleeping { until: 0 };
            s.log_tail = "cut\n".into();
        });
        assert_eq!(update(&mut cursor), Some(("log", "cut\n".to_owned())));
        assert_eq!(update(&mut cursor), None);
    }
}
