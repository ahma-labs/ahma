# ahma_http_bridge Crate Specification

* **Status**: Approved
* **License**: MIT OR Apache-2.0
* **Depends on**: `ahma_common`, `ahma_log_monitor` (dev: `ahma_mcp`, `ahma_test_support`)
* **Used by**: `ahma_mcp` (`ahma serve http|unix` and the per-user hub embed it); the
  standalone `ahma_http_bridge` binary exists for end-to-end tests

## 1. User Story / Problem Statement

*As an MCP client that speaks Streamable HTTP — or as several clients sharing one per-user
hub — I want each session to get its own sandboxed ahma worker, so that one client's
scope, operations and failures can never reach another's.*

The bridge terminates HTTP/SSE and multiplexes sessions. For each `Mcp-Session-Id` it runs
one `ahma serve stdio` subprocess, and that subprocess — not the bridge — executes commands
and commits the sandbox scope. The bridge's job is protocol fidelity, session lifecycle and
honest gating.

## 2. Acceptance Criteria

### R8: Streamable HTTP transport

- **R8.1**: HTTP bridge mode via `ahma serve http`. `GET /health` answers liveness without authentication.
- **R8.2**: SSE at `/mcp` (GET) for server-to-client notifications.
- **R8.3**: JSON-RPC via POST at `/mcp`. Protocol conformance details that bind both POST transports:
  - **R8.3.1**: Notifications (id-less messages) are answered **HTTP 202** with no JSON-RPC body.
  - **R8.3.2**: An unknown or terminated `Mcp-Session-Id` is answered **HTTP 404**, which is the signal a spec-conforming client (rmcp included) uses to drop the stale session and re-`initialize`. It must not be 403 — clients treat that as terminal.
  - **R8.3.3**: JSON-RPC batch arrays are rejected with **HTTP 400** (MCP 2025-06-18 has no batching; a raw array is never forwarded to the subprocess).
  - **R8.3.4**: Requests carrying a non-loopback `Origin` header are rejected (server-side DNS-rebinding validation per the MCP transport security requirements; CORS headers alone only gate what a browser lets a page *read*, not what the server *executes*). Non-browser clients send no `Origin` and are unaffected.
  - **R8.3.5**: **`MCP-Protocol-Version` header** (2025-06-18 Streamable HTTP): the bridge validates the header when present — an unsupported value gets HTTP 400 naming the supported set — and assumes `2025-03-26` when absent (the spec's backwards-compatibility rule). The accepted set (`mcp_protocol::ACCEPTED_PROTOCOL_VERSIONS`) holds every revision a `server/discover` answer advertises (`ADVERTISED_PROTOCOL_VERSIONS`), both defined side by side: the bridge once advertised `2026-07-28` and answered every later request carrying it with HTTP 400. ahma's own first-party HTTP clients (the stdio proxy, the TUI, the external-tool client) negotiate the current revision at `initialize` and echo the **server-answered** version in the header on every subsequent request, via the one shared implementation in `ahma_common::mcp_protocol` — protocol currency must not be re-implemented per client.
  - **R8.3.6**: HTTP `DELETE /mcp` with a valid `Mcp-Session-Id` terminates that session (its subprocess is stopped) and is answered **HTTP 204**; a missing header gets 400, an unknown id gets the R8.3.2 404.
  - **R8.3.7**: **A JSON-RPC id already in flight on a session is refused, never allowed to orphan the earlier request.** Several HTTP clients may share one `Mcp-Session-Id` (the TUI's status source and its agent's tool calls, for instance), so the bridge cannot trust ids to be unique per session. A second request reusing an in-flight id is answered **HTTP 400** / JSON-RPC `-32600` naming the id; the first request is untouched. ahma's own clients mint ids from one process-wide counter, so they never trip this. Ids are compared as JSON values (`session::RpcId`, the id's canonical JSON text): `"1"` and `1` are different requests, and a response to one never completes the other. Three hand-written normalisers had rendered both as `1`; a `null` id still matches nothing and falls through to the broadcast.
  - **R8.3.8**: **Every POSTed message is classified once, and routed on that classification** (`inbound::Inbound`, the counterpart of the subprocess side's `SubprocessFrame`). A message with no string `method`, an `id`, and a `result` or `error` is a **response** — the client answering a server → client request (`roots/list`, elicitation, a routed `sampling/createMessage`): it is delivered to the request waiting for it (a routed sampling call) or forwarded to the subprocess, and acknowledged **HTTP 202** with the JSON body `{}`. Of the request gates only the session check (R8.3.2) applies to it: not the sandbox gate, not the wait for initialization. Any other message with an `id` is a **request**, forwarded and answered with the subprocess's response (unless the id is `null`: R8.3.9); without one it is a **notification** (R8.3.1). Each test is of presence: an `id` of `null` is an id, and a `method` that is not a string counts as absent. Routing never re-reads the raw JSON to decide again.
  - **R8.3.9**: **A request without a usable id is refused with advice, never run.** MCP (and JSON-RPC 2.0 as MCP profiles it) requires a request id to be a string or a number. A **request** (R8.3.8) whose `id` is `null`, and an `initialize` sent without an `id` (it is a request whatever its shape), is answered **HTTP 400** with JSON-RPC `-32600` under `"id": null`, on both POST transports and before anything else: it is not forwarded, no session is created, and a session named by its `Mcp-Session-Id` is neither restarted nor touched. The bridge once forwarded such a request and answered HTTP 200 `{"jsonrpc":"2.0","result":null}` with no id at all, which the client could match to nothing; an id-less `initialize` even created a session. The error message says what was wrong (naming the method), why, and what to do: the cause is a misbehaving MCP client or a hand-written request, so send a string or number id or update or reconfigure the client, and if it keeps happening run `ahma doctor` in a terminal or ask `/doctor <question>` in `ahma tui` (R-DOCTOR.3). `error.data` carries the same advice for a program: `kind: "request_id_required"`, `reason` (`null_id` / `missing_id`), `method`, `remediation` and `doctor: "ahma doctor"`. The bridge logs one warning naming the client (its `initialize` `clientInfo`, when known) so the human running it sees the misbehaving client. A client **response** under a `null` id is not a request and is unaffected (R8.3.7), and a `notifications/…` method sent with a stray `"id": null` is the notification it names, accepted as one (R8.3.1): a loose client's handshake must not fail over it.
- **R8.4**: **Subprocess death fails the session loudly; there is no auto-restart.** A crashed subprocess answers its session's in-flight requests with a classified error (R-SIGN.5) and the session terminates; the client re-initializes into a fresh session via R8.3.2's 404.
- **R8.4.1**: **Stateful by design — stateless mode is out of scope.** Every session is bound to a live subprocess holding a kernel sandbox lock (R5.1); a scope commit cannot be stateless, so the Streamable HTTP spec's optional stateless-server mode is not implemented.
- **R8.5**: Content negotiation via `Accept` header (`text/event-stream` → SSE, `application/json` → JSON).
- **R8.6**: **HTTP Streaming (MCP Streamable HTTP)**: POST requests support SSE response streaming for full multiplexing and reconnection resilience.
  - **R8.6.1**: POST with `Accept: text/event-stream` returns SSE-formatted response and interleaved server notifications within a single stream.
  - **R8.6.2**: Per-session SSE event IDs (`id:` field) enable ordering and deduplication. Each JSON-RPC response and notification receives a monotonically-increasing session-unique ID.
  - **R8.6.3**: Event history buffer maintains recent events (bounded to 1000 events per session) for `Last-Event-Id` replay support.
  - **R8.6.4**: GET requests with `Last-Event-Id: N` replay all events with ID > N from the per-session history buffer, enabling seamless reconnection after temporary network loss.
  - **R8.6.5**: Event IDs are independent per session and start at 1. Event history is cleared when the session ends.
- **R8.7**: **HTTP/3 (QUIC) Client Preference**: All HTTP clients built with `reqwest` use the `http3` feature to prefer HTTP/3 (QUIC) transport when the server advertises support via Alt-Svc headers.
  - **R8.7.1**: HTTP/3 uses QUIC (UDP-based) for reduced connection latency and improved multiplexing compared to HTTP/2 over TCP.
  - **R8.7.2**: Transparent fallback to HTTP/2 or HTTP/1.1 when the server does not support HTTP/3.
- **R8.8**: **Session-Health Disclosure** (client reference: `docs/session-health-notifications.md`): structured server→client disclosure of session-health changes the client cannot otherwise observe. Events are **information only** — they never demand a response, never gate server progress, and emission failure must never fail or block the operation that triggered the event.
  - **R8.8.1**: Canonical event notification `notifications/ahma/session_event` with envelope `{kind, timestamp, seq, detail}`; `seq` is per-emitter monotonic so a client can detect gaps. Kinds: `reconnected`, `reconnect_failed`, `grant_pending`, `grant_decided`, `health`.
  - **R8.8.2**: Every event is mirrored as a standard `notifications/message` logging notification (`data` = the event params; level `error` for `reconnect_failed`, `warning` for reconnect/grant kinds, `info` for `health`) so foreign clients surface the disclosure with zero ahma-specific code. The mirror uses the standard wire shape directly, because MCP deprecates the typed logging API (SEP-2577).
  - **R8.8.3**: The stdio proxy — the only party that knows a transparent reconnect happened — synthesizes `reconnected` after a successful rebuild and `reconnect_failed` once per outage when a reconnect burst fails, **downstream only**: session events must never reach the (fresh) bridge session, mirroring how the replayed handshake never reaches stdio.
  - **R8.8.4**: The `notifications/ahma/heartbeat` payload carries `pending_grants` (grants awaiting a human decision, filled by the server from the `GrantCoordinator`) and `reconnects` (overlaid by the proxy — the server behind it cannot know). Both fields are `#[serde(default)]`, so peers that lack them interoperate in both directions.
  - **R8.8.5**: The permission broker emits `grant_pending` (with `grant_id` = the coordinator's `decision_id`) once per deduped `(path, access)` before the question ladder asks, and `grant_decided` (`granted`/`declined`) on resolution — **beside**, never instead of, the human asking surfaces. The R5.3/R5.4 grant security gates and session scope-immutability are unaffected: disclosure carries no approval authority.

### R10: Session isolation

- **R10.1**: Every HTTP-served MCP session gets its own `ahma serve stdio` subprocess with its own sandbox scope. This is unconditional — there is no flag and no shared-process mode.
- **R10.2**: Session ID (UUID) generated on `initialize`, returned via `Mcp-Session-Id` header.
- **R10.3**: Sandbox scope is resolved per the R5.2 source precedence (explicit → `roots/list` → elicitation → auto-narrowed container root) and committed through the single atomic compare-and-swap of R5.1.1. Each session's dedicated subprocess owns and commits its own scope (R5.1): an explicit bridge-level `--sandbox-scope` locks every session to the same operator-chosen value; otherwise each session derives its scope from its own client's `roots/list` answer, in full isolation from every other session. A client that declares no `roots` capability at `initialize`, on a bridge with no fallback scope, has its sandbox failed at once, so `tools/call` gets a deterministic, remediated refusal instead of a handshake timeout.
- **R10.4**: Once committed, the instance sandbox scope **cannot** be changed (security invariant; R5.1).
- **R10.5**: `roots/list_changed` after sandbox lock is a **tolerated no-op**: the committed instance scope is immutable and can never be widened (R5.1 / R5.1.1 / R5.2.2), so the notification is acknowledged with success, **not** forwarded to the subprocess, and the session is **kept alive**. The server **must not** widen, narrow, or re-derive scope from it, and **must not** terminate the session. Real clients re-emit it routinely; sandbox escape is prevented by the immutability of the commit, not by tearing down the session. Any actual scope-widening is rejected at the single commit point (R5.1.1) — there is no second path to widen scope after lock.
- **R10.6**: **Client Response Mapping**: The HTTP bridge MUST keep track of server-to-client JSON-RPC requests (such as `roots/list` and `sampling/createMessage`) by recording their request IDs. When a client sends a JSON-RPC response with a `result` field, the bridge MUST only process it as a `roots/list` response (and lock the sandbox) if its request ID matches an outstanding `roots/list` request. Client responses to other methods (e.g. keepalive pings or sampling) MUST NOT trigger roots-parsing or sandbox-locking logic, and MUST NOT generate invalid roots warnings or errors.

### Transport security

- **Bearer authentication** is on when a token is configured (`--require-token <token>`,
  `--require-token-path <file>`, or `[auth]` in settings). Every route except `/health`
  then needs `Authorization: Bearer <token>` (scheme case-insensitive); the comparison is
  constant-time; `SIGHUP` re-reads the token file without a restart. The library on its own
  with no token has no authentication, and binding a non-loopback address warns loudly. The
  commands that start a server — `ahma serve http`, `ahma serve unix` and the per-user hub —
  never run that way unless the operator says so with `--allow-unauthenticated`: they make a
  token (root SPEC R-HUB.13, R-HUB.14).
- **Per-IP rate limiting** (`--rate-limit-rps`, `--rate-limit-burst`) answers excess
  requests with HTTP 429 and `Retry-After`; `/health` is exempt.
- **Listeners**: TCP (`ahma serve http`), a Unix socket (`ahma serve unix`, `AF_UNIX` on every OS), and
  the per-user hub's endpoint (R-HUB). An explicitly started `serve http|unix` is
  operator-owned and has no idle exit unless `--idle-timeout` is given.

### RB: Pipeline and state invariants

- **RB.1 — Single POST pipeline**: `POST /mcp` requests for the JSON
  (`Accept: application/json`) and SSE (`Accept: text/event-stream`) transports flow through
  **one shared pipeline** (validate → gate → dispatch → encode). The response *encoding* is the
  only permitted difference between the transports; gate order and error/timeout semantics are
  identical by construction, never duplicated per transport.
  - **RB.1.1 — Observable sandbox gate**: `tools/call` before the sandbox lock returns
    HTTP 409 with JSON-RPC error `-32001`, on both transports. The one exception is a
    scope-exempt built-in (`ahma_common::mcp_methods::SCOPE_EXEMPT_TOOLS`: `status`,
    `ahma_help`, …), which changes nothing and is forwarded while the sandbox is awaiting
    roots or configuring, so an agent can see why it waits (SPEC R-HELP.1). A failed or
    terminated session refuses those too.
  - **RB.1.2 — Recoverable wait-window timeout**: when the bridge's wait window elapses before
    the subprocess answers a forwarded request, both transports return **HTTP 200** carrying a
    JSON-RPC `-32002` error with the original request id, and the session survives. A non-2xx
    here is transport-fatal to rmcp clients and tears the whole MCP session down.
- **RB.2 — Sandbox notifications are the authoritative state input**: the subprocess's
  `notifications/sandbox/configured` / `notifications/sandbox/failed` are the **sole inputs
  that open** (`Active`) **or fail** (`Failed`) the `tools/call` gate. Bridge-side validation
  of client roots may *stage* provisional scopes (`Configuring`) — used only as the fallback
  scope record when the notification omits its scope summary — and may fail fast when a scope
  is provably unresolvable (no roots and no fallback scope), but must never itself transition
  a session to `Active`.
- **RB.3 — Live, deterministic POST-SSE stream**: the SSE response to a POST request starts
  at once — its headers are sent before the request is answered — and carries each broadcast
  event published while the request runs as it arrives, then, once the response is available,
  exactly the events already queued, the response event, and closes. rmcp's HTTP client
  performs one POST at a time, so a stream that waited for the response would stall every
  other request and ping on the session behind one long `tools/call`. Refusals known before
  the request is sent (unknown session, duplicate id, dead subprocess pipe) keep their HTTP
  status; anything later is an in-band JSON-RPC error. No wall-clock windows: an event that
  arrives after the response is delivered on the live `GET /mcp` stream and retained for
  `Last-Event-Id` replay, never raced against a timer.
- **RB.4 — Active client liveness probe**: the bridge periodically pings every session that has
  a live SSE subscriber, over the same routed-request channel used for sampling
  (`Session::routed_requests`), and terminates a session — cascading to its sandboxed worker
  subprocess — once its client misses a fixed number of consecutive pings. The subprocess's own
  liveness ping (SPEC R2.6.5.3) is answered by the bridge whenever an SSE subscriber is
  attached, so only this probe proves the client is actually reading. The probe skips a
  session with **no** SSE subscriber (the idle-eviction sweep,
  `SessionManager::evict_oldest_inactive_session`, owns it) and a session with a request still
  in flight (its client may be unable to answer until that request returns).

## 3. Non-Functional Requirements

- **Dual-transport parity**: every behaviour of `POST /mcp` holds identically for
  `application/json` and `text/event-stream` (RB.1); tests cover both (AGENTS.md R15.5).
- **Session cap**: at most `--max-sessions` concurrent sessions (default 50); the oldest
  inactive session is evicted first.

## 4. Out of Scope

- Executing commands or enforcing the sandbox — both belong to the `ahma serve stdio`
  subprocess (`ahma_mcp`).
- Stateless Streamable HTTP (R8.4.1).
- **R8.7.3**: The `GET /mcp` SSE push channel over HTTP/3. The QUIC endpoint answers it with
  406 Not Acceptable and an explanatory body, and clients fall back to HTTP/2 or HTTP/1.1 for
  the push channel; POST request/response works over HTTP/3.
