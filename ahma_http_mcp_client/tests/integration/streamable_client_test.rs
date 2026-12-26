//! In-process tests for the shared MCP Streamable-HTTP client.
//!
//! Each test runs the real client against a minimal in-process axum mock
//! server (no subprocesses), pinning the handshake hard invariant: SSE stream
//! open BEFORE `notifications/initialized`, `roots/list` answered with the
//! same id, and the 409/`-32001` sandbox gate surfaced per retry policy.

use ahma_common::timeouts::TestTimeouts;
use ahma_http_mcp_client::streamable::{
    ConflictRetryPolicy, ConnectOptions, Connector, StreamableHttpMcpClient, ToolCallOutcome,
    parse_tools_list,
};
use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

// ─── Mock server plumbing ────────────────────────────────────────────────────

#[derive(Clone, Default)]
struct MockState {
    /// True once the GET /mcp SSE handler has accepted the stream.
    sse_connected: Arc<AtomicBool>,
    /// Value of `sse_connected` when `notifications/initialized` first arrived.
    sse_ready_at_initialized: Arc<Mutex<Option<bool>>>,
    /// Recorded roots/list *response* posted back by the client.
    roots_answer: Arc<Mutex<Option<Value>>>,
    /// How many GET /mcp (SSE) requests arrived.
    sse_gets: Arc<AtomicUsize>,
    /// How many `tools/call` POSTs arrived.
    tool_calls: Arc<AtomicUsize>,
    /// How many leading `tools/call`s should answer 409.
    conflicts_before_success: Arc<AtomicUsize>,
    /// Recorded DELETE session ids.
    deleted_sessions: Arc<Mutex<Vec<String>>>,
    /// JSON-RPC ids carried by every `tools/call` POST, in arrival order.
    tool_call_ids: Arc<Mutex<Vec<Value>>>,
}

fn is_roots_response(method: &str, body: &Value) -> bool {
    method.is_empty() && body.pointer("/result/roots").is_some()
}

fn mock_initialize_response(id: Value, session_id: &str) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert("mcp-session-id", session_id.parse().expect("header"));
    (
        StatusCode::OK,
        headers,
        Json(json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
    )
        .into_response()
}

fn mock_initialized_response(st: &MockState) -> Response {
    let connected = st.sse_connected.load(Ordering::SeqCst);
    st.sse_ready_at_initialized.lock().get_or_insert(connected);
    StatusCode::ACCEPTED.into_response()
}

fn mock_tools_call_response(st: &MockState, id: Value) -> Response {
    st.tool_calls.fetch_add(1, Ordering::SeqCst);
    st.tool_call_ids.lock().push(id.clone());
    let remaining = st.conflicts_before_success.load(Ordering::SeqCst);
    if remaining > 0 {
        st.conflicts_before_success.fetch_sub(1, Ordering::SeqCst);
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32001, "message": "Sandbox initializing" }
            })),
        )
            .into_response();
    }
    Json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "content": [{ "type": "text", "text": "tool-ok" }] }
    }))
    .into_response()
}

fn mock_tools_list_response(id: Value) -> Response {
    Json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "tools": [
            { "name": "alpha", "description": "d", "inputSchema": { "type": "object" } },
            { "name": "beta" },
            { "description": "nameless — must be skipped" }
        ] }
    }))
    .into_response()
}

async fn mock_post(State(st): State<MockState>, Json(body): Json<Value>) -> Response {
    let method = body.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let id = body.get("id").cloned().unwrap_or(Value::Null);

    // A client roots/list *response* carries result.roots and no method.
    if is_roots_response(method, &body) {
        *st.roots_answer.lock() = Some(body);
        return StatusCode::ACCEPTED.into_response();
    }

    match method {
        "initialize" => mock_initialize_response(id, "mock-session"),
        "notifications/initialized" => mock_initialized_response(&st),
        "tools/call" => mock_tools_call_response(&st, id),
        "tools/list" => mock_tools_list_response(id),
        _ => Json(json!({ "jsonrpc": "2.0", "id": id, "result": null })).into_response(),
    }
}

/// SSE endpoint: emits a roots/list request, then (after a beat) a
/// sandbox/configured notification and a custom notification, then holds the
/// stream open.
async fn mock_sse(State(st): State<MockState>) -> Response {
    st.sse_gets.fetch_add(1, Ordering::SeqCst);
    // Simulate connection-setup latency to widen the race window a
    // fire-and-forget client would lose.
    tokio::time::sleep(TestTimeouts::scale_millis(100)).await;
    st.sse_connected.store(true, Ordering::SeqCst);

    use futures::StreamExt;
    let roots_req = "data: {\"jsonrpc\":\"2.0\",\"id\":\"r1\",\"method\":\"roots/list\"}\n\n";
    let configured =
        "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/sandbox/configured\"}\n\n";
    let custom = "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/custom\",\"params\":{\"k\":\"v\"}}\n\n";
    let s1 = futures::stream::once(async move {
        Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(roots_req))
    });
    let s2 = futures::stream::once(async move {
        tokio::time::sleep(TestTimeouts::scale_millis(50)).await;
        Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(configured))
    });
    let s3 = futures::stream::once(async move {
        Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(custom))
    });
    let tail = futures::stream::pending::<Result<axum::body::Bytes, std::convert::Infallible>>();
    let stream = s1.chain(s2).chain(s3).chain(tail);
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        axum::body::Body::from_stream(stream),
    )
        .into_response()
}

async fn mock_delete(State(st): State<MockState>, headers: HeaderMap) -> StatusCode {
    if let Some(sid) = headers.get("mcp-session-id").and_then(|v| v.to_str().ok()) {
        st.deleted_sessions.lock().push(sid.to_string());
    }
    StatusCode::OK
}

async fn spawn_router(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let port = listener.local_addr().expect("local_addr").port();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://127.0.0.1:{port}/mcp"), handle)
}

async fn spawn_mock(state: MockState) -> (String, tokio::task::JoinHandle<()>) {
    let router = Router::new()
        .route("/mcp", post(mock_post).get(mock_sse).delete(mock_delete))
        .with_state(state);
    spawn_router(router).await
}

fn attach_client(mcp_url: &str, session_id: &str) -> StreamableHttpMcpClient {
    StreamableHttpMcpClient::attach(
        reqwest::Client::new(),
        mcp_url,
        session_id,
        ahma_common::mcp_protocol::DEFAULT_NEGOTIATED_PROTOCOL_VERSION,
    )
}

fn connector(mcp_url: &str) -> Connector {
    let post_client = reqwest::Client::builder()
        .timeout(TestTimeouts::scale_secs(10))
        .build()
        .expect("client build");
    // SSE client: no request timeout (long-lived stream).
    let sse_client = reqwest::Client::new();
    Connector {
        mcp_url: mcp_url.to_string(),
        post_client: post_client.into(),
        sse_client: sse_client.into(),
    }
}

fn connect_opts(workspace: &std::path::Path) -> ConnectOptions {
    ConnectOptions {
        client_name: "streamable-test".to_string(),
        client_version: "0.0.1".to_string(),
        roots: vec![workspace.to_path_buf()],
        notifications: None,
        sse_open_timeout: TestTimeouts::scale_secs(5),
        sandbox_lock_timeout: Some(TestTimeouts::scale_secs(10)),
    }
}

// ─── Handshake ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn handshake_opens_sse_before_initialized_and_answers_roots() {
    let state = MockState::default();
    let (mcp_url, server) = spawn_mock(state.clone()).await;
    let tmp = tempfile::tempdir().expect("tempdir");

    let client = StreamableHttpMcpClient::connect(connector(&mcp_url), connect_opts(tmp.path()))
        .await
        .expect("handshake should succeed");
    assert_eq!(client.session_id(), "mock-session");

    // Hard invariant: the SSE return stream was connected at the instant the
    // server received notifications/initialized.
    let recorded = state
        .sse_ready_at_initialized
        .lock()
        .expect("notifications/initialized must have been received");
    assert!(
        recorded,
        "SSE return stream must be connected before notifications/initialized is sent"
    );

    // roots/list answered with the same id and a file:// URI for the root.
    let answer = state
        .roots_answer
        .lock()
        .clone()
        .expect("roots/list must be answered");
    assert_eq!(
        answer["id"],
        json!("r1"),
        "answer must reuse the request id"
    );
    let uri = answer["result"]["roots"][0]["uri"]
        .as_str()
        .expect("root uri");
    assert!(uri.starts_with("file://"), "uri={uri}");

    server.abort();
}

#[tokio::test]
async fn handshake_missing_session_id_is_diagnostic_error() {
    async fn no_header(Json(_b): Json<Value>) -> Response {
        (StatusCode::UNAUTHORIZED, "denied").into_response()
    }
    let (mcp_url, server) = spawn_router(Router::new().route("/mcp", post(no_header))).await;
    let tmp = tempfile::tempdir().expect("tempdir");

    let err = StreamableHttpMcpClient::connect(connector(&mcp_url), connect_opts(tmp.path()))
        .await
        .expect_err("missing session header must fail the handshake");
    let msg = format!("{err:#}");
    assert!(msg.contains("mcp-session-id"), "unexpected error: {msg}");
    assert!(
        msg.contains("401"),
        "error must carry the HTTP status: {msg}"
    );
    assert!(
        msg.contains("denied"),
        "error must carry a body snippet: {msg}"
    );

    server.abort();
}

#[tokio::test]
async fn handshake_sse_failure_aborts() {
    async fn init_only(Json(body): Json<Value>) -> Response {
        let method = body.get("method").and_then(|m| m.as_str()).unwrap_or("");
        if method == "initialize" {
            mock_initialize_response(Value::Null, "sse-fail")
        } else {
            StatusCode::OK.into_response()
        }
    }
    let router = Router::new().route(
        "/mcp",
        post(init_only).get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
    );
    let (mcp_url, server) = spawn_router(router).await;
    let tmp = tempfile::tempdir().expect("tempdir");

    let err = StreamableHttpMcpClient::connect(connector(&mcp_url), connect_opts(tmp.path()))
        .await
        .expect_err("a failed SSE stream must abort the handshake");
    assert!(
        format!("{err:#}").contains("SSE stream failed to open"),
        "unexpected error: {err:#}"
    );

    server.abort();
}

#[tokio::test]
async fn connect_minimal_skips_sse_and_roots() {
    let state = MockState::default();
    let (mcp_url, server) = spawn_mock(state.clone()).await;

    let client =
        StreamableHttpMcpClient::connect_minimal(connector(&mcp_url), "minimal-test", "0.0.1")
            .await
            .expect("minimal handshake should succeed");
    assert_eq!(client.session_id(), "mock-session");
    assert_eq!(
        state.sse_gets.load(Ordering::SeqCst),
        0,
        "minimal connect must not open an SSE stream"
    );
    assert!(
        state.roots_answer.lock().is_none(),
        "minimal connect must not answer roots/list"
    );

    server.abort();
}

// ─── Notifications ───────────────────────────────────────────────────────────

async fn collect_notification_methods(
    rx: &mut tokio::sync::mpsc::Receiver<Value>,
    until_method: &str,
) -> Vec<String> {
    let mut methods = Vec::new();
    let deadline = TestTimeouts::scale_secs(10);
    let _ = tokio::time::timeout(deadline, async {
        while let Some(v) = rx.recv().await {
            let Some(m) = v.get("method").and_then(Value::as_str) else {
                continue;
            };
            methods.push(m.to_string());
            if m == until_method {
                break;
            }
        }
    })
    .await;
    methods
}

#[tokio::test]
async fn notifications_are_forwarded_to_channel() {
    let state = MockState::default();
    let (mcp_url, server) = spawn_mock(state.clone()).await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Value>(16);

    let mut opts = connect_opts(tmp.path());
    opts.notifications = Some(tx);
    let _client = StreamableHttpMcpClient::connect(connector(&mcp_url), opts)
        .await
        .expect("handshake should succeed");

    // The stream carries roots/list, sandbox/configured, and a custom
    // notification — all must be forwarded.
    let methods = collect_notification_methods(&mut rx, "notifications/custom").await;

    assert!(
        methods.iter().any(|m| m == "roots/list"),
        "roots/list must be forwarded too, got: {methods:?}"
    );
    assert!(
        methods
            .iter()
            .any(|m| m == "notifications/sandbox/configured"),
        "sandbox/configured must be forwarded, got: {methods:?}"
    );
    assert!(
        methods.iter().any(|m| m == "notifications/custom"),
        "custom notifications must be forwarded, got: {methods:?}"
    );

    server.abort();
}

// ─── tools/call and the 409 gate ─────────────────────────────────────────────

#[tokio::test]
async fn call_tool_no_retry_surfaces_sandbox_initializing() {
    let state = MockState::default();
    state.conflicts_before_success.store(100, Ordering::SeqCst);
    let (mcp_url, server) = spawn_mock(state.clone()).await;

    let client = attach_client(&mcp_url, "s1");
    let outcome = client
        .call_tool("status", json!({}), ConflictRetryPolicy::NONE)
        .await
        .expect("call_tool should not error on 409");
    match outcome {
        ToolCallOutcome::SandboxInitializing { body } => {
            assert!(
                body.contains("-32001"),
                "409 body must carry -32001: {body}"
            );
        }
        other => panic!("expected SandboxInitializing, got {other:?}"),
    }
    assert_eq!(
        state.tool_calls.load(Ordering::SeqCst),
        1,
        "policy NONE must not retry"
    );

    server.abort();
}

/// Regression: the agent `attach`es a fresh client per tool call and runs a
/// turn's calls concurrently. Every client used to start at the same request
/// id, so two parallel calls on one session both sent `"id": 10`; the bridge
/// keys in-flight requests by id, so one call's response channel was dropped
/// and it failed with HTTP 500 "Response channel closed".
#[tokio::test]
async fn attached_clients_in_one_process_never_reuse_a_request_id() {
    let state = MockState::default();
    let (mcp_url, server) = spawn_mock(state.clone()).await;

    let (first, second) = (
        attach_client(&mcp_url, "shared-session"),
        attach_client(&mcp_url, "shared-session"),
    );
    let (a, b) = tokio::join!(
        first.call_tool("read_file", json!({}), ConflictRetryPolicy::NONE),
        second.call_tool("list_dir", json!({}), ConflictRetryPolicy::NONE),
    );
    a.expect("first call");
    b.expect("second call");

    let ids = state.tool_call_ids.lock().clone();
    assert_eq!(ids.len(), 2, "both calls must reach the server: {ids:?}");
    assert_ne!(
        ids[0], ids[1],
        "two clients sharing a session must not send the same JSON-RPC id"
    );

    server.abort();
}

#[tokio::test]
async fn call_tool_retries_through_transient_409() {
    let state = MockState::default();
    state.conflicts_before_success.store(2, Ordering::SeqCst);
    let (mcp_url, server) = spawn_mock(state.clone()).await;

    let client = attach_client(&mcp_url, "s2");
    let policy = ConflictRetryPolicy {
        max_retries: 5,
        delay: TestTimeouts::scale_millis(20),
    };
    let outcome = client
        .call_tool("status", json!({}), policy)
        .await
        .expect("call_tool should succeed after retries");
    match outcome {
        ToolCallOutcome::Success(v) => {
            assert_eq!(
                v.pointer("/result/content/0/text").and_then(Value::as_str),
                Some("tool-ok")
            );
        }
        other => panic!("expected Success after retries, got {other:?}"),
    }
    assert_eq!(
        state.tool_calls.load(Ordering::SeqCst),
        3,
        "two 409s then one success"
    );

    server.abort();
}

#[tokio::test]
async fn call_tool_non_409_http_error_is_reported() {
    let router = Router::new().route(
        "/mcp",
        post(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
    );
    let (mcp_url, server) = spawn_router(router).await;

    let client = attach_client(&mcp_url, "s3");
    let outcome = client
        .call_tool("x", json!({}), ConflictRetryPolicy::NONE)
        .await
        .expect("HTTP error is an outcome, not an Err");
    match outcome {
        ToolCallOutcome::HttpError { status, body } => {
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(body, "boom");
        }
        other => panic!("expected HttpError, got {other:?}"),
    }

    server.abort();
}

// ─── tools/list ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn tools_list_parses_and_skips_nameless() {
    let state = MockState::default();
    let (mcp_url, server) = spawn_mock(state.clone()).await;

    let client = attach_client(&mcp_url, "s4");
    let tools = client.tools_list().await.expect("tools/list ok");
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0].name, "alpha");
    assert_eq!(tools[0].description.as_deref(), Some("d"));
    assert_eq!(tools[1].name, "beta");
    assert!(tools[1].description.is_none());
    // Missing inputSchema falls back to the permissive object schema.
    assert_eq!(tools[1].input_schema["type"], "object");
    assert_eq!(tools[1].input_schema["additionalProperties"], true);

    server.abort();
}

#[test]
fn parse_tools_list_tolerates_odd_shapes() {
    assert!(parse_tools_list(&json!({})).is_empty());
    assert!(parse_tools_list(&json!({ "result": { "tools": "nope" } })).is_empty());
    assert!(parse_tools_list(&json!({ "result": null })).is_empty());
}

#[tokio::test]
async fn tools_list_non_2xx_errors() {
    let (mcp_url, server) =
        spawn_router(Router::new().route("/mcp", post(|| async { StatusCode::FORBIDDEN }))).await;

    let client = attach_client(&mcp_url, "s5");
    let err = client
        .tools_list()
        .await
        .expect_err("non-2xx tools/list must error");
    assert!(format!("{err:#}").contains("403"), "unexpected: {err:#}");

    server.abort();
}

/// A gateway's error page that repeats the request it refused, with a made-up
/// credential, and is longer than an error is allowed to be.
fn echoing_error_body() -> String {
    format!(
        "refused\nAuthorization: Bearer CANARYvalue0123456789\n{}",
        "x".repeat(5_000)
    )
}

async fn spawn_echoing_error(status: StatusCode) -> (String, tokio::task::JoinHandle<()>) {
    let answer = move || async move { (status, echoing_error_body()) };
    spawn_router(Router::new().route("/mcp", post(answer))).await
}

/// SPEC R-LOG.10: what a server sent back with an error is kept on one line,
/// without the secret in it, and cut. No assertion prints the text.
fn assert_safe(text: &str, limit: usize) {
    assert!(text.contains("refused"), "the start of the body is gone");
    assert!(!text.contains("CANARY"), "the credential is still there");
    assert!(
        !text.contains("refused\n"),
        "the body's own line break is kept"
    );
    assert!(
        text.contains("more characters not shown"),
        "the text does not say it was cut"
    );
    assert!(text.chars().count() < limit, "the body was not cut");
}

#[tokio::test]
async fn a_tools_list_error_keeps_no_secret_from_the_body() {
    let (mcp_url, server) = spawn_echoing_error(StatusCode::FORBIDDEN).await;
    let err = attach_client(&mcp_url, "s6")
        .tools_list()
        .await
        .expect_err("non-2xx tools/list must error");
    assert_safe(&format!("{err:#}"), 1_000);
    server.abort();
}

#[tokio::test]
async fn a_failed_handshake_keeps_no_secret_from_the_body() {
    let (mcp_url, server) = spawn_echoing_error(StatusCode::UNAUTHORIZED).await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let err = StreamableHttpMcpClient::connect(connector(&mcp_url), connect_opts(tmp.path()))
        .await
        .expect_err("missing session header must fail the handshake");
    assert_safe(&format!("{err:#}"), 1_500);
    server.abort();
}

#[tokio::test]
async fn a_refused_tool_call_keeps_no_secret_from_the_body() {
    for status in [StatusCode::INTERNAL_SERVER_ERROR, StatusCode::CONFLICT] {
        let (mcp_url, server) = spawn_echoing_error(status).await;
        let outcome = attach_client(&mcp_url, "s7")
            .call_tool("x", json!({}), ConflictRetryPolicy::NONE)
            .await
            .expect("a refusal is an outcome, not an Err");
        let body = match outcome {
            ToolCallOutcome::HttpError { body, .. }
            | ToolCallOutcome::SandboxInitializing { body } => body,
            ToolCallOutcome::Success(_) => panic!("the server refused the call"),
        };
        assert_safe(&body, 2_500);
        server.abort();
    }
}

/// SPEC R-LOG.11: a client printed for debugging names its session by a label.
#[test]
fn a_printed_client_does_not_hold_the_session_id() {
    let client = attach_client(
        "http://127.0.0.1:9/mcp",
        "0a1b2c3d-CANA-4RYv-alue-0123456789ab",
    );
    let printed = format!("{client:?}");
    assert!(printed.contains("0a1b2c3d"), "the session is not named");
    assert!(!printed.contains("CANA"), "the whole session id is printed");
}

// ─── Session teardown ────────────────────────────────────────────────────────

#[tokio::test]
async fn delete_session_sends_delete_with_session_header() {
    let state = MockState::default();
    let (mcp_url, server) = spawn_mock(state.clone()).await;

    let client = attach_client(&mcp_url, "to-delete");
    client.delete_session(TestTimeouts::scale_secs(2)).await;

    assert_eq!(
        state.deleted_sessions.lock().as_slice(),
        &["to-delete".to_string()]
    );

    server.abort();
}

// ─── Retry and failure wording (SPEC R-HTTP) ────────────────────────────────

/// Fast retries for tests; the backoff maths is covered in `ahma_common`.
const FAST_RETRY: ahma_common::http_retry::RetryPolicy = ahma_common::http_retry::RetryPolicy {
    max_retries: 3,
    base_delay: std::time::Duration::from_millis(1),
    max_delay: std::time::Duration::from_millis(4),
    max_retry_after: std::time::Duration::from_millis(20),
    retry_timeouts: true,
};

/// A router answering each POST with the next status in `script`, then
/// delegating to the normal mock; counts every POST.
async fn spawn_scripted(
    script: Vec<StatusCode>,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let posts = Arc::new(AtomicUsize::new(0));
    let counter = posts.clone();
    let state = MockState::default();
    let router = Router::new().route(
        "/mcp",
        post(move |body: Json<Value>| {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            let scripted = script.get(n).copied();
            let state = state.clone();
            async move {
                match scripted {
                    Some(status) => (status, "scripted").into_response(),
                    None => mock_post(State(state), body).await,
                }
            }
        }),
    );
    let (mcp_url, server) = spawn_router(router).await;
    (mcp_url, posts, server)
}

fn attach_fast(mcp_url: &str) -> StreamableHttpMcpClient {
    attach_client(mcp_url, "retry-session").with_retry_policy(FAST_RETRY)
}

/// A tool may already have run when the server answers 500, so `tools/call`
/// is never re-sent on one (SPEC R-HTTP.2).
#[tokio::test]
async fn call_tool_is_not_resent_after_a_500() {
    let (mcp_url, posts, server) = spawn_scripted(vec![StatusCode::INTERNAL_SERVER_ERROR]).await;
    let outcome = attach_fast(&mcp_url)
        .call_tool("x", json!({}), ConflictRetryPolicy::NONE)
        .await
        .expect("an HTTP error is an outcome");
    assert!(
        matches!(outcome, ToolCallOutcome::HttpError { .. }),
        "{outcome:?}"
    );
    assert_eq!(posts.load(Ordering::SeqCst), 1);
    server.abort();
}

/// A 503 means nothing ran, so even `tools/call` retries.
#[tokio::test]
async fn call_tool_retries_through_a_503() {
    let (mcp_url, posts, server) = spawn_scripted(vec![StatusCode::SERVICE_UNAVAILABLE]).await;
    let outcome = attach_fast(&mcp_url)
        .call_tool("x", json!({}), ConflictRetryPolicy::NONE)
        .await
        .expect("retried to success");
    assert!(
        matches!(outcome, ToolCallOutcome::Success(_)),
        "{outcome:?}"
    );
    assert_eq!(posts.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test]
async fn tools_list_retries_through_a_502() {
    let (mcp_url, posts, server) = spawn_scripted(vec![StatusCode::BAD_GATEWAY]).await;
    let tools = attach_fast(&mcp_url)
        .tools_list()
        .await
        .expect("retried to success");
    assert_eq!(tools.len(), 2);
    assert_eq!(posts.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test]
async fn unreachable_server_error_leads_with_a_plain_summary() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let err = attach_fast(&format!("http://127.0.0.1:{port}/mcp"))
        .call_tool("x", json!({}), ConflictRetryPolicy::NONE)
        .await
        .expect_err("nothing is listening");
    let shown = ahma_common::http_retry::user_message(&err);
    assert_eq!(
        shown.lines().next().unwrap(),
        format!("Couldn't reach the MCP server at 127.0.0.1:{port}."),
        "{shown}"
    );
    assert!(
        shown.contains("tools/call request"),
        "details name the call: {shown}"
    );
    assert!(shown.contains("gave up after 4 attempts"), "{shown}");
}
