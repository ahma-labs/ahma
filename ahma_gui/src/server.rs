//! The listener's routes (SPEC R-GUI.1–R-GUI.5).
//!
//! The order of the layers is the security model. A request is refused for what
//! it is before anything is read of what it says ([`guard`]); every answer, a
//! refusal included, carries the page's policy ([`crate::headers::security_headers`]); and
//! everything but the page itself and `/api/pair` wants a tab's token.
//!
//! ```text
//! security_headers          every response
//!   guard                   peer, Host, Origin, Sec-Fetch-Site, method
//!     body limit            64 KiB
//!       GET  /, /app.css, /favicon.png, /dist/*      the page; no data
//!       POST /api/pair                               a typed code for a token
//!       require_session
//!         GET  /api/events                           the view, as it changes
//!         POST /api/intent                           what the human did
//!         POST /api/report                           what the tab shows
//!         POST /api/files/list                       a folder of the workspace
//!         POST /api/files/read                       a document of the workspace
//!         POST /api/files/find                       files of the workspace, by name
//! ```

use crate::assets;
use crate::auth::{Auth, PairError, TabId};
use crate::dto::{
    PROTOCOL, WireDocument, WireFileEntry, WireFilesFind, WireFilesRequest, WireFolder, WireFound,
    WireFoundFile, WireIntent, WireReport,
};
use crate::frontend::{IntentError, Published, WebInput};
use crate::{guard, headers, project};
use ahma_tui::files::{self, Want};
use axum::{
    Extension, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use futures::stream::{self, Stream};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};

/// The largest body any route reads.
const MAX_BODY: usize = 64 * 1024;
/// How long an intent waits to be applied before the page is told the server is
/// busy.
const INTENT_WAIT: Duration = Duration::from_secs(5);
/// How long a folder, a document or a search is waited for: the session's
/// worker reads it, and may have to be reached first.
const FILES_WAIT: Duration = Duration::from_secs(30);
/// The most characters a search for a file may hold. What is searched for is
/// part of a name as it is typed, and the worker looks for it in every path
/// it walks.
const QUERY_MAX_CHARS: usize = 200;

/// What the handlers share.
pub struct AppCtx {
    pub auth: Arc<Auth>,
    pub inputs: mpsc::Sender<WebInput>,
    pub published: watch::Receiver<Arc<Published>>,
    /// Becomes `true` when the server is stopping: every open event stream then
    /// says `bye` and ends, so graceful shutdown is not left waiting on a tab.
    /// A handler sets it too, when pairing has to end the server.
    pub stop: Arc<watch::Sender<bool>>,
    /// Open event streams, for the idle stop (SPEC R-GUI.12).
    pub idle: Arc<crate::idle::Idle>,
    /// Where the code was shown, which decides what a lock or a reuse means.
    pub pairing: Pairing,
    /// Run after each successful pairing (clears the clipboard of the code).
    pub on_paired: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Where the pairing code was shown (SPEC R-GUI.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pairing {
    /// On the controlling terminal, which stays attached (`--foreground`):
    /// Enter unlocks, and a new code appears there.
    Terminal,
    /// Once, by a launcher that has since returned to the prompt; `copied`
    /// when it also went on the clipboard. Nobody can press Enter and no new
    /// code can be shown, so a lock or an expiry ends the server.
    Background { copied: bool },
    /// None: the one client is `ahma desktop`'s own window, whose token was
    /// minted before it opened.
    Linked,
}

/// The whole router.
pub fn router(ctx: Arc<AppCtx>) -> Router {
    let api = Router::new()
        .route("/events", get(events))
        .route("/intent", post(intent))
        .route("/report", post(report))
        .route("/files/list", post(files_list))
        .route("/files/read", post(files_read))
        .route("/files/find", post(files_find))
        .fallback(api_not_found)
        .layer(middleware::from_fn_with_state(ctx.clone(), require_session));
    Router::new()
        .route("/api/pair", post(pair))
        .nest("/api", api)
        .fallback(page)
        .with_state(ctx)
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(middleware::from_fn(guard::guard))
        .layer(middleware::from_fn(headers::security_headers))
}

// ── Answers ──────────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct ErrorBody<'a> {
    error: ErrorDetail<'a>,
}

#[derive(Serialize)]
struct ErrorDetail<'a> {
    code: &'a str,
    message: &'a str,
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&ErrorBody {
            error: ErrorDetail { code, message },
        })
        .unwrap_or_default(),
    )
        .into_response()
}

fn busy() -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "busy",
        "ahma is busy; try again.",
    )
}

/// A value as the body of a 200.
fn json<T: Serialize>(body: &T) -> Response {
    match serde_json::to_string(body) {
        Ok(json) => ([(header::CONTENT_TYPE, "application/json")], json).into_response(),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "ahma could not write its answer.",
        ),
    }
}

/// The one place a request's body becomes a typed request (`ahma_gui/SPEC.md`,
/// Routes). Whatever a page sends is untrusted until it has passed here:
///
/// - it is at most [`MAX_BODY`] long. The router refuses a longer one before a
///   handler runs; the length is checked again here so the rule is stated
///   beside the parse and holds for a caller the router's layer does not cover;
/// - it parses as `T`, whose type refuses a field it does not name
///   (`deny_unknown_fields`), so nothing a page adds is carried along;
/// - a body that does not is answered, never unwrapped: `shape` is the
///   sentence the page is given for it.
///
/// Every route that reads a body calls this, and nothing else in this file
/// parses one (pinned by `one_function_parses_a_request_body`).
///
/// A new helper goes above this function, not directly below it. The code
/// scanner's finding on the parse (`rust/unsafe-deserialization`, dismissed
/// with these checks as the written reason) is identified by that line and
/// the few characters after it, so a function put straight after this one
/// raises the same finding again under a new number.
fn parse_body<T: DeserializeOwned>(body: &[u8], shape: &str) -> Result<T, Response> {
    if body.len() > MAX_BODY {
        return Err(error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            "That is more than this page ever sends.",
        ));
    }
    serde_json::from_slice(body).map_err(|_| error(StatusCode::BAD_REQUEST, "bad_request", shape))
}

fn intent_error(e: IntentError) -> Response {
    let (status, code, message) = match e {
        IntentError::Stale => (
            StatusCode::CONFLICT,
            "stale",
            "That question is not the one waiting any more.",
        ),
        IntentError::NotArmed => (
            StatusCode::CONFLICT,
            "not_armed",
            "Read the question first: it can be answered a moment after it is shown here.",
        ),
        IntentError::SaveLineNotRead => (
            StatusCode::CONFLICT,
            "save_line_not_read",
            "Read what this answer saves first: it can be saved a moment after it is shown here.",
        ),
        IntentError::NotOffered => (
            StatusCode::BAD_REQUEST,
            "bad_request",
            "The question does not offer that answer.",
        ),
        IntentError::NotAllowed => (
            StatusCode::FORBIDDEN,
            "not_allowed",
            "This is not available here. Use `ahma tui` for it.",
        ),
        IntentError::Nothing => (StatusCode::CONFLICT, "nothing", "There was nothing to do."),
        IntentError::TurnRunning => (
            StatusCode::CONFLICT,
            "turn_running",
            "A reply is still coming. Stop it, or wait for it, then try again.",
        ),
        // Not a failure: the first press of an answer that is saved opened
        // its step (SPEC R-GUI.16). Nothing was saved, and there is nothing
        // to say, since the step arrives as the changed `gates` region.
        IntentError::NeedsConfirm => return StatusCode::ACCEPTED.into_response(),
    };
    error(status, code, message)
}

// ── The page ─────────────────────────────────────────────────────────────────

async fn page(request: Request) -> Response {
    let (method, uri) = (request.method(), request.uri());
    if !matches!(*method, axum::http::Method::GET | axum::http::Method::HEAD) {
        return error(StatusCode::NOT_FOUND, "not_found", "Not found.");
    }
    match assets::lookup(uri.path()) {
        Some(asset) => ([(header::CONTENT_TYPE, asset.content_type)], asset.body).into_response(),
        None => error(StatusCode::NOT_FOUND, "not_found", "Not found."),
    }
}

async fn api_not_found() -> Response {
    error(StatusCode::NOT_FOUND, "not_found", "Not found.")
}

// ── Pairing ──────────────────────────────────────────────────────────────────

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PairRequest {
    code: String,
}

async fn pair(State(ctx): State<Arc<AppCtx>>, body: Bytes) -> Response {
    let request: PairRequest = match parse_body(&body, "Send {\"code\": \"...\"}.") {
        Ok(request) => request,
        Err(refusal) => return refusal,
    };
    let result = ctx.auth.pair(&request.code);
    let background = matches!(ctx.pairing, Pairing::Background { .. });
    let stop = |why: &str| {
        tracing::warn!("web: stopping: {why}");
        ctx.stop.send_replace(true);
    };
    match result {
        Ok((_tab, token)) => {
            if let Some(hook) = &ctx.on_paired {
                hook();
            }
            (
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::json!({ "token": token }).to_string(),
            )
                .into_response()
        }
        Err(PairError::WrongCode) => error(
            StatusCode::UNAUTHORIZED,
            "wrong_code",
            match ctx.pairing {
                Pairing::Background { copied: true } => {
                    "That is not the pairing code ahma web copied to your clipboard and printed in your terminal."
                }
                _ => "That is not the code shown in your terminal.",
            },
        ),
        Err(PairError::Locked) if background => {
            stop("too many wrong pairing codes");
            error(
                StatusCode::LOCKED,
                "locked",
                "Too many wrong codes, so ahma web has stopped. To pair, run `ahma web` again.",
            )
        }
        Err(PairError::Locked) => error(
            StatusCode::LOCKED,
            "locked",
            "Too many wrong codes. Press Enter in the terminal that started ahma web to try again.",
        ),
        Err(PairError::TooManyTabs) => error(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_clients",
            "Too many tabs are open. Close one and try again.",
        ),
        Err(PairError::Expired) if background => {
            stop("the pairing code expired");
            error(
                StatusCode::GONE,
                "expired",
                "That code has expired, so ahma web has stopped. To pair, run `ahma web` again.",
            )
        }
        Err(PairError::Expired) => error(
            StatusCode::GONE,
            "expired",
            "That code has expired. Type the new one shown in your terminal.",
        ),
        Err(PairError::Closed) => error(
            StatusCode::FORBIDDEN,
            "closed",
            "This server belongs to an ahma desktop window and takes no pairing codes.",
        ),
        Err(PairError::Reused) => {
            stop("a spent pairing code was used again");
            error(
                StatusCode::CONFLICT,
                "reused",
                "That code was already used. If you did not pair another tab with it, something \
                 else on this machine read it from the clipboard. ahma web has stopped and \
                 disconnected every tab. Run `ahma web` again; add --no-copy to type the code \
                 instead of pasting it.",
            )
        }
    }
}

/// The token in `Authorization: Bearer <token>`; the scheme is case-insensitive.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(token.trim())
}

async fn require_session(
    State(ctx): State<Arc<AppCtx>>,
    mut request: Request,
    next: Next,
) -> Response {
    let tab = bearer(request.headers()).and_then(|token| ctx.auth.authenticate(token));
    match tab {
        Some(tab) => {
            request.extensions_mut().insert(tab);
            next.run(request).await
        }
        None => error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Pair this tab with the code shown in your terminal.",
        ),
    }
}

// ── The view ─────────────────────────────────────────────────────────────────

/// Tells the frontend a tab's stream is gone when the stream is dropped, however
/// that happens.
struct StreamGuard {
    tab: TabId,
    ctx: Arc<AppCtx>,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.ctx.auth.stream_closed(self.tab);
        self.ctx.idle.closed(std::time::Instant::now());
        let inputs = self.ctx.inputs.clone();
        let tab = self.tab;
        // `try_send` first: a full queue is rare, and a dropped stream must not
        // wait on it.
        if inputs.try_send(WebInput::TabClosed(tab)).is_err() {
            tokio::spawn(async move {
                let _ = inputs.send(WebInput::TabClosed(tab)).await;
            });
        }
    }
}

/// The JSON of one `view` event: the regions that changed after revision
/// `after` (all of them when it is the first), composed from their already
/// serialized JSON.
pub fn view_json(published: &Published, after: Option<u64>) -> String {
    let mut out = format!(r#"{{"protocol":{PROTOCOL},"rev":{}"#, published.rev);
    for region in &published.regions {
        if after.is_none_or(|seen| region.changed > seen) {
            out.push_str(&format!(r#","{}":{}"#, region.name, region.json));
        }
    }
    out.push('}');
    out
}

async fn events(State(ctx): State<Arc<AppCtx>>, Extension(tab): Extension<TabId>) -> Response {
    // The frontend learns a tab is looking before the first view goes out, so
    // the session is a subscriber by the time the human could answer anything.
    if ctx.inputs.send(WebInput::TabOpened(tab)).await.is_err() {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            "ahma web is shutting down.",
        );
    }
    ctx.auth.stream_opened(tab);
    ctx.idle.opened();
    let guard = StreamGuard {
        tab,
        ctx: ctx.clone(),
    };
    let rx = ctx.published.clone();
    let stop = ctx.stop.subscribe();
    Sse::new(event_stream(rx, stop, guard))
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

fn event_stream(
    rx: watch::Receiver<Arc<Published>>,
    stop: watch::Receiver<bool>,
    guard: StreamGuard,
) -> impl Stream<Item = Result<Event, Infallible>> {
    struct State {
        rx: watch::Receiver<Arc<Published>>,
        stop: watch::Receiver<bool>,
        seen: Option<u64>,
        done: bool,
        _guard: StreamGuard,
    }
    fn bye(mut st: State) -> Option<(Result<Event, Infallible>, State)> {
        st.done = true;
        Some((Ok(Event::default().event("bye").data("")), st))
    }
    stream::unfold(
        State {
            rx,
            stop,
            seen: None,
            done: false,
            _guard: guard,
        },
        |mut st| async move {
            loop {
                if st.done {
                    return None;
                }
                if *st.stop.borrow() {
                    return bye(st);
                }
                let current = st.rx.borrow_and_update().clone();
                // Nothing is published before the session's first presentation.
                let ready = !current.regions.is_empty();
                if ready && st.seen.is_none_or(|seen| current.rev > seen) {
                    let data = view_json(&current, st.seen);
                    st.seen = Some(current.rev);
                    return Some((Ok(Event::default().event("view").data(data)), st));
                }
                tokio::select! {
                    changed = st.rx.changed() => {
                        if changed.is_err() {
                            // The session is gone: say so, and the page stops retrying.
                            return bye(st);
                        }
                    }
                    // A stop, or the sender gone (the server is going): either
                    // way the loop's check above says bye.
                    stopped = st.stop.changed() => {
                        if stopped.is_err() {
                            return bye(st);
                        }
                    }
                }
            }
        },
    )
}

// ── What the human did ───────────────────────────────────────────────────────

async fn intent(
    State(ctx): State<Arc<AppCtx>>,
    Extension(tab): Extension<TabId>,
    body: Bytes,
) -> Response {
    let intent: WireIntent = match parse_body(&body, "That is not something this page can ask.") {
        Ok(intent) => intent,
        Err(refusal) => return refusal,
    };
    let (reply, answer) = oneshot::channel();
    if ctx
        .inputs
        .try_send(WebInput::Intent { tab, intent, reply })
        .is_err()
    {
        return busy();
    }
    match tokio::time::timeout(INTENT_WAIT, answer).await {
        Ok(Ok(Ok(()))) => StatusCode::NO_CONTENT.into_response(),
        Ok(Ok(Err(e))) => intent_error(e),
        _ => busy(),
    }
}

// ── The workspace's files ────────────────────────────────────────────────────

// What a tab is shown of the workspace's files (SPEC R-GUI.14). Nothing is
// read here: the session's worker reads, and decides what may be read (SPEC
// R26.7). The answer is this request's alone. No region carries it, so no
// other tab sees a folder or a document this one opened, or what it searched
// for.

/// The worker's text for what the request names, with the names it gave.
/// The names are checked here, so a path that could leave the workspace is
/// refused before the session hears of it; the session and the worker each
/// check again.
async fn ask_files(
    ctx: &AppCtx,
    body: &[u8],
    want: Want,
) -> Result<(Vec<String>, String), Response> {
    const NOT_NAMED: &str = "That is not a folder or a document of this workspace.";
    let WireFilesRequest { path } = parse_body(body, NOT_NAMED)?;
    let named = path.iter().all(|name| files::is_one_name(name))
        && (want == Want::Folder || !path.is_empty());
    if !named {
        return Err(error(StatusCode::BAD_REQUEST, "bad_request", NOT_NAMED));
    }
    let text = ask_session(ctx, want, path.clone()).await?;
    Ok((path, text))
}

/// Hand one request for files to the session, and wait for its worker's
/// text. `path` is the names walked down from the workspace, already
/// checked.
async fn ask_session(ctx: &AppCtx, want: Want, path: Vec<String>) -> Result<String, Response> {
    let (reply, answer) = oneshot::channel();
    let asked = WebInput::Files { want, path, reply };
    if ctx.inputs.try_send(asked).is_err() {
        return Err(busy());
    }
    match tokio::time::timeout(FILES_WAIT, answer).await {
        Ok(Ok(Ok(text))) => Ok(text),
        // The worker's own sentence: it names what is not shown, and why.
        Ok(Ok(Err(why))) => Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "not_shown",
            &project::clean(&why),
        )),
        _ => Err(busy()),
    }
}

/// A name as it is shown: cleaned, and on one line.
fn label(name: &str) -> String {
    project::clean(name)
        .replace('\n', "\\u{000A}")
        .replace('\t', "\\u{0009}")
}

async fn files_list(State(ctx): State<Arc<AppCtx>>, body: Bytes) -> Response {
    let text = match ask_files(&ctx, &body, Want::Folder).await {
        Ok((_, text)) => text,
        Err(refusal) => return refusal,
    };
    let Ok(listing) = files::Listing::from_worker(&text) else {
        return error(
            StatusCode::BAD_GATEWAY,
            "bad_answer",
            "The folder's listing was not understood.",
        );
    };
    json(&WireFolder {
        entries: listing
            .entries
            .into_iter()
            .map(|entry| WireFileEntry {
                label: label(&entry.name),
                size: (!entry.is_dir).then(|| files::human_size(entry.size_bytes)),
                is_dir: entry.is_dir,
                name: entry.name,
            })
            .collect(),
        truncated: listing.truncated,
    })
}

async fn files_read(State(ctx): State<Arc<AppCtx>>, body: Bytes) -> Response {
    let (path, text) = match ask_files(&ctx, &body, Want::Document).await {
        Ok(read) => read,
        Err(refusal) => return refusal,
    };
    let markdown = path
        .last()
        .is_some_and(|name| files::is_markdown_name(name));
    // A megabyte of Markdown is parsed off the async workers.
    let document = tokio::task::spawn_blocking(move || {
        if markdown {
            WireDocument::Markdown {
                blocks: project::markdown(&text),
            }
        } else {
            // A line end is a line end, however the file writes it.
            WireDocument::Text {
                text: project::clean(&text.replace("\r\n", "\n")),
            }
        }
    })
    .await;
    match document {
        Ok(document) => json(&document),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "ahma could not write its answer.",
        ),
    }
}

/// The files of the workspace whose path has what was typed after `@`
/// (SPEC R-GUI.14). The worker finds them, as it lists a folder: the best 50,
/// a match in the file's own name first, and whether more matched. A file is
/// sent with what naming it in a message writes, which is the terminal's own
/// rule (`ahma_tui::mention::written`), so the two surfaces write the same
/// text. One whose path cannot be shown as it is, is not sent: what goes in
/// the message must be what the row showed.
async fn files_find(State(ctx): State<Arc<AppCtx>>, body: Bytes) -> Response {
    const NOT_A_SEARCH: &str = "That is not a search for a file of this workspace.";
    let WireFilesFind { query } = match parse_body(&body, NOT_A_SEARCH) {
        Ok(find) => find,
        Err(refusal) => return refusal,
    };
    if query.chars().count() > QUERY_MAX_CHARS {
        return error(StatusCode::BAD_REQUEST, "bad_request", NOT_A_SEARCH);
    }
    // No names: the search is of the workspace itself.
    let text = match ask_session(&ctx, Want::Search(query), Vec::new()).await {
        Ok(text) => text,
        Err(refusal) => return refusal,
    };
    let Ok(listing) = files::Listing::from_worker(&text) else {
        return error(
            StatusCode::BAD_GATEWAY,
            "bad_answer",
            "The files found were not understood.",
        );
    };
    json(&WireFound {
        files: listing
            .entries
            .into_iter()
            .filter(|entry| !entry.is_dir && label(&entry.name) == entry.name)
            .filter_map(|entry| {
                Some(WireFoundFile {
                    written: ahma_tui::mention::written(&entry.name)?,
                    size: files::human_size(entry.size_bytes),
                    path: entry.name,
                })
            })
            .collect(),
        truncated: listing.truncated,
    })
}

async fn report(
    State(ctx): State<Arc<AppCtx>>,
    Extension(tab): Extension<TabId>,
    body: Bytes,
) -> Response {
    let report: WireReport = match parse_body(&body, "That is not a report.") {
        Ok(report) => report,
        Err(refusal) => return refusal,
    };
    // Dropped under load rather than waited for: the next report corrects it, and
    // a report that is late only delays a tab's standing, never grants one.
    match ctx.inputs.try_send(WebInput::Report { tab, report }) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => busy(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frontend::Region;
    use ahma_common::timeouts::{TestTimeouts, TimeoutCategory};
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request as HttpRequest};
    use http_body_util_lite::collect;
    use std::net::SocketAddr;
    use tower::ServiceExt;

    /// Just enough of a body collector for tests, without another dependency.
    mod http_body_util_lite {
        pub async fn collect(body: axum::body::Body) -> Vec<u8> {
            axum::body::to_bytes(body, usize::MAX)
                .await
                .map(|b| b.to_vec())
                .unwrap_or_default()
        }
    }

    struct Harness {
        ctx: Arc<AppCtx>,
        inputs: mpsc::Receiver<WebInput>,
        published: watch::Sender<Arc<Published>>,
        stop: Arc<watch::Sender<bool>>,
        code: Arc<std::sync::Mutex<String>>,
        paired_hook: Arc<std::sync::atomic::AtomicUsize>,
    }

    fn harness() -> Harness {
        harness_with(16)
    }

    fn harness_with(capacity: usize) -> Harness {
        harness_for(
            capacity,
            Pairing::Terminal,
            crate::auth::PairingPolicy::default(),
        )
    }

    fn harness_for(
        capacity: usize,
        pairing: Pairing,
        policy: crate::auth::PairingPolicy,
    ) -> Harness {
        let code = Arc::new(std::sync::Mutex::new(String::new()));
        let sink = code.clone();
        let auth = Arc::new(
            Auth::new(Arc::new(move |c: &str| {
                *sink.lock().unwrap() = c.to_string();
            }))
            .with_policy(policy),
        );
        let (inputs_tx, inputs_rx) = mpsc::channel(capacity);
        let (published_tx, published_rx) = watch::channel(Arc::new(Published::default()));
        let stop = Arc::new(watch::channel(false).0);
        let paired_hook = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = paired_hook.clone();
        Harness {
            ctx: Arc::new(AppCtx {
                auth,
                inputs: inputs_tx,
                published: published_rx,
                stop: stop.clone(),
                idle: Arc::new(crate::idle::Idle::new(std::time::Instant::now())),
                pairing,
                on_paired: Some(Arc::new(move || {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                })),
            }),
            inputs: inputs_rx,
            published: published_tx,
            stop,
            code,
            paired_hook,
        }
    }

    async fn try_pair(h: &Harness, code: &str) -> (StatusCode, serde_json::Value) {
        let r = send(
            &h.ctx,
            request(Method::POST, "/api/pair", HOST),
            &format!(r#"{{"code":"{code}"}}"#),
        )
        .await;
        let status = r.status();
        let body = serde_json::from_slice(&collect(r.into_body()).await).unwrap_or_default();
        (status, body)
    }

    const CLIPBOARD: Pairing = Pairing::Background { copied: true };
    const BURN: crate::auth::PairingPolicy = crate::auth::PairingPolicy {
        code_ttl: crate::auth::CODE_TTL,
        burn_on_reuse: true,
        pairing_closed: false,
    };

    /// The code was on the clipboard: when the human's paste finds it already
    /// used, someone else read it. The answer says so and the server stops.
    #[tokio::test]
    async fn a_reused_clipboard_code_stops_the_server_and_says_why() {
        let h = harness_for(16, CLIPBOARD, BURN);
        let code = h.code.lock().unwrap().replace('-', "");
        let (first, _) = try_pair(&h, &code).await;
        assert_eq!(first, StatusCode::OK);
        assert_eq!(
            h.paired_hook.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a pairing runs the hook that clears the clipboard"
        );
        let (status, body) = try_pair(&h, &code).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "reused");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("ahma web") && message.contains("--no-copy"),
            "{message}"
        );
        assert!(*h.stop.borrow(), "the server was told to stop");
    }

    /// In the background nobody can press Enter, and no new code can be shown:
    /// a lock or an expiry ends the server, and the page says to run it again.
    #[tokio::test]
    async fn a_lock_in_the_background_stops_the_server() {
        let h = harness_for(16, CLIPBOARD, BURN);
        let mut last = (StatusCode::OK, serde_json::Value::Null);
        for _ in 0..crate::auth::MISSES_BEFORE_LOCK {
            last = try_pair(&h, "WRONGCODE").await;
        }
        assert_eq!(last.0, StatusCode::LOCKED);
        let message = last.1["error"]["message"].as_str().unwrap();
        assert!(message.contains("run `ahma web` again"), "{message}");
        assert!(*h.stop.borrow());
    }

    #[tokio::test]
    async fn an_expired_code_in_the_background_stops_the_server() {
        let h = harness_for(
            16,
            CLIPBOARD,
            crate::auth::PairingPolicy {
                code_ttl: std::time::Duration::ZERO,
                burn_on_reuse: true,
                pairing_closed: false,
            },
        );
        let code = h.code.lock().unwrap().replace('-', "");
        let (status, body) = try_pair(&h, &code).await;
        assert_eq!(status, StatusCode::GONE);
        assert_eq!(body["error"]["code"], "expired");
        assert!(*h.stop.borrow());
    }

    /// `ahma desktop`'s server takes no codes at all: a process that finds
    /// its port gets a refusal, never a token.
    #[tokio::test]
    async fn a_linked_server_refuses_every_pairing() {
        let h = harness_for(
            16,
            Pairing::Linked,
            crate::auth::PairingPolicy {
                pairing_closed: true,
                ..crate::auth::PairingPolicy::default()
            },
        );
        let code = h.code.lock().unwrap().replace('-', "");
        let (status, body) = try_pair(&h, &code).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "closed");
        let (tab, token) = h.ctx.auth.mint_tab();
        assert_eq!(h.ctx.auth.authenticate(&token), Some(tab));
    }

    /// At a terminal the same lock waits for Enter, and the server stays.
    #[tokio::test]
    async fn a_lock_at_the_terminal_keeps_the_server() {
        let h = harness();
        for _ in 0..crate::auth::MISSES_BEFORE_LOCK {
            try_pair(&h, "WRONGCODE").await;
        }
        assert!(!*h.stop.borrow());
    }

    /// An open stream is a tab watching; the idle clock counts only when none
    /// is open.
    #[tokio::test]
    async fn an_open_stream_holds_off_the_idle_stop() {
        let mut h = harness();
        let token = paired(&h).await;
        h.published.send_replace(published(1, &[("log", "{}", 1)]));
        let later = std::time::Instant::now() + std::time::Duration::from_secs(3600);
        let r = send(&h.ctx, authed(Method::GET, "/api/events", &token), "").await;
        assert!(matches!(
            h.inputs.recv().await,
            Some(WebInput::TabOpened(_))
        ));
        assert!(
            !h.ctx.idle.due(later, std::time::Duration::from_secs(60)),
            "a tab is watching"
        );
        drop(r);
        let _ = tokio::time::timeout(
            TestTimeouts::get(TimeoutCategory::HttpRequest),
            h.inputs.recv(),
        )
        .await;
        assert!(h.ctx.idle.due(later, std::time::Duration::from_secs(60)));
    }

    fn request(method: Method, path: &str, host: &str) -> axum::http::request::Builder {
        HttpRequest::builder()
            .method(method)
            .uri(path)
            .header("host", host)
    }

    async fn send(
        ctx: &Arc<AppCtx>,
        builder: axum::http::request::Builder,
        body: &str,
    ) -> Response {
        let mut request = builder.body(Body::from(body.to_string())).unwrap();
        request.extensions_mut().insert(ConnectInfo(
            "127.0.0.1:40000".parse::<SocketAddr>().unwrap(),
        ));
        router(ctx.clone()).oneshot(request).await.unwrap()
    }

    const HOST: &str = "127.0.0.1:5000";

    async fn paired(h: &Harness) -> String {
        let code = h.code.lock().unwrap().replace('-', "");
        let r = send(
            &h.ctx,
            request(Method::POST, "/api/pair", HOST),
            &format!(r#"{{"code":"{code}"}}"#),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&collect(r.into_body()).await).unwrap();
        body["token"].as_str().unwrap().to_string()
    }

    fn authed(method: Method, path: &str, token: &str) -> axum::http::request::Builder {
        request(method, path, HOST).header("authorization", format!("Bearer {token}"))
    }

    // ── routes and credentials ───────────────────────────────────────────────

    /// Every route under `/api` except `/api/pair` refuses a request with no
    /// token, with a wrong one, and with another scheme — and says nothing about
    /// whether the route exists beyond that.
    #[tokio::test]
    async fn every_api_route_but_pair_wants_a_token() {
        let h = harness();
        for (method, path) in [
            (Method::GET, "/api/events"),
            (Method::POST, "/api/intent"),
            (Method::POST, "/api/report"),
            (Method::POST, "/api/files/list"),
            (Method::POST, "/api/files/read"),
            (Method::POST, "/api/files/find"),
            (Method::GET, "/api/nonexistent"),
            (Method::POST, "/api/anything/else"),
        ] {
            let r = send(&h.ctx, request(method.clone(), path, HOST), "{}").await;
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{method} {path}");
            for header_value in ["Bearer nope", "Bearer 1.deadbeef", "Basic abc", "bearer"] {
                let r = send(
                    &h.ctx,
                    request(method.clone(), path, HOST).header("authorization", header_value),
                    "{}",
                )
                .await;
                assert_eq!(
                    r.status(),
                    StatusCode::UNAUTHORIZED,
                    "{method} {path} {header_value}"
                );
            }
        }
    }

    /// The page needs no credential and carries no data, so it is served to a
    /// request without one; everything else under it is a 404, not a hint.
    #[tokio::test]
    async fn the_page_is_served_without_a_token_and_nothing_else_is() {
        let h = harness();
        for path in ["/", "/app.css", "/favicon.png", "/dist/main.js"] {
            let r = send(&h.ctx, request(Method::GET, path, HOST), "").await;
            assert_eq!(r.status(), StatusCode::OK, "{path}");
        }
        for path in [
            "/etc/passwd",
            "/dist/",
            "/dist/../Cargo.toml",
            "/index.html",
            "/api",
        ] {
            let r = send(&h.ctx, request(Method::GET, path, HOST), "").await;
            assert!(
                matches!(r.status(), StatusCode::NOT_FOUND | StatusCode::UNAUTHORIZED),
                "{path}: {}",
                r.status()
            );
        }
        let r = send(&h.ctx, request(Method::POST, "/", HOST), "").await;
        assert_eq!(
            r.status(),
            StatusCode::NOT_FOUND,
            "the page is read, not written"
        );
    }

    // ── the guard and the headers ────────────────────────────────────────────

    /// A request that is not from this page is refused before its credential is
    /// looked at: a foreign Host, a foreign Origin, a cross-site fetch — even
    /// with a perfectly good token, and without spending a pairing attempt.
    #[tokio::test]
    async fn a_request_that_is_not_from_this_page_is_refused_before_its_credential() {
        let h = harness();
        let token = paired(&h).await;
        let cases = [
            authed(Method::POST, "/api/intent", &token).header("host", "evil.example"),
            authed(Method::POST, "/api/intent", &token).header("origin", "http://127.0.0.1:9999"),
            authed(Method::POST, "/api/intent", &token).header("sec-fetch-site", "cross-site"),
            authed(Method::DELETE, "/api/intent", &token),
        ];
        for (i, builder) in cases.into_iter().enumerate() {
            // `header()` appends, so the first Host is the valid one: rebuild
            // the foreign-host case without it.
            let builder = if i == 0 {
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/api/intent")
                    .header("host", "evil.example")
                    .header("authorization", format!("Bearer {token}"))
            } else {
                builder
            };
            let r = send(&h.ctx, builder, r#"{"type":"cancel_turn"}"#).await;
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "case {i}");
        }

        // A page that is not this one cannot burn the human's pairing attempts.
        for _ in 0..30 {
            let r = send(
                &h.ctx,
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/api/pair")
                    .header("host", "evil.example")
                    .header("origin", "http://evil.example"),
                r#"{"code":"AAAAAAAA"}"#,
            )
            .await;
            assert_eq!(r.status(), StatusCode::FORBIDDEN);
        }
        let code = h.code.lock().unwrap().replace('-', "");
        let r = send(
            &h.ctx,
            request(Method::POST, "/api/pair", HOST),
            &format!(r#"{{"code":"{code}"}}"#),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK, "the real code still works");
    }

    /// Every answer says the same thing about what the page may load, and none
    /// is cacheable or cross-origin readable — the page, an API answer, a
    /// refusal and a 404 alike.
    #[tokio::test]
    async fn every_response_carries_the_policy() {
        let h = harness();
        let token = paired(&h).await;
        let responses = [
            send(&h.ctx, request(Method::GET, "/", HOST), "").await,
            send(&h.ctx, request(Method::GET, "/missing", HOST), "").await,
            send(&h.ctx, request(Method::POST, "/api/intent", HOST), "{}").await,
            send(
                &h.ctx,
                authed(Method::POST, "/api/intent", &token),
                r#"{"type":"nonsense"}"#,
            )
            .await,
            send(
                &h.ctx,
                HttpRequest::builder()
                    .uri("/")
                    .header("host", "evil.example"),
                "",
            )
            .await,
        ];
        for r in responses {
            let headers = r.headers();
            assert_eq!(
                headers.get("content-security-policy").unwrap(),
                headers::CONTENT_SECURITY_POLICY,
                "{}",
                r.status()
            );
            assert_eq!(headers.get("cache-control").unwrap(), "no-store");
            assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");
            assert!(
                headers.get("access-control-allow-origin").is_none(),
                "never a CORS header"
            );
        }
    }

    // ── pairing ──────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn pairing_gives_a_token_that_works_and_a_wrong_code_does_not() {
        let h = harness();
        let wrong = send(
            &h.ctx,
            request(Method::POST, "/api/pair", HOST),
            r#"{"code":"AAAA-AAAA"}"#,
        )
        .await;
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
        let body = String::from_utf8(collect(wrong.into_body()).await).unwrap();
        assert!(body.contains("wrong_code"), "{body}");

        let token = paired(&h).await;
        assert_eq!(token.split_once('.').unwrap().1.len(), 64);
        let r = send(
            &h.ctx,
            authed(Method::POST, "/api/report", &token),
            r#"{"type":"gate_hidden","decision_id":"x"}"#,
        )
        .await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);

        // Not JSON, an unknown field and an oversized body are refused.
        for bad in ["code=1", r#"{"code":"x","extra":1}"#, "[]", ""] {
            let r = send(&h.ctx, request(Method::POST, "/api/pair", HOST), bad).await;
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{bad:?}");
        }
        let huge = format!(r#"{{"code":"{}"}}"#, "A".repeat(MAX_BODY + 10));
        let r = send(&h.ctx, request(Method::POST, "/api/pair", HOST), &huge).await;
        assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    // ── request bodies ───────────────────────────────────────────────────────

    #[derive(Debug, PartialEq, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Probe {
        name: String,
    }

    async fn error_code(r: Response) -> (StatusCode, String) {
        let status = r.status();
        let body: serde_json::Value =
            serde_json::from_slice(&collect(r.into_body()).await).unwrap_or_default();
        (
            status,
            body["error"]["code"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        )
    }

    /// A body becomes a request only when it is within the cap and is exactly
    /// the type asked for. The cap holds here too, without the router's layer
    /// in front of it, and a refusal is an answer, never a panic.
    #[tokio::test]
    async fn a_body_is_parsed_only_within_the_cap_and_as_the_type_asked_for() {
        assert_eq!(
            parse_body::<Probe>(br#"{"name":"a"}"#, "shape").ok(),
            Some(Probe { name: "a".into() })
        );

        for bad in [
            "",
            "name=a",
            "[]",
            r#"{"name":1}"#,
            r#"{"name":"a","extra":1}"#,
            r#"{"name":"a"} trailing"#,
        ] {
            let refusal = parse_body::<Probe>(bad.as_bytes(), "Send a name.").unwrap_err();
            let status = refusal.status();
            let body = String::from_utf8(collect(refusal.into_body()).await).unwrap();
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad:?}");
            assert!(body.contains("bad_request"), "{bad:?}: {body}");
            assert!(
                body.contains("Send a name."),
                "the route's own sentence: {body}"
            );
        }

        // One byte over, and well formed: refused for its length alone.
        let at_cap = format!(r#"{{"name":"{}"}}"#, "a".repeat(MAX_BODY - 11));
        assert_eq!(at_cap.len(), MAX_BODY);
        assert!(parse_body::<Probe>(at_cap.as_bytes(), "shape").is_ok());
        let over = format!(r#"{{"name":"{}"}}"#, "a".repeat(MAX_BODY - 10));
        let refusal = parse_body::<Probe>(over.as_bytes(), "shape").unwrap_err();
        assert_eq!(
            error_code(refusal).await,
            (StatusCode::PAYLOAD_TOO_LARGE, "too_large".to_string())
        );
    }

    /// Every route that reads a body refuses one over the cap, with or without
    /// a session, and a well-formed one at that: the length is what is refused.
    #[tokio::test]
    async fn every_route_that_reads_a_body_refuses_one_over_the_cap() {
        let h = harness();
        let token = paired(&h).await;
        let pad = "A".repeat(MAX_BODY + 10);
        let bodies = [
            ("/api/pair", format!(r#"{{"code":"{pad}"}}"#)),
            (
                "/api/intent",
                format!(r#"{{"type":"submit","text":"{pad}"}}"#),
            ),
            (
                "/api/report",
                format!(r#"{{"type":"gate_hidden","decision_id":"{pad}"}}"#),
            ),
            ("/api/files/list", format!(r#"{{"path":["{pad}"]}}"#)),
            ("/api/files/read", format!(r#"{{"path":["{pad}"]}}"#)),
            ("/api/files/find", format!(r#"{{"query":"{pad}"}}"#)),
        ];
        for (path, body) in &bodies {
            let builder = match *path {
                "/api/pair" => request(Method::POST, path, HOST),
                _ => authed(Method::POST, path, &token),
            };
            let r = send(&h.ctx, builder, body).await;
            assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE, "{path}");
        }

        // The list above is every route that takes a body: a new one is added
        // to both, or this fails.
        let production = include_str!("server.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap_or_default();
        assert_eq!(
            production.matches("body: Bytes").count(),
            bodies.len(),
            "a route reads a body and is not in this test"
        );
    }

    /// Nothing in the server parses a body but `parse_body`, so the cap and
    /// the strict type cannot be skipped by a route that parses for itself.
    #[test]
    fn one_function_parses_a_request_body() {
        let production = include_str!("server.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap_or_default();
        assert_eq!(
            production.matches("serde_json::from_").count(),
            1,
            "parse a request body with `parse_body`"
        );
    }

    #[tokio::test]
    async fn repeated_wrong_codes_lock_pairing_with_a_message_that_says_how_to_unlock() {
        let h = harness();
        let mut last = StatusCode::OK;
        let mut body = String::new();
        for _ in 0..crate::auth::MISSES_BEFORE_LOCK {
            let r = send(
                &h.ctx,
                request(Method::POST, "/api/pair", HOST),
                r#"{"code":"WRONGCDE"}"#,
            )
            .await;
            last = r.status();
            body = String::from_utf8(collect(r.into_body()).await).unwrap();
        }
        assert_eq!(last, StatusCode::LOCKED);
        assert!(
            body.contains("locked") && body.contains("terminal"),
            "{body}"
        );
    }

    // ── intents and reports ──────────────────────────────────────────────────

    /// A request the page cannot make (an unknown intent, an extra field, an
    /// answer no question has) is a 400 before it reaches the session. An
    /// answer that is saved is not one of these (SPEC R-GUI.16): it reaches
    /// the session, which decides whether it may be given (R-GUI.9).
    #[tokio::test]
    async fn an_intent_outside_the_allow_list_never_reaches_the_session() {
        let mut h = harness();
        let token = paired(&h).await;
        for bad in [
            r#"{"type":"run_host_command","command":"id"}"#,
            r#"{"type":"answer_web_approval","decision_id":"d","answer":"forever"}"#,
            r#"{"type":"answer_web_approval","decision_id":"d","answer":"always","confirmed":true}"#,
            r#"{"type":"submit","text":"x","persist":true}"#,
            r#"not json"#,
        ] {
            let r = send(&h.ctx, authed(Method::POST, "/api/intent", &token), bad).await;
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{bad}");
        }
        assert!(h.inputs.try_recv().is_err(), "nothing was forwarded");
    }

    /// An accepted intent is the session's to answer; its refusal reaches the
    /// page as the typed error the contract names. The first press of an
    /// answer that is saved is not a refusal (SPEC R-GUI.16): it is a 202
    /// with no body, so the page shows no error and draws the step it is
    /// sent. A press that would save too early is a refusal, in words.
    #[tokio::test]
    async fn the_sessions_answer_to_an_intent_is_the_pages() {
        let mut h = harness();
        let token = paired(&h).await;
        for (outcome, status, code) in [
            (Ok(()), StatusCode::NO_CONTENT, ""),
            (Err(IntentError::Stale), StatusCode::CONFLICT, "stale"),
            (
                Err(IntentError::NotArmed),
                StatusCode::CONFLICT,
                "not_armed",
            ),
            (
                Err(IntentError::NotAllowed),
                StatusCode::FORBIDDEN,
                "not_allowed",
            ),
            (
                Err(IntentError::NotOffered),
                StatusCode::BAD_REQUEST,
                "bad_request",
            ),
            (Err(IntentError::Nothing), StatusCode::CONFLICT, "nothing"),
            // In the words a human acts on: the page shows them as they are.
            (
                Err(IntentError::TurnRunning),
                StatusCode::CONFLICT,
                "A reply is still coming. Stop it, or wait",
            ),
            (Err(IntentError::NeedsConfirm), StatusCode::ACCEPTED, ""),
            (
                Err(IntentError::SaveLineNotRead),
                StatusCode::CONFLICT,
                "Read what this answer saves first",
            ),
        ] {
            let request = send(
                &h.ctx,
                authed(Method::POST, "/api/intent", &token),
                r#"{"type":"cancel_turn"}"#,
            );
            let answer = async {
                match h.inputs.recv().await {
                    Some(WebInput::Intent { reply, .. }) => {
                        let _ = reply.send(outcome);
                    }
                    _ => panic!("an intent was forwarded"),
                }
            };
            let (r, ()) = tokio::join!(request, answer);
            assert_eq!(r.status(), status, "{code}");
            let body = String::from_utf8(collect(r.into_body()).await).unwrap();
            if code.is_empty() {
                assert!(body.is_empty(), "nothing is said: {body}");
            } else {
                assert!(body.contains(code), "{body}");
            }
        }
    }

    /// A busy session is said to be busy, not waited on for ever.
    #[tokio::test]
    async fn a_full_queue_is_a_busy_not_a_hang() {
        let h = harness_with(1);
        let token = paired(&h).await;
        // The queue is full: nothing has taken what is in it.
        h.ctx
            .inputs
            .try_send(WebInput::TabClosed(TabId(9)))
            .unwrap();
        let r = send(
            &h.ctx,
            authed(Method::POST, "/api/intent", &token),
            r#"{"type":"cancel_turn"}"#,
        )
        .await;
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        let r = send(
            &h.ctx,
            authed(Method::POST, "/api/report", &token),
            r#"{"type":"gate_hidden","decision_id":"x"}"#,
        )
        .await;
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    // ── the workspace's files ────────────────────────────────────────────────

    /// Answer the next thing the handlers forward as the session would, and
    /// return what was asked: which kind, and the names.
    async fn answer_files(
        inputs: &mut mpsc::Receiver<WebInput>,
        with: Result<&str, &str>,
    ) -> (ahma_tui::files::Want, Vec<String>) {
        match inputs.recv().await {
            Some(WebInput::Files { want, path, reply }) => {
                let _ = reply.send(with.map(str::to_string).map_err(str::to_string));
                (want, path)
            }
            _ => panic!("a files request was forwarded"),
        }
    }

    async fn body_json(r: Response) -> serde_json::Value {
        serde_json::from_slice(&collect(r.into_body()).await).unwrap()
    }

    /// A folder is the worker's listing, made safe to show: a name is sent
    /// as it is, to ask with, and cleaned, to show; a file has its size as a
    /// person reads it. The page named the folder as names, and those are
    /// what the session is asked for.
    #[tokio::test]
    async fn a_folder_is_the_workers_listing_made_safe_to_show() {
        use ahma_tui::files::Want;
        let mut h = harness();
        let token = paired(&h).await;
        let listing = serde_json::json!({
            "path": "/ws/docs",
            "entries": [
                {"name": "plans", "is_dir": true, "size_bytes": 0},
                {"name": "evil\u{202e}txt.exe\nx", "is_dir": false, "size_bytes": 4200},
            ],
            "truncated": true,
        })
        .to_string();

        let request = send(
            &h.ctx,
            authed(Method::POST, "/api/files/list", &token),
            r#"{"path":["docs"]}"#,
        );
        let (r, asked) = tokio::join!(request, answer_files(&mut h.inputs, Ok(&listing)));
        assert_eq!(asked, (Want::Folder, vec!["docs".to_string()]));
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers().get("content-type").unwrap(), "application/json");
        assert_eq!(
            body_json(r).await,
            serde_json::json!({
                "entries": [
                    {"name": "plans", "label": "plans", "is_dir": true, "size": null},
                    {
                        "name": "evil\u{202e}txt.exe\nx",
                        "label": "evil\\u{202E}txt.exe\\u{000A}x",
                        "is_dir": false,
                        "size": "4.2 kB",
                    },
                ],
                "truncated": true,
            })
        );

        // The workspace itself is no names at all.
        let request = send(
            &h.ctx,
            authed(Method::POST, "/api/files/list", &token),
            r#"{"path":[]}"#,
        );
        let empty = r#"{"path":"/ws","entries":[],"truncated":false}"#;
        let (r, asked) = tokio::join!(request, answer_files(&mut h.inputs, Ok(empty)));
        assert_eq!(asked, (Want::Folder, vec![]));
        assert_eq!(
            body_json(r).await,
            serde_json::json!({"entries": [], "truncated": false})
        );
    }

    /// A Markdown document is the tree of blocks a reply is, never markup;
    /// any other text is cleaned, with its line ends as line ends.
    #[tokio::test]
    async fn a_document_is_blocks_when_markdown_and_cleaned_text_otherwise() {
        use ahma_tui::files::Want;
        let mut h = harness();
        let token = paired(&h).await;

        let request = send(
            &h.ctx,
            authed(Method::POST, "/api/files/read", &token),
            r#"{"path":["docs","Guide.MD"]}"#,
        );
        let text = "# Title\r\n\r\nSome **bold** <script>x</script>\r\n";
        let (r, asked) = tokio::join!(request, answer_files(&mut h.inputs, Ok(text)));
        assert_eq!(
            asked,
            (
                Want::Document,
                vec!["docs".to_string(), "Guide.MD".to_string()]
            )
        );
        assert_eq!(r.status(), StatusCode::OK);
        let body = body_json(r).await;
        assert_eq!(body["kind"], "markdown");
        assert_eq!(body["blocks"][0]["t"], "heading");
        assert_eq!(body["blocks"][0]["spans"][0]["s"], "Title");
        let flat = body.to_string();
        assert!(flat.contains(r#""strong":true"#), "{flat}");
        assert!(flat.contains("<script>"), "raw HTML is text: {flat}");

        let request = send(
            &h.ctx,
            authed(Method::POST, "/api/files/read", &token),
            r#"{"path":["notes.txt"]}"#,
        );
        let text = "one\r\n\ttwo **x**\u{1b}[31m\u{202e}\n";
        let (r, _) = tokio::join!(request, answer_files(&mut h.inputs, Ok(text)));
        assert_eq!(
            body_json(r).await,
            serde_json::json!({
                "kind": "text",
                "text": "one\n\ttwo **x**\\u{001B}[31m\\u{202E}\n",
            })
        );
    }

    /// What the worker will not show is its own sentence, cleaned, as a
    /// typed error; an answer that is not a listing is said to be one.
    #[tokio::test]
    async fn what_the_worker_will_not_show_is_its_sentence() {
        let mut h = harness();
        let token = paired(&h).await;
        for (route, body) in [
            ("/api/files/list", r#"{"path":["target"]}"#),
            ("/api/files/read", r#"{"path":["big.md"]}"#),
            ("/api/files/find", r#"{"query":"big"}"#),
        ] {
            let request = send(&h.ctx, authed(Method::POST, route, &token), body);
            let why = "/ws/it is not shown\u{202e}";
            let (r, _) = tokio::join!(request, answer_files(&mut h.inputs, Err(why)));
            assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY, "{route}");
            assert_eq!(
                body_json(r).await,
                serde_json::json!({"error": {
                    "code": "not_shown",
                    "message": "/ws/it is not shown\\u{202E}",
                }}),
            );
        }

        for (route, body) in [
            ("/api/files/list", r#"{"path":[]}"#),
            ("/api/files/find", r#"{"query":"big"}"#),
        ] {
            let request = send(&h.ctx, authed(Method::POST, route, &token), body);
            let (r, _) = tokio::join!(request, answer_files(&mut h.inputs, Ok("not a listing")));
            assert_eq!(r.status(), StatusCode::BAD_GATEWAY, "{route}");
            assert_eq!(body_json(r).await["error"]["code"], "bad_answer");
        }
    }

    /// A path that is not names below the workspace is refused here: the
    /// session is never asked. A document needs a name.
    #[tokio::test]
    async fn a_path_that_is_not_names_never_reaches_the_session() {
        let mut h = harness();
        let token = paired(&h).await;
        let sep = std::path::MAIN_SEPARATOR;
        let joined = serde_json::json!({ "path": [format!("a{sep}b")] }).to_string();
        for route in ["/api/files/list", "/api/files/read"] {
            for body in [
                r#"{"path":[".."]}"#,
                r#"{"path":["docs",".."]}"#,
                r#"{"path":["."]}"#,
                r#"{"path":[""]}"#,
                r#"{"path":["a/b"]}"#,
                joined.as_str(),
                r#"{"path":"docs"}"#,
                r#"{"path":[],"root":"/"}"#,
                r#"{"path":[1]}"#,
                r#"{}"#,
                "not json",
            ] {
                let r = send(&h.ctx, authed(Method::POST, route, &token), body).await;
                assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{route} {body}");
                assert_eq!(body_json(r).await["error"]["code"], "bad_request");
            }
        }
        let r = send(
            &h.ctx,
            authed(Method::POST, "/api/files/read", &token),
            r#"{"path":[]}"#,
        )
        .await;
        assert_eq!(
            r.status(),
            StatusCode::BAD_REQUEST,
            "a document needs a name"
        );
        assert!(h.inputs.try_recv().is_err(), "nothing was forwarded");
    }

    /// A search is asked of the session as one, of the whole workspace, and
    /// what the worker found is sent made safe (SPEC R-GUI.14): a file with
    /// its path, what naming it in a message writes, and its size. A file
    /// whose path cannot be shown as it is, is left out, and so is anything
    /// that is not a file.
    #[tokio::test]
    async fn the_files_found_are_sent_with_what_naming_one_writes() {
        use ahma_tui::files::Want;
        let mut h = harness();
        let token = paired(&h).await;
        let found = serde_json::json!({
            "path": "/ws",
            "entries": [
                {"name": "docs/plan.md", "is_dir": false, "size_bytes": 4200},
                {"name": "my notes/plan b.md", "is_dir": false, "size_bytes": 10},
                {"name": "src/pla\u{202e}n.rs", "is_dir": false, "size_bytes": 10},
                {"name": "a\u{200d}plan.md", "is_dir": false, "size_bytes": 10},
                {"name": "plan\nb.md", "is_dir": false, "size_bytes": 10},
                {"name": "plans", "is_dir": true, "size_bytes": 0},
            ],
            "truncated": true,
        })
        .to_string();

        let request = send(
            &h.ctx,
            authed(Method::POST, "/api/files/find", &token),
            r#"{"query":"pla"}"#,
        );
        let (r, asked) = tokio::join!(request, answer_files(&mut h.inputs, Ok(&found)));
        assert_eq!(asked, (Want::Search("pla".to_string()), vec![]));
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers().get("content-type").unwrap(), "application/json");
        assert_eq!(
            body_json(r).await,
            serde_json::json!({
                "files": [
                    {"path": "docs/plan.md", "written": "docs/plan.md", "size": "4.2 kB"},
                    {
                        "path": "my notes/plan b.md",
                        "written": "`my notes/plan b.md`",
                        "size": "10 B",
                    },
                ],
                "truncated": true,
            })
        );

        // Nothing typed yet is a search too: the worker's first files.
        let request = send(
            &h.ctx,
            authed(Method::POST, "/api/files/find", &token),
            r#"{"query":""}"#,
        );
        let empty = r#"{"path":"/ws","entries":[],"truncated":false}"#;
        let (r, asked) = tokio::join!(request, answer_files(&mut h.inputs, Ok(empty)));
        assert_eq!(asked, (Want::Search(String::new()), vec![]));
        assert_eq!(
            body_json(r).await,
            serde_json::json!({"files": [], "truncated": false})
        );
    }

    /// A search that is not one never reaches the session: a body of another
    /// shape, a field the route does not name (a place above all), and text
    /// too long to be part of a name.
    #[tokio::test]
    async fn a_search_that_is_not_one_never_reaches_the_session() {
        use ahma_tui::files::Want;
        let mut h = harness();
        let token = paired(&h).await;
        let long = serde_json::json!({ "query": "a".repeat(QUERY_MAX_CHARS + 1) }).to_string();
        for body in [
            r#"{}"#,
            r#"{"query":7}"#,
            r#"{"query":["a"]}"#,
            r#"{"query":"a","path":[]}"#,
            r#"{"query":"a","root":"/"}"#,
            r#"{"path":[]}"#,
            "not json",
            long.as_str(),
        ] {
            let r = send(
                &h.ctx,
                authed(Method::POST, "/api/files/find", &token),
                body,
            )
            .await;
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body_json(r).await["error"]["code"], "bad_request");
        }
        // A folder and a document take no search.
        for route in ["/api/files/list", "/api/files/read"] {
            let r = send(
                &h.ctx,
                authed(Method::POST, route, &token),
                r#"{"path":["a.md"],"query":"a"}"#,
            )
            .await;
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{route}");
        }
        assert!(h.inputs.try_recv().is_err(), "nothing was forwarded");

        // The limit counts characters, not bytes.
        let at_limit = "\u{e9}".repeat(QUERY_MAX_CHARS);
        let body = serde_json::json!({ "query": &at_limit }).to_string();
        let request = send(
            &h.ctx,
            authed(Method::POST, "/api/files/find", &token),
            &body,
        );
        let empty = r#"{"path":"/ws","entries":[],"truncated":false}"#;
        let (r, asked) = tokio::join!(request, answer_files(&mut h.inputs, Ok(empty)));
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(asked.0, Want::Search(at_limit));
    }

    /// A session that is busy, or gone before it answered, is said to be
    /// busy; the request does not hang.
    #[tokio::test]
    async fn a_files_request_a_session_does_not_answer_is_a_busy() {
        let mut h = harness_with(1);
        let token = paired(&h).await;
        let routes = [
            ("/api/files/list", r#"{"path":[]}"#),
            ("/api/files/read", r#"{"path":["a.md"]}"#),
            ("/api/files/find", r#"{"query":"a"}"#),
        ];
        // Taken, and dropped unanswered.
        for (route, body) in routes {
            let request = send(&h.ctx, authed(Method::POST, route, &token), body);
            let dropped = async { drop(h.inputs.recv().await) };
            let (r, ()) = tokio::join!(request, dropped);
            assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE, "{route}");
            assert_eq!(body_json(r).await["error"]["code"], "busy");
        }

        // The queue is full: nothing has taken what is in it.
        h.ctx
            .inputs
            .try_send(WebInput::TabClosed(TabId(9)))
            .unwrap();
        for (route, body) in routes {
            let r = send(&h.ctx, authed(Method::POST, route, &token), body).await;
            assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE, "{route}");
        }
    }

    // ── the stream ───────────────────────────────────────────────────────────

    fn published(rev: u64, regions: &[(&'static str, &str, u64)]) -> Arc<Published> {
        Arc::new(Published {
            rev,
            regions: regions
                .iter()
                .map(|(name, json, changed)| Region {
                    name,
                    json: json.to_string(),
                    changed: *changed,
                })
                .collect(),
        })
    }

    /// The first view carries every region; a later one only the regions that
    /// changed after the last revision sent.
    #[test]
    fn a_view_carries_the_regions_that_changed_and_the_first_carries_all() {
        let p = published(
            5,
            &[
                ("header", r#"{"a":1}"#, 1),
                ("gates", r#"{"waiting":0,"top":null}"#, 5),
            ],
        );
        assert_eq!(
            view_json(&p, None),
            r#"{"protocol":1,"rev":5,"header":{"a":1},"gates":{"waiting":0,"top":null}}"#
        );
        assert_eq!(
            view_json(&p, Some(3)),
            r#"{"protocol":1,"rev":5,"gates":{"waiting":0,"top":null}}"#
        );
        assert_eq!(view_json(&p, Some(5)), r#"{"protocol":1,"rev":5}"#);
        let parsed: serde_json::Value = serde_json::from_str(&view_json(&p, None)).unwrap();
        assert_eq!(parsed["protocol"], 1);
    }

    /// A stream opens with the whole view, then sends what changes, and says
    /// `bye` when the session ends so the page stops reconnecting. The tab is
    /// announced to the frontend before the first view goes out.
    #[tokio::test]
    async fn the_stream_sends_the_view_then_changes_then_bye() {
        use futures::StreamExt;
        let mut h = harness();
        let token = paired(&h).await;
        h.published.send_replace(published(
            1,
            &[
                ("header", r#"{"workspace":"/w"}"#, 1),
                ("log", r#"{"lines":[]}"#, 1),
            ],
        ));

        let r = send(&h.ctx, authed(Method::GET, "/api/events", &token), "").await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(
            r.headers().get("content-type").unwrap(),
            "text/event-stream"
        );
        assert!(matches!(
            h.inputs.recv().await,
            Some(WebInput::TabOpened(_))
        ));

        let mut body = r.into_body().into_data_stream();
        let mut next = async || {
            let chunk =
                tokio::time::timeout(TestTimeouts::get(TimeoutCategory::HttpRequest), body.next())
                    .await
                    .expect("an event arrives")
                    .expect("the stream is open")
                    .expect("a chunk");
            String::from_utf8(chunk.to_vec()).unwrap()
        };
        let first = next().await;
        assert!(first.contains("event: view"), "{first}");
        assert!(
            first.contains(r#""header":{"workspace":"/w"}"#) && first.contains(r#""log":"#),
            "{first}"
        );

        h.published.send_replace(published(
            2,
            &[
                ("header", r#"{"workspace":"/w"}"#, 1),
                ("log", r#"{"lines":["x"]}"#, 2),
            ],
        ));
        let second = next().await;
        assert!(second.contains(r#""log":{"lines":["x"]}"#), "{second}");
        assert!(
            !second.contains(r#""header""#),
            "the header did not change: {second}"
        );

        drop(h.published);
        let last = next().await;
        assert!(last.contains("event: bye"), "{last}");
    }

    /// Stopping the server ends every open stream with `bye`. Graceful shutdown
    /// waits for in-flight responses, and an event stream never finishes on its
    /// own: without this, stopping with a tab open waited for the browser, and
    /// the page was never told the server had gone.
    #[tokio::test]
    async fn stopping_the_server_says_bye_and_ends_an_open_stream() {
        use futures::StreamExt;
        let mut h = harness();
        let token = paired(&h).await;
        h.published.send_replace(published(1, &[("log", "{}", 1)]));
        let r = send(&h.ctx, authed(Method::GET, "/api/events", &token), "").await;
        assert!(matches!(
            h.inputs.recv().await,
            Some(WebInput::TabOpened(_))
        ));
        let mut body = r.into_body().into_data_stream();
        let wait = TestTimeouts::get(TimeoutCategory::HttpRequest);
        let first = tokio::time::timeout(wait, body.next()).await.unwrap();
        assert!(first.is_some(), "the first view arrives");

        h.stop.send_replace(true);
        let bye = tokio::time::timeout(wait, body.next())
            .await
            .expect("bye arrives after stop")
            .expect("the stream is still open for bye")
            .expect("a chunk");
        let bye = String::from_utf8(bye.to_vec()).unwrap();
        assert!(bye.contains("event: bye"), "{bye}");
        let end = tokio::time::timeout(wait, body.next())
            .await
            .expect("the stream ends after bye");
        assert!(end.is_none(), "nothing follows bye");
    }

    /// A stream that goes away tells the frontend, so the session can stop being
    /// a viewer, and its token starts the reconnect grace.
    #[tokio::test]
    async fn a_dropped_stream_tells_the_frontend() {
        let mut h = harness();
        let token = paired(&h).await;
        h.published.send_replace(published(1, &[("log", "{}", 1)]));
        let r = send(&h.ctx, authed(Method::GET, "/api/events", &token), "").await;
        assert!(matches!(
            h.inputs.recv().await,
            Some(WebInput::TabOpened(_))
        ));
        drop(r);
        match tokio::time::timeout(
            TestTimeouts::get(TimeoutCategory::HttpRequest),
            h.inputs.recv(),
        )
        .await
        {
            Ok(Some(WebInput::TabClosed(_))) => {}
            other => panic!("the frontend is told the tab went: {}", other.is_ok()),
        }
    }
}
