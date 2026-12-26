# Ahma Requirements

> This document states **what** Ahma does and **why**, and how its parts fit together.
> Each crate's own `SPEC.md` holds the requirements that crate alone implements; the
> [requirement index](#9-requirement-index) says where each id family lives. How to build,
> test and contribute is in [AGENTS.md](AGENTS.md). User guides are in [docs/](docs/).
>
> Requirement ids are stable: code cites them, and `scripts/check-spec-ids.sh` fails CI when
> a cited id is defined in no spec. Move a requirement, keep its id.

## 1. What Ahma is

Ahma (Finnish for "wolverine") is an MCP server that lets AI agents run a project's real
command-line tools — builds, tests, formatters, git, log tails — inside a kernel-enforced
sandbox scoped to the project, with every command tracked as an operation the agent and the
human can watch, cancel and audit. It exists because the alternative an agent otherwise
reaches for, unrestricted terminal access, is both too powerful and too opaque.

### 1.1 Design invariants

Every requirement below serves one of these. When two requirements seem to conflict, the
invariant decides.

1. **The kernel is the boundary.** Commands run under Landlock (Linux) or Seatbelt (macOS)
   with a write scope fixed for the session; Windows has only Job Objects and no path
   boundary yet (R6.3.3). The scope is committed
   once and never widened afterwards (R5.1). Application-layer checks are defence in depth,
   never the boundary.
2. **Nothing is silent.** ahma never silently disables enforcement, drops an argument,
   skips a check or degrades a guarantee. Whichever sandbox is authoritative, and any
   platform gap, is disclosed where the user will see it (R5.4, R7).
3. **Every call is an operation.** Each tool call is tracked in one `OperationMonitor`:
   visible, cancellable, its full output spilled to a file, recorded in the audit log.
   The execution mode changes only how long the call waits for it (R2).
4. **Agent-writable is not trusted.** Anything inside the scope can be written by the
   agent, so nothing inside it may change what ahma or another trusted program executes
   without a human in the loop: tool definitions are never hot-reloaded, and writes that a
   trusted program later executes are denied or loudly disclosed (R-HANDOFF).
5. **Configuration is explicit and resolved once.** CLI flags and settings files only;
   `AHMA_*` environment variables are not a configuration source. The two most dangerous
   switches are CLI-flag-only. Configuration is immutable after startup (R-CFG).
6. **One ledger, one question.** Every permission — filesystem grants, web domains, tool
   approvals, trusted folders — lives in one ledger outside every sandbox scope, and each
   decision is asked at most once, on the best surface available, failing closed (R-PERM).
7. **One implementation per rule.** A rule that binds two surfaces is implemented once and
   shared (built-in tool names, the MCP handshake client, the event stream, retired-env
   handling), so surfaces cannot drift apart.

## 2. Architecture

### 2.1 Crates and licenses

```text
            ahma_common  (foundation: config, permissions, event stream, hub wire types)
                 ▲
   ┌─────────────┼───────────────────────────────────────────────┐
 ahma_vault  ahma_bundle  ahma_update  ahma_llm_monitor  ahma_http_mcp_client  ahma_http_bridge  ahma_policy
 ahma_log_monitor  ahma_harness_guard  ahma_harness_tools   (no deps)
                 ▲
             ahma_mcp  (the engine and the whole `ahma` CLI)
                 ▲
             ahma_core (embedding facade + chat agent)        ahma_simplify (optional)
                 ▲                                                 ▲
             ahma_tui  ──────────────▶  ahma_bin  ◀────────────────┘
             (AGPL-3.0)                 (AGPL-3.0: the `ahma` binary)
                 ▲                          ▲
             ahma_gui (AGPL-3.0: the browser surface; uses ahma_tui's controller)
```

Everything except `ahma_tui`, `ahma_gui` and `ahma_bin` is MIT OR Apache-2.0, so the engine can be
embedded without copyleft; the end-user product surface is AGPL-3.0. A permissive crate
never depends on an AGPL one (`scripts/check-license-boundaries.sh`). Dev-only crates:
`ahma_test_support`, `generate_tool_schema`, `xtask`.

### 2.2 Processes

```text
 IDE / agent ──stdio──▶ ahma serve stdio (frontend proxy)
                               │ HTTP or Unix socket
 ahma tui ────────────────────▶│
 terminal hooks ──────────────▶▼
                        per-user hub  (bridge + observability hub, R-HUB)
                               │ one per MCP session (R10)
                               ▼
                        ahma serve stdio worker ── sandboxed commands
                        (commits its own scope, R5.1)
```

- An editor launches `ahma serve stdio`. By default that process is a thin proxy to the
  **per-user hub**, started on first use, which hosts the Streamable HTTP endpoint and
  the hub that every surface (TUI, hooks, other windows) reports to and reads from.
- The hub runs **one worker subprocess per MCP session**. The worker owns the session's
  sandbox scope, executes every command, and reports operations to the hub. The hub
  itself runs no commands.
- `ahma serve http|unix` starts an operator-owned bridge with the same session model.
- `ahma tui` is a client of the hub: it shows every session's work and answers the
  permission questions the workers raise.

### 2.3 One tool call

1. The client calls a tool. MTDF tools come from `.ahma/*.json` (§5); built-ins from
   `ahma_mcp::builtin_tool`. Calls wait until the session's scope is committed (R5.1.2).
2. The adapter builds the command and spawns it inside the platform sandbox with the
   locked scope (R5, R6). An execution-audit record is written before the spawn
   (R-HANDOFF.10).
3. `OperationMonitor` tracks it and is the only emitter onto the `OperationEvent` stream
   (§2.4). Output is redacted, spilled in full to `<log dir>/operations/<id>.log`, and kept
   as a bounded tail.
4. In `sync` mode the call returns the result when the command ends, within the client's
   request budget; in `async` mode it returns the operation id after a short window and the
   client collects the result with `await` (R2).
5. Subscribers turn the stream into MCP progress notifications, hub events for the TUI,
   and audit records.

### 2.4 Unified operation event stream

All operation lifecycle data flows through one broadcast stream of
`ahma_common::event_dispatcher::OperationEvent` (`Started` / `OutputLine` / `Progress` /
`Alert` / `Completed` / `Failed` / `Cancelled` / `TimedOut`):

- **Single emission point**: `OperationMonitor` emits every lifecycle event, and exactly one
  terminal event per operation. No other component emits them.
- **Ordering**: on a terminal transition the monitor writes history, signals the completion
  watch, then emits the event, so a reader woken by the watch sees complete history.
- **The stream is a feed, not the store of record**: a lagging subscriber reconciles from
  monitor state; `await` never depends on the broadcast.

### 2.5 Execution mode resolution

`tools.execution_mode` (`sync` | `async`) is a server-operator decision, resolved once at
startup: `--sync` / `--async` (the last one on the command line wins), then the project and
user settings files, then the default **`async`** — safe as a default because writers are
ordered by the workspace write queue (R2.7). Per call, an MTDF tool may pass `blocking: true`
to wait as sync mode does, or `blocking: false` to return after the adaptive inline window
(R2.6.1) in sync mode; `run_terminal_command` has no caller-selectable mode (R2.6.3).
What each mode does is R2.1; the `initialize` instructions describe the session's mode
(R1.5.4).

### 2.6 Trust boundaries

| Zone | Who can write it | Rule |
|---|---|---|
| The session scope (workspace) | the agent | Everything here is untrusted input to ahma (invariant 4) |
| `~/.ahma` (settings, ledger, logs outside the tree) | the user, ahma outside the sandbox | Never inside any sandbox scope (R5.4.8), so the agent cannot read or extend its own grants |
| Paths a trusted program executes (git hooks, editor/harness auto-run config) | — | Deny-write, or allow with loud disclosure (R-HANDOFF) |
| The hub socket (R-HUB.2) | — | Its file is deny-write, but a `connect(2)` to it is not mediated and the hub authenticates no message, so a sandboxed command can act as a hub client (open: §11) |
| The network | — | Outbound unrestricted unless `--restrict-network` (R-WEB.16); listening never restricted, disclosed (R-LISTEN); `fetch_webpage` is governed by `[web]` (R-WEB) |

## Quick Status

`tests-pass`: implemented and covered by tests. `in-progress`: partly done; what is missing
is listed in §11 Known gaps. `experimental`: implemented and tested, behind an opt-in, and
may change. `planned`: agreed and specified, not started.

| Component | Status | Notes |
|---|---|---|
| MTDF tool execution, schema validation, sequences | tests-pass | R1, R4, §5 |
| Tracked operations, async by default | tests-pass | R2; mode resolution §2.5; what a command leaves running ends with it (R-PROC.5; macOS kernel mark untested inside a sandbox, proven on CI) |
| Workspace write queue | tests-pass | R2.7; kernel-enforced read-only lane on Linux/macOS, none on Windows (R2.7.4); `ahma queue` (R2.7.9); `ps` under the profile (R6.2.8) |
| Unified operation event stream | tests-pass | §2.4 |
| Output spill files | tests-pass | `<log dir>/operations/<id>.log`, advertised as `output_file` |
| Built-in tools | tests-pass | `BuiltinTool::ALL`; file tools withheld from clients with native ones (R26); `files_list`/`files_read` for ahma's own surfaces, offered to no model (R26.7) |
| Tool reload | tests-pass | Explicit `restart` only (R1.4) |
| Linux sandbox (Landlock) | tests-pass | Reads and writes confined; deny tier detected by default, kernel-held under opt-in `linux_deny_tier = "namespace"` where user namespaces are allowed (R6.1.7) |
| macOS sandbox (Seatbelt) | tests-pass | Writes confined; reads unconfined except a credential denylist (R6.2.2, R6.2.3); signals and GPU confined (R6.2.6, R6.2.7); no clipboard (R6.2.15) |
| Windows sandbox | in-progress | Job Objects only; no OS path boundary (R6.3.3) |
| Nested sandbox detection and deferral (R7) | tests-pass | Hooks and MCP server apply ahma's own sandbox; defer only on kernel proof (R7.6) |
| Trust-handoff hardening (R-HANDOFF) | in-progress | Kernel-enforced on macOS; elsewhere ahma's file tools refuse and shell-command writes are detected after the fact (R6.1.7) |
| Execution audit log | tests-pass | `<log dir>/audit.jsonl` on every execution path (R-HANDOFF.10) |
| Link broker (R-LINK) | in-progress | Link policy, `[open_url]` grants per repo by default or for every repo, `ahma permissions grant|revoke|list open-url`, and on macOS and Linux the helper (`BROWSER`, `ahma open-url`), the per-command broker, the audit and the whole-line `open` for hooked and MCP commands; asked in Claude Code's dialog on a re-run, in `ahma tui`, `ahma web` or `ahma desktop` first (with the session grant "this site, this session" needs), and in the MCP client's prompt while an MCP command waits; the TUI's, web's and desktop's answers on the MCP path and the Linux D-Bus path open (§11) |
| SSH key broker (R-CRED) | in-progress | Hooks and MCP commands: broker, consent, Claude Code dialog, `ahma permissions grant ssh-sign`; on macOS a direct connect to the human's agent is refused (R-CRED.11); P-384 key files, and one line about a key's type at consent (R-CRED.12); asking mid-command and the Linux connect deny open (§11) |
| Unified permissions and doctor | tests-pass | One ledger under `~/.ahma`; `ahma doctor [--fix]`, `ahma doctor <words>`, the cryptography checks and `--tls-probe` (R-PERM, R-DOCTOR) |
| Grant prompts | tests-pass | One body on every surface, `grant_prompt::render` (R-PERM.3.4); per-session budget (R-PERM.4.5) |
| Grant advisor and decision habits | tests-pass | R-PERM.8, R-DOCTOR.8 |
| `ahma_help` | tests-pass | Live guidance for agents: temp availability and path, the redirect-then-ask ladder (R-HELP) |
| Scope-downgrade prompts (R5.3) | tests-pass | Widening grants (R5.4.5) and unsandboxed hooks (R5.5.3) asked; one decision per question across surfaces (R5.3.3) |
| Temp directory (R5.2.5) | tests-pass | In ahma's scope by default, no prompt; `[sandbox] disable_temp` closes it at the kernel, scope and edit-guard layers |
| Configuration standard (R-CFG) | tests-pass | Sources, tiers, provenance (`ahma settings show --origin`, startup report), strict parsing |
| STDIO, HTTP bridge, Streamable HTTP, session isolation | tests-pass | R8, R10 (`ahma_http_bridge/SPEC.md`) |
| Per-user hub (R-HUB) | tests-pass | One `AF_UNIX` rendezvous on every OS (R-HUB.2) |
| HTTP MCP client | tests-pass | OAuth 2.0 + PKCE (`ahma_http_mcp_client/SPEC.md`) |
| Web egress policy for `fetch_webpage` (R-WEB) | tests-pass | Three-tier approval, private-range block, redirect guard |
| Subprocess egress restriction (R-WEB.16) | tests-pass | Opt-in `--restrict-network`; kernel-enforced on macOS and Linux 6.7+ |
| Outbound HTTP retry and failure wording (R-HTTP) | tests-pass | `ahma_common::http_retry`; SSE reconnect and `xtask` not covered (R-HTTP.4) |
| Live log monitoring (`livelog`, `--log-monitor`) | tests-pass | §5.5, R9 |
| TUI | tests-pass | R24, R25 (`ahma_tui/SPEC.md`) |
| Controller seam (R-UI) | tests-pass | One set of rules for taking a human's answer, behind any surface (`ahma_tui/SPEC.md`) |
| Desktop window (`ahma desktop`) | experimental | macOS and Windows on the system web engine, linked to its server with no pairing; elsewhere opens `ahma web` (R-DESK) |
| Browser surface (`ahma web`) | experimental | Loopback only, returns to the prompt, single-use pairing code on the terminal and the clipboard, stops when no tab is left, same-origin guard, first-party TypeScript page (R-GUI, `ahma_gui/SPEC.md`) |
| Task vaults | experimental | `--task-vault` (`ahma_vault/SPEC.md`) |
| Bundle audit and signing | experimental | SHA-256 checksum is corruption-only; detached ML-DSA-87 over SHA-512 bundle signing and optional load-time trust gate (`tools.trusted_bundle_keys`) (`ahma_bundle/SPEC.md`) |
| `ahma setup` / `ahma uninstall` | tests-pass | R-SETUP (`ahma setup --plan`: R-SETUP.3; the guided view: R-SETUP.4), R-UNINSTALL |
| Self-update and provenance | tests-pass | `ahma_update/SPEC.md` |
| Cryptography (R-CRYPTO) | tests-pass | One provider and hybrid post-quantum key exchange preferred, both enforced by `scripts/check-dependency-graph.sh` (R-CRYPTO.1, R-CRYPTO.2); ahma's own key-exchange order, installed process-wide and checked by real handshakes (R-CRYPTO.3); an inventory of every algorithm ahma chooses (R-CRYPTO.4); TLS 1.3 required, TLS 1.2 only for hosts the user lists, with a warning (R-CRYPTO.5); ahma's own listener hybrid-only, with P-384 certificates and no early data (R-CRYPTO.6); the SSH key broker signs with P-384 key files and says where a key's type stands (R-CRED.12); `ahma doctor` reports the machine's own standing and can probe the endpoints ahma uses (R-DOCTOR.14); the choices that outside news could change are a watch list re-read at every release (R-CRYPTO.7, `docs/crypto-posture.md`); the post-quantum release signature (ML-DSA-87, key `2027a`) is pinned and required from `0.24.0` (R-SIGN.6) |
| Release signing (R-SIGN) | in-progress | Developer-ID signing wired, awaiting the Apple secrets (R-SIGN.1); Windows is a stated assumption (R-SIGN.3); the second, post-quantum release signature (ML-DSA-87, key `2027a`) is pinned and required from `0.24.0` on both `ahma update` and `ahma verify` (R-SIGN.6) |
| OpenTelemetry export | tests-pass | `otel` cargo feature, off by default |
| Code complexity analysis (`ahma simplify`) | tests-pass | `ahma_simplify/SPEC.md` |
| Hardening roadmap (R-HARDEN) | in-progress | R-HARDEN.1 (Landlock ABI 3, truncate) done; planned: same-user isolation, seccomp, network restricted by default, macOS home reads, credentials at the boundary (R-HARDEN.1–8) |
| One policy decision point (R-POLICY.1–2) | tests-pass | `ahma_common::policy::decide`: web, egress, links, SSH signatures, grant admission, tool approvals |
| Team policy in Cedar (R-POLICY.3, .5, .6) | experimental | Forbid-only Cedar files that narrow every userspace decision and tool call; `ahma policy validate`, `list`, `explain`, `export`, `verify` (`ahma_policy/SPEC.md`, docs/cedar-policy.md). R-POLICY.4 (kernel reach) and symbolic proof planned |

---

## 3. Core Requirements

### R1: Configuration-Driven Tools

- **R1.1**: The system **must** adapt any CLI tool for use as MCP tools based on declarative JSON configuration files.
- **R1.2**: All tool definitions **must** be stored in `.json` files within a `tools/` directory (default: `.ahma/`).
- **R1.2.1**: **Auto-Detection**: When `--tools-dir` is not explicitly provided, the system **must** check for a `.ahma` directory in the current working directory. If found, it **must** be used as the tools directory. If not found, the system **must** log a warning and operate with only the built-in tools (`ahma_mcp::builtin_tool::BuiltinTool::ALL`).
- **R1.2.2**: When `--tools-dir` is explicitly provided via CLI argument, that path **must** take precedence over auto-detection.
- **R1.3**: The system **must not** be recompiled to add, remove, or modify a tool.
- **R1.4**: **Reload is explicit, never watched.** The system **must not** watch the tools directory for changes. A tool definition is a command ahma will run and lives inside the agent-writable workspace, so a watcher would turn writing that file into executing it with no human in between (R-HANDOFF.1, R-HANDOFF.7). Reload happens only through the explicit `restart` tool.
  - `restart` replaces the process on every transport (bridge: `POST /restart` → `terminate_all` → `exit(0)`), so it does not send `notifications/tools/list_changed` and **must not** be expected to: no session survives to receive it. The client learns the new tool set by re-initializing.
  - The notification **must** be sent on the one path where the tool set changes inside a live session: `mcp_service::sandbox_config::update_tools`, which overlays a connecting client's `<root>/.ahma/` mid-handshake.

### R1.5: Built-in Tool Names Are Reserved

* **R1.5.1**: The tools ahma implements itself are declared once
  (`ahma_mcp/src/builtin_tool.rs`). The protocol dispatch, the client-visibility
  filter, the harness-guard name healer and the config validator all read that
  one declaration, and the dispatch match is exhaustive over it — a built-in
  that is declared but not dispatched fails to compile rather than returning
  "tool not found".
* **R1.5.2**: A configured tool **must** be refused at load if its name is one
  of them, with an error naming the conflict and the file to rename. Silently
  loading it and then filtering it out of `tools/list` is not acceptable: the
  user gets neither the tool nor a reason.
* **R1.5.3**: Adding a built-in **must** force an explicit answer to whether it
  is exempt from the sandbox-ready gate (R5.1.2), whether ahma's own agent loop
  may call it, and whether it is a harness file tool withheld from clients with
  native equivalents. These are exhaustive matches, not membership lists.
* **R1.5.5**: **A tool that asks a human is not asked about.** `sandbox_grant`,
  `network_grant` and `logs_approve` exist to raise one human question through the
  permission ladder (R-PERM.3) and record nothing without its answer, so they are not
  "mutating" for tool approval (a second prompt for one decision is not safer), they
  still cross the sandbox boundary so trusting a folder never answers for them
  (R-PERM.1.3), and they carry `_meta["anthropic/requiresUserInteraction"]` so a
  harness never auto-approves them (R5.4.5).
* **R1.5.6**: **Tool hints say only what holds.** Every tool in `tools/list` that ahma can
  vouch for carries MCP `annotations` (`readOnlyHint`, `destructiveHint`, `idempotentHint`,
  `openWorldHint`), so a client may skip its own prompt for a tool that only looks. A hint
  is advisory: the sandbox, the grant tools' human question (R1.5.5) and the egress gate
  hold whatever a client does with it. Built-ins: one exhaustive table
  (`BuiltinTool::hints`); read-only means it changes nothing **and** sends nothing off the
  machine, so nothing that mutates, crosses the sandbox boundary or reaches the network
  (`fetch_webpage`, `log_monitor`, `agent`) is read-only. Configured tools: read-only only
  when the author declared `mutates: false`, or declared the read-only lane and this sandbox
  can enforce it (`Sandbox::can_enforce_read_only`, R2.7.4), never from the lane alone where
  no kernel enforces it (Windows, Test mode); otherwise no hint, leaving the spec's cautious
  defaults, and `openWorldHint` is never set for them. Tools re-exported from external MCP
  servers (`server::tool`) carry **no** hints: an upstream server's claim to be read-only
  must not buy it a skipped prompt through ahma (R-PERM.1.3, R-PERM.1.4).
* **R1.5.4**: The `instructions` field of the MCP `initialize` response directs the model to
  use `run_terminal_command` for command execution and describes the session's actual
  execution mode (R2.1).

### R2: Tracked Operations, Async by Default

- **R2.1**: **Every call is a tracked operation; the mode decides how long it waits.** A tool call **must** start its command as an operation in `OperationMonitor` in both modes, so it is visible to `status`, the TUI and the audit log, cancellable, and spills its full output to `output_file`. `tools.execution_mode` (§2.5, R2.4; described to the model per R1.5.4) then decides the answer:
  - **`sync`** — the call waits for the operation to finish and returns its result in the inline format (R2.6.2). The wait is bounded exactly as a default `await` on it would be (R2.5, R2.6.5, R2.6.5.3), because a result written into a connection the client has abandoned is lost; an operation still running at that bound returns its id with a statement that it is still running and how to collect it (`await`). Progress keeps flowing to the call's token during the wait. A sequence waits for its steps within one such window.
  - **`async` (the default)** — the call waits the adaptive inline window (R2.6.1), then returns the operation id; the caller collects the result with `await`, and keeps thinking, reading and planning meanwhile. Operations that may write the workspace still run one at a time, in arrival order (R2.7).
  - **A call may choose its own wait, never its execution path.** MTDF `"synchronous": true` (R2.3), the `blocking: true` argument, and `run_terminal_command`'s unadvertised `execution_mode: "Synchronous"` (R2.6.3) make that call wait as `sync` does; `"synchronous": false` and `blocking: false` make it answer as `async` does. A request to wait wins over a request not to. The call is still a tracked operation, bounded by the same client budget; cancelling its MCP request cancels the operation, as it stopped the command on the direct path this replaces. A sequence that waits runs its steps one at a time and stops at the first step that does not complete successfully; steps reached after the shared window is spent are started without waiting, as in `async`.
  - **A caller that cannot collect a result later waits for its operation, with no client budget.** A terminal hook (`ahma hooks run-shell`) and the CLI one-shot (`ahma tool run`) start their command as a tracked operation like any tool call and wait for it to end, however long it takes (`Adapter::run_to_completion`); the harness owns a hooked call's lifetime (R-SETUP.2.1). its wait for the workspace is announced once and bounded by the command's own time limit (R2.7.1); its result is what the command printed, byte for byte, or a typed error (a time limit, a sandbox denial) rendered as the direct path rendered it; and dropping the wait — Ctrl-C, SIGTERM — cancels the operation, which kills the command's whole process tree (a hook waits, bounded, for the kill before it dies of the signal). There is no other execution path: "synchronous" is only how long a caller waits. Why one path: the direct path had its own progress, audit, queueing and cancellation code, held the MCP request for the whole command regardless of the client's budget, and left `synchronous: true` tools (`git status`, `gh`, the file utilities), hooked commands and CLI one-shots invisible to `status`, the TUI and the hub (R-HUB.8), ungated by `tools.mutex_groups` (R2.7.2) and without a drift report (R2.7.6).
  - **Why async is the default**: a long command (`cargo nextest run`) overlaps the model's own thinking instead of stalling it, and the workspace write queue (R2.7) keeps two commands from interleaving their effects on the workspace; a short command still answers inline within the adaptive window (R2.6.1).
- **R2.2**: On completion, the system **must** store results reliably in `OperationMonitor` (pull channel) and **should** push a best-effort MCP progress notification. Clients rely on the `await` tool for guaranteed result delivery; the push notification is an optimistic shortcut to avoid a round-trip.
- **R2.2.1**: **A per-client progress suppression must be overridable, and must say so when it isn't measured.** `McpClientType::supports_progress()` may suppress R2.2's push for a specific client (currently: Cursor, believed to log a client-side error for valid progress tokens). MCP notifications are one-way, so ahma cannot observe whether the behaviour it works around still exists; unlike the elicitation-budget table (`McpClientType::elicitation_budget`, R5.3.1), which is set from captured measurements, a progress suppression **must** say in its own doc comment when it is asserted rather than measured. `tools.force_progress_notifications` / `--force-progress-notifications` **must** let an operator override the suppression uniformly once it is known to be stale.
- **R2.3**: **Static `synchronous` flag (deprecated).** `"synchronous": true` in an MTDF definition makes every call to that tool wait for its tracked operation (R2.1), exactly as a `blocking: true` call does; `false` makes it answer after the adaptive window. New definitions omit it and rely on `tools.execution_mode`.
- **R2.4**: **Resolution.** The server's mode is `tools.execution_mode`, resolved per §2.5. `--sync` and `--async` override each other, last one wins, because a worker receives its hub's flags first and its session's after them. The retired `tools.force_sync` key is parsed and ignored; an operator who wants every call to block sets `execution_mode = "sync"`.
- **R2.5**: **`await` soft timeout.** The `await` tool waits at most `tools.await_timeout_secs` seconds (default `1800`, i.e. 30 minutes). Resolution order: the call's optional `timeout_seconds` argument, then the `--await-timeout` CLI flag, then `tools.await_timeout_secs` in `settings.toml`, then the compiled-in default. When awaiting by tool filter and no explicit `timeout_seconds` is given, the effective wait is `max(default, longest pending operation timeout)` so a legitimately long operation is never cut short by a shorter await default.
- **R2.5.1**: The timeout is **soft**: expiry **must not** cancel the awaited operation(s), and the returned text **must** state that the work is still running in the background and that the client should call `await` again (by `id` where one was given) to keep waiting. This distinguishes "your wait ended" from "your operation died".
- **R2.5.2**: The resolved timeout from R2.5 **must** be the only deadline on the wait — no inner bound may pre-empt it. `OperationMonitor::wait_for_operation`'s own default cap is shorter than the await default, so `await` **must** opt out of it (`wait_for_operation_bounded(id, None)`). Otherwise expiry past that inner cap is misreported as "completed but no result available" (by `id`) or silently drops a still-running operation from an apparently successful result (by tool filter), defeating R2.5.1.
- **R2.5.3**: **Progress follows the waiting request.** While an `await` is in flight, progress notifications for the operations it is waiting on **must** carry *that request's* `progressToken`, not the token of the `tools/call` that started the operation: the starting call's token is retired by the time anyone awaits, so a validating client discards notifications sent under it and a long `await` shows no liveness. The displaced target **must** be restored when the await returns, so the best-effort completion push (R2.2) still lands.
- **R2.5.4**: **Push notifications assume a listening caller.** The R2.2 push is delivered over the *same live transport connection* that started the operation (`Peer<RoleServer>::notify_progress` in `progress_push.rs`); it is not queued and never replayed, and nothing wakes a caller that has stopped listening. A caller that might stop listening before the operation completes (ends its turn, hands off, disconnects, or exits) **must** block on `await` before doing so. The server `instructions` (`mcp_service/mod.rs`) and the `/ahma` skill doc carry the caller-facing version of this warning.
- **R2.5.5**: **A timeout's accuracy is not a substitute for checking.** How promptly `await` returns and whether the work is finished are different problems, and only the caller can solve the second. The server `instructions` (`mcp_service/mod.rs`) and the `/ahma` skill doc **must** tell the caller to confirm every `operation_id` it started has reached a terminal state before declaring a task complete. This is disclosure, not enforcement: MCP gives the server no way to stop a client summarizing prematurely.

#### R2.6: The inline/async decision belongs to ahma

An operation that finishes quickly should not cost the model an extra `await`
round-trip, and one that takes minutes must not hold an MCP request open. Which
of the two is happening is not known when the call arrives, so ahma waits a
bounded window and decides from the outcome.

- **R2.6.1**: **Adaptive inline window (async mode).** A `tools/call` that spawns an async operation **must** wait a bounded window for it to finish and return the result inline if it does; otherwise it returns the operation id. The window is **not** a fixed constant — it is chosen from whether the session has other operations in flight:
  - **nothing else running** → the long window (`INLINE_WINDOW_IDLE_SECS`). The model has nothing to overlap with and its next move would be `await` anyway, so the wait is free wall-clock and may save a whole LLM turn.
  - **operations already in flight** → the short window (`INLINE_WINDOW_BUSY_SECS`). The model is fanning out; holding this response delays the next command.

  The window **must** additionally be clamped to at most half the caller's single-request budget (R2.6.5), so the call that was meant to save a round-trip can never instead exceed what the client will wait for.
- **R2.6.2**: **A completed operation always states its outcome.** An inline result **must** begin with the operation identity line (R24.7) — what ran, exit code, duration — followed by the command's output, or `(no output)` when it produced none. Bare stdout is not sufficient: a successful silent command (`cargo fmt --check` on clean code) would yield an empty result a model cannot distinguish from a broken tool. A progress notification is best-effort (R2.2) and **must not** be the only place the exit code and duration appear. Every ending is one value, `operation_monitor::Terminal` (`Done`, `Exited`, `Failed`, `TimedOut`, `Cancelled`), finished through `OperationMonitor::finish`: the operation's state, its result and its audit outcome are all read from it, and each kind of ending has one result layout. A command's output is one `CommandOutput` whichever path ran it (the fields a path lacks are left out); a time limit's result is `{"timed_out": true, "reason": …}` and a cancel's `{"cancelled": true, "reason": …}`, whoever ended it. The executor's own deadline used to store its reason as a bare string while the monitor's stored an object, and one reader of the reason understood only the object.
- **R2.6.3**: **No caller-selectable synchronous mode on `run_terminal_command`.** Its input schema **must not** advertise `sync`, `blocking`, `execution_mode`, or any equivalent. Models do not use such a flag selectively — they default to it — and a synchronous `cargo` build blocks one MCP request for longer than several clients tolerate. `execution_mode` remains accepted but unadvertised as the CLI/test escape hatch; the server's mode is the operator's (§2.5). In sync mode a command still returns its result without the model asking, bounded by the client's budget.
- **R2.6.4**: **Ignored arguments are disclosed.** When `run_terminal_command` receives arguments it does not act on, it **must** execute normally and name them in the result. Silently dropping an argument leaves a model believing it took effect.
- **R2.6.5**: **Fallback single-request budget.** When no live-channel signal is available (R2.6.5.3), ahma **must** bound how long it holds one MCP request open by one conservative budget, the same for every client (`McpClientType::request_budget`, `FALLBACK_REQUEST_BUDGET`) — not a per-`clientInfo.name` table, because a product name is no evidence that the connection is alive. Both the R2.6.1 window ceiling and the R2.5 `await` default are bounded by it.
- **R2.6.6**: **A time limit is announced before it stops anything.** A command may run for at most `[tools] timeout_secs` (default 1800 s), which a repository's own `.ahma/settings.toml` may raise for that repository (it is a preference, R-CFG2) and an MCP call may override with `timeout_seconds`. An async operation **must** be alerted once when it has used 80% of its limit, and a command stopped at the limit **must** be told, in the same message, where the limit lives and how to raise it. A healthy 25–30 minute build gate sat at the 30-minute default with neither. Piped, PTY and persistent-session commands do both (`time_limit::NearLimit`, `adapter::timed_out`).
- **R2.6.5.1**: **A shortened wait says so.** When the fallback budget cuts an `await` below the timeout resolved for it, the result **must** state the wait that was applied, the wait that was asked for, and that the operation is still running; otherwise a caller cannot tell a deliberate cap from a hung operation. An explicit `timeout_seconds` argument is honoured verbatim (R2.5.1) and **must not** be reported as capped.
- **R2.6.5.2**: **The fallback is overridable.** `tools.request_budget_override_secs` (settings.toml) / `--request-budget-secs` (CLI) **must** let an operator replace the effective fallback budget for every client uniformly. A `clientInfo.name` that matches no known client (`McpClientType::Unknown`, which gets the conservative defaults) **must** be logged at `warn`, once per distinct name per process, naming the override.
- **R2.6.5.3**: **A confirmed live channel is verified directly, not guessed.**
  - *Probing.* When `AhmaMcpService::push_channel_open()` confirms the bridge has a live push channel to the real client, `await` **must not** apply the R2.6.5 clamp: it uses the full resolved R2.5 timeout and sends a bare MCP `ping` every `LIVENESS_PROBE_INTERVAL`, each bounded by `LIVENESS_PROBE_TIMEOUT`. The first failed probe ends the wait as the R2.5.1 soft timeout, since the caller-facing outcome is the same.
  - *Channel signal.* `ahma_http_bridge` sends the subprocess `notifications/ahma/pushChannelChanged` (params `{"connected": <bool>}`, typed as `ahma_common::mcp_methods::PushChannelChangedParams`) whenever its session's SSE stream opens. `push_channel_open()` defaults to `false` for a worker behind the bridge; a session with no confirmed channel (before the internal proxy hop's SSE opens, or a configured default sandbox scope that lets a client skip SSE by design) **must** fall back to R2.6.5. A process serving the editor **directly** over stdio (the in-process fallback, R-LIFECYCLE.3) starts with it `true`: the pipe is the client, and the probe's `ping` goes to the client itself.
  - *The bridge answers the probe iff it holds the live channel.* `ahma_http_bridge` **must** answer a subprocess-initiated `ping` itself when the session has at least one SSE subscriber, and **must** leave it unanswered when it has none, so the probe times out and the wait ends on the "client gone" verdict. Why: rmcp's streamable-HTTP client awaits each POST inline, so a ping relayed through ahma's stdio proxy would not reach the client until the `tools/call` response lands, while the live SSE stream is itself the liveness being verified. When the client dies its proxy exits, the stream closes, and the next probe goes unanswered.
  - *Requests are not responses.* A subprocess message that carries a `method` is a request: the bridge **must not** match it against a pending client call by id, because the subprocess's and the client's request-id counters are independent and collide.
- **R2.6.5.4**: **A wait that ends early reports the time that passed, never the time that was asked for.** When a liveness probe ends an `await` (R2.6.5.3), the result **must** state how long the wait actually lasted (whole seconds, never exceeding the wall clock), state the requested timeout separately, say that the wait ended because the client stopped answering probes rather than because the timeout expired, and carry the R2.5.1 still-running notice.

#### R2.7: The workspace write queue — safe async

Async overlaps a long command with the model's thinking. Without ordering it also lets two
commands mutate one workspace at once, or lets the model edit sources while a test run is
compiling them. The workspace write queue keeps the overlap and removes the interleaving:
the model thinks concurrently; the workspace is written by one ahma command at a time, in
the order the model asked. It is a lock, not a scheduler — ahma never reorders, merges or
drops work — and it is built so that no crash, kill or power loss can leave it held.

- **R2.7.1**: **One writer per workspace, in arrival order.** Every operation in the
  *exclusive* lane (R2.7.4) **must** take its workspace's lease before it spawns and hold it
  until its whole process tree has exited. A place in line **must** be taken synchronously
  when the call arrives, before anything is awaited or spawned, so arrival order — not task
  scheduling — is execution order. A queued operation stays `Pending`, is cancellable, and
  **must** keep proving liveness (the idle-output watchdog must not kill it for being
  queued); its wait is bounded by its own timeout. When it leaves the queue its clocks
  restart, so its reported duration and its timeout measure the command, and the wait is
  recorded (`queue_wait_ms`) and stated in its result. Every execution path takes part: the
  async path, a caller that waits for its operation (terminal hooks, the CLI one-shot), PTY and
  persistent-session commands. On every path an operation is shown running only once it
  holds its turn, and gives the lease up before its end is published, so a
  caller woken by that end never finds the workspace still held by it. On the async, PTY and
  session paths `adapter::guards::RunGuards::begin` is the one way an operation starts (it waits its
  turn, then marks the operation running, and ends it at once if it was cancelled first), and
  `RunGuards::end` is the one way it ends, and takes
  what the run holds by value: it tells the SSH broker's refusals, compares the deny tier
  (R6.1.7) while the workspace is still held, so another command's writes are not counted as
  this one's, hands its mutex group gate (R2.7.2) and the workspace on, then publishes the ending and audits it. A cancel or a watchdog
  timeout asks the task rather than ending the operation under it (R13.3).
  A caller that waits for its operation to end (a terminal hook, the CLI one-shot; R2.1)
  has no operation id to hand back while it waits, so it **must**
  announce a wait once (a terminal hook writes it to stderr, where
  the harness shows it) and, if its turn does not come within the command's own timeout,
  fail saying the command was **not run** and who held the workspace — never hang silently
  until the caller gives up. `tools.workspace_queue = false` turns it off.
- **R2.7.2**: **The workspace is the repository.** The key is the nearest ancestor of the
  working directory that contains `.git` (a directory, or the file of a linked worktree — so
  worktrees are separate workspaces and the unit of parallelism); without one, the longest
  sandbox scope containing the directory, except that a temp root in scope (R5.2.5) is shared
  space, not a workspace, so a directory under one is keyed to the folder just below it (one
  session's scratch folder, and the drift walk's root, R2.7.6); without that, the directory.
  Paths are canonicalized first. Unrelated workspaces never wait for each other. Command mutex groups
  (`tools.mutex_groups`) are keyed the same way — never by working directory, because
  `cargo test` in a member crate and `cargo build` at the root share one `target/` — and
  match the command line the caller wrote, not the shell program that runs it. Piped, PTY and persistent-session commands take the gate the same way (`RunGuards::gate`): after the workspace lease, held for the whole run and handed on with the lease before the end is published, and a wait past `max_wait_secs` ends the operation `Failed` without running it.
- **R2.7.3**: **A command that has not started says so.** When a call returns while its
  operation is still waiting for its workspace, the result **must** say `NOT started —
  queued behind` the operation(s) ahead of it, named by id, command and age, that it will run
  automatically in order, and that it must not be sent again. A queued `sed -i` that reads
  like an applied one is the failure this prevents. The notice shown while it waits **must**
  name the waiting command *first* and the holder after it, and say why the command waits
  at all (the construct, program or redirection that made it exclusive, or that ahma runs
  nested inside another sandbox so no read-only lane exists): harnesses merge the notice
  into the command's own output and summarise from its first line, and a notice that opened
  with the holder's command made that summary name the wrong command (field report,
  2026-10-31). When the cause is a program of the project's own (named by a relative path,
  or a path under the working directory), the reason **must** also name the way out and who
  takes it: a human adds `{command='<program>'}` to `tools.long_running` (R2.7.10), and
  `ahma settings explain tools.long_running`, which never queues, says how. When the line
  as written could not use that entry (something is piped or chained to the program), the
  reason says the program must be run by itself: advice the line cannot follow would be
  given again on every retry. Field case,
  2026-11-18: `scripts/audition unread`, which writes one file outside the workspace, waited
  twenty minutes behind its own agent's test run; the notice said why and not what to do, so
  the owner's page showed "sent, not received" for answers the agent had already read.
- **R2.7.4**: **Three lanes, and the read-only lane is the kernel's word, not ahma's.**
  - *Exclusive* (the default) takes the lease.
  - *Read-only* takes none and never waits. The command is spawned with a sandbox that
    grants the workspace (and its git storage) **read and execute only** — Landlock on
    Linux, a write-free Seatbelt profile on macOS — plus `GIT_OPTIONAL_LOCKS=0`, so a
    command wrongly classified read-only fails with a permission error; it cannot write.
    Where the kernel cannot enforce it (Windows, Test-mode sandboxes, a macOS ahma nested
    in another Seatbelt profile, a kernel without Landlock) the read-only lane **must not**
    exist and every command is exclusive, except a watcher, which is service.
  - *Service* — long-lived by design, like the log monitors (`livelog`) — takes no lease,
    because holding it for a server's life would stall every later command. A shell line
    is service in two cases, both only when no program writes through its own arguments
    (`sed`, `sort -o`, `curl -o`, …) or runs under an environment assignment: every program
    reads and every writing redirection or `tee` file lies outside the workspace and every
    other repository the session can write, resolved through symlinks (a CI log written to
    the session's scratch directory: a writable scope that is no repository — the harness's
    own scratch directory, a cache, temp — is not a workspace); or the line is a watcher
    (`gh run watch`, `gh pr checks --watch`, `tail -f`) where no read-only lane exists.
    Service trades the kernel's read-only guarantee for ordering only, which is why it
    requires the stricter program set.
  - *`git fetch` and `git push`* are service: they write only the repository's own
    metadata, which git locks itself and no build reads or writes, so they never wait
    behind a build. A push that may run a pre-push hook (the repository has
    `hooks/pre-push`, a git config mentions `core.hooksPath`, or the repository cannot be
    told) is exclusive unless it passes `--no-verify`, because a hook runs arbitrary code.
    A line that also writes a file, changes directory, or uses an option that checks out
    files or runs a program of the caller's choosing (`--update-head-ok`, `--upload-pack`,
    `--receive-pack`, `--exec`) is exclusive. They are never read-only: they write.
  - *`git add` and `git commit`* are service on the same grounds: they write only the
    index, objects and refs. `git add` runs no hook. A commit may run `pre-commit`,
    `prepare-commit-msg`, `commit-msg` and `post-commit` (`--no-verify`/`-n` skips the
    first and third), so with one installed, a `core.hooksPath` setting, or a repository
    that cannot be told it is exclusive; a commit without its own message (`-m`, `-F`,
    `-C`, their long forms or `--no-edit`) opens an editor and is exclusive too. Field
    case (2026-11-23): `git add … && git commit -F - <<'EOF'` waited five minutes behind a
    test run. The reason a line waits (R2.7.3) is judged like its lane: a quoted heredoc is
    left out, so that commit is never blamed on its heredoc.
  - *MTDF tools* take their lane from `concurrency` (`exclusive` | `read_only` |
    `service`), the nearest declaration winning (subcommand over parent subcommand over
    tool), resolved once when the definition is parsed. The bundled tools **must** declare
    their lanes, because the default is exclusive: their plain reads (`file-tools`
    `ls`/`cat`/`grep`/…, `git` `status`/`log`, `gh` list/view commands) are `read_only`, and
    `gh run_watch`, which follows a CI run for minutes, is `service`.
  - *Shell command lines* are classified by a conservative classifier. It reads as
    readers: plain readers (`git status/diff/log/show/ls-remote`, the listing forms of
    `git branch/tag/remote/config/stash/worktree`, any of them after `-C <dir>`,
    `--no-pager` or `-P`, `rg`, `grep`, `ls`, `cat`, `tail` —
    followers included, since a reader that never ends must not hold the workspace for its
    whole life —, `ps`, `sed` without `-i`, `gh` viewing commands including `gh run watch`
    (`gh api` only with no method other than GET and no `-f`/`-F`/`--field`/`--raw-field`/
    `--input`), the `gh` commands that change only GitHub and nothing on disk (`run rerun`/`cancel`,
    `workflow run`, `pr comment`/`review`/`edit`/`ready`, `issue comment`/`create`/`edit`/`close`/
    `reopen`; never `pr checkout`/`merge`/`close`/`create`, a download or a clone, which can touch
    the checkout; field case 2026-12-16: a CI watch ending in `gh run rerun` held the workspace
    for the whole run), `curl` without an output file, a version query (`cargo`/`rustc`/`rustup`
    `--version` or `-V`, and an installed cargo subcommand's, `cargo deny --version`), ahma's own
    listing commands, …); **pipelines
    and lists** of readers (`grep … | head`, `cd src && ls`, `2>&1`, `>&2`, `>/dev/null`,
    `&>/dev/null`, `< /dev/null`, `tee` with no file, a plain `$VAR`); `sleep`; a `NAME=value`
    assignment before a reader, or on its own (`S=/path; grep … $S`); an
    `until`/`while`/`if`/`for … in` list (a standalone `!` negating a command included) whose every command reads (a CI poll such as
    `until gh pr checks 87; do sleep 60; done`); and the system diagnostics an agent runs to
    see why a job is slow (`uptime`, `sysctl` without `-w` or `name=value`, `vm_stat`,
    `iostat`, `top`, `lsof`, `pgrep`). Those must never queue behind the job they inspect. A `$(…)` substitution is judged by the command it runs, so
    `echo "$(gh pr view 87)"` is a reader and `echo $(rm x)` is not. It treats a backtick
    substitution (inside double quotes too, where the shell still runs it; inside single
    quotes a backtick is a character), a braced expansion other than a plain `${NAME}`, a
    writing redirection into a workspace or to a target it cannot resolve
    without expansion (`$OUT`, a glob, `~`, a relative path after `cd`), grouping, an escape
    or an unknown program as exclusive. It is permissive only where the kernel lane makes a mistake harmless. A heredoc with a quoted delimiter (`<<'EOF'`, `<<"EOF"`) is inert text on stdin: a line whose only heredoc is that, closing on its last line and nowhere earlier, with nothing after it, is judged as its first line without the heredoc (`lane::without_quoted_heredoc`), so `cat > <scratch>/file <<'EOF' … EOF` is the write outside the workspace it is, while `python3 - <<'EOF'` and an unquoted heredoc stay exclusive. Field case: a scratchpad file written that way waited five minutes behind a build.
- **R2.7.5**: **No result is lost to a forgotten `await`.** Each session remembers every
  operation it started whose call returned without the result. Once one has finished, its
  outcome (identity line, output tail, output file) **must** be prepended to the next tool
  result the session returns, whatever the tool, exactly once. An `await` delivers exactly
  the operations it renders in its answer — never one it did not show (an `await` without an
  id waits only for operations still running, and a `tools` filter excludes others), which
  is then prepended to that same answer instead.
- **R2.7.6**: **Drift is reported, because not every writer can be ordered.** A harness's
  own editor (Claude Code's `Edit`) never passes through ahma. After an operation of at
  least two seconds that is not a service, ahma **must** list the files in its workspace
  whose modification time falls inside its run — `.gitignore`d paths, `.git/` and ahma's log
  directory excluded, at most 20 named, the walk bounded, and never outside the sandbox
  scope (a `.git` above every scope may key the lease, but the walk is clipped to the
  longest scope containing the working directory) — in the result
  (`changed_during_run`), saying who could have written them: anyone including the command,
  or, for a read-only command, someone else. It is detection, not prevention: optimistic
  concurrency, with no watcher and nothing to clean up. PTY and persistent-session commands are exclusive (R2.7.1) and carry the same report in their result.
- **R2.7.7**: **No stale locks, by construction.** The cross-process half of the lease is
  an advisory kernel lock (`flock` / `LockFileEx`) on a rendezvous file in the per-user
  runtime directory (`<runtime dir>/locks`), **never** inside any sandbox scope, where the
  agent could delete it while it is held. The kernel releases it when the holder dies for
  any reason; no lock is ever represented by a file's existence. The holder publishes who it
  is beside it (advisory; the kernel lock is authoritative). A command run under a lease
  inherits `AHMA_HELD_WORKSPACE_LEASE`, and an ahma it starts does not wait for a lease its
  ancestor holds (which would deadlock). The detached per-user hub **must not** inherit
  it: it outlives the tree that started it, and it and every session worker it spawns would
  otherwise skip that workspace's lock for good. If the rendezvous file cannot be opened,
  ordering degrades to in-process only, with a `warn` — it never wedges. Within one process
  the order is strict FIFO; across processes the kernel lock guarantees mutual exclusion but
  not arrival order.
- **R2.7.8**: **Edits wait for commands that rewrite sources.**
  - *Refusal.* ahma's own file tools (`write_file`, `replace_in_file`, `multi_edit`,
    `apply_patch`) **must** refuse an edit while an exclusive operation that may rewrite
    source files holds the edited file's workspace, naming it, how long the same command
    usually takes, and saying to `await` or `cancel` it (`tools.edit_guard`, default on).
    The full refusal is given once per running command; every later refusal for the same
    command is one line. The file tools and the hook below share one decision
    (`WorkspaceQueue::edit_conflict`).
  - *What blocks.* What a holder does to sources is classified where the command is known
    and published with the holder (`SourceEffect`). A build, test or linter *reads* sources
    and **must not** block an edit: the drift report (R2.7.6) already says the run may have
    seen it, and a refusal would force an `await` that undoes the overlap R2.7 exists for. A
    formatter, codemod, checkout or package manager *rewrites* them and blocks. Anything
    unrecognised is treated as a rewriter, but blocks only inside the subtree it runs in
    (its footprint) when that is narrower than the workspace. A holder record without these
    fields (written by an older ahma) blocks every edit.
  - *Project readers.* A project may declare its own source-reading wrappers
    (`tools.source_readers`, a preference-tier list of command prefixes matched in whole
    words); a wrong entry costs a stale verdict the drift report names, never confinement.
    The wrappers `timeout`, `time`, `nice`, `caffeinate` and `env NAME=…`, parsed strictly
    (an option they do not know leaves the line unknown; `nohup`, which writes `nohup.out`,
    is never stripped), are judged by the command they run, in every lane and for the edit
    guard; `env` with any other argument runs a program nothing here can see, so it is
    unknown. A declared prefix is matched **per segment**, never against the whole line: it excuses
    its own command, not what is chained after it, so `scripts/heavy && sed -i … src/f.rs`
    is judged by the `sed`. A writing redirection keeps the line unknown unless every
    segment is a declared reader (a wrapper writing its own log). Loading a dotenv file
    (`source ./.env`, `. .env.local`) and setting shell options (`set -a`, `set -euo
    pipefail`) read nothing, so `source ./.env && scripts/coach-reference.sh … | tail` is a
    reader once the script is declared (field case: declaring it changed nothing before);
    sourcing any other file runs code and stays unknown. A refusal whose holder runs one of
    the project's own programs (a relative path such as `scripts/coach-reference.sh` at the
    head of **any** segment, not only the first word) that is not declared **must** name it
    and tell the agent to ask the user to run `ahma setup`, which offers it after checking it
    (R-SETUP.3.4); it names no setting, since the person who decides should not need to
    know one. A generic program (`python3`, `bash`, `make`), an absolute path, or
    `gradlew`/`mvnw` is never suggested: declaring one would excuse every command that
    starts with it. The guard **must** also record, beside its lock, each such program that
    held an edit, once per run (its first, full refusal), so `ahma setup` can offer it.
  - *Pre-edit hooks.* `ahma hooks install` **must** install the same check as a pre-edit
    hook in every supported client that has one — Claude Code, Codex (`apply_patch`, paths
    read from the patch), Copilot CLI, Cursor and Antigravity; VS Code's agents run those
    files — each in that client's own matcher and decision format, under its own managed id
    so `uninstall` and `status` see it apart from the shell hook. The hook never waits,
    always exits 0, and emits only a deny; otherwise no decision where the client's contract
    defines "no decision", and the plain `allow` ahma's shell hook already sends where that
    is unverified (Cursor, Antigravity; R5.5.5). It checks tool names itself, because some
    hosts (VS Code's Local agent) ignore matchers. It cannot see the server's sandbox
    scopes, so outside a git repository it also probes every ancestor of the edited file
    that has a rendezvous file — the server keys such a workspace by its scope. A string is
    read for patch paths only when it *is* a patch (`*** Begin Patch`), never when file
    content merely quotes one.
  - A client with no pre-edit hook, or one that does not enforce the deny, is covered by
    R2.7.6 alone.
- **R2.7.9**: **The queue is visible, and seeing it never queues.** `ahma queue` lists every
  workspace lease published beside its lock — the holder's command, pid, age, session and
  whether that process is still alive — with a first line that says whether anything is
  blocked at all (R-PERM.9), and the same facts appear in the TUI and the `status` tool;
  `ahma queue` and `status` render them with one function (`queue_report`), so they never
  disagree. It reads the records without taking a lock, so an agent whose every command is
  waiting can still run it. A dead holder is listed as dead (its OS lock is already gone,
  R2.7.7), never hidden. A lock directory that exists but cannot be read — inside ahma's
  own sandbox it is out of scope by design — **must** be reported as "cannot tell", with
  where to look instead, and never as "no workspace is held".
- **R2.7.10**: **A command that waits for a person, or runs for hours, does not hold the
  queue — when the human says so.** `[tools] long_running` (entries `{ command, timeout_secs? }`)
  lists commands that run in the `service` lane, without the lease, with their own timeout in
  place of the tool timeout (`timeout_seconds` on the call still wins). A line matches only
  when it is exactly one plain command, starting with the entry as whole words: a list, pipe,
  redirection or substitution never rides along without the lease. How the command is reached
  does not change which command it is, so two spellings match as well: leading `cd <dir>`
  steps before it (`cd /repo && scripts/audition ask r1`; anything else chained before or
  after still takes its turn), and the program named by a longer path that ends in the
  entry's at a path separator (`./scripts/audition`, `/repo/scripts/audition`; never
  `myscripts/audition`, and never an assignment whose value ends that way:
  `X=/scripts/audition cargo build` runs `cargo`). Field case, 2026-11-18: a session started in the folder above its
  checkout can write the line no other way, so the declared command never matched there and
  its day-long wait held the workspace. What a declared command starts may stay running
  after it (R-PROC.5). The key is Security tier
  (R-CFG2.1): only the user's own `~/.ahma/settings.toml` may declare one, never a
  repository's file, and no agent can, because a lease-free command runs beside every other
  writer. Field case: a local review server that waits hours for the owner's answer was killed
  at the 30-minute tool timeout while every later build queued behind it.
- **R2.7.11**: **Doubt is cheap: a line held only because it is not known to read holds the workspace for at most 30 seconds.** The classifier keeps a line exclusive whenever it cannot prove it only reads, which is right for safety and wrong about time: such a line held the lease for its whole run. A shell line classified exclusive **only** for doubt (`lane::held_only_for_doubt`: no heredoc and no redirection that opens a file (`>/dev/null` and `2>&1` open none; field case 2026-12-16: a line with `>/dev/null 2>&1` held the workspace for a whole CI run), no reader writing through its own arguments, and no program it runs is a known writer — builds and tests, package managers, interpreters and shells, version control, file movers and formatters, the wrappers that run another program, or a program named by a path or a variable, which is the project's own) **must** take the lease as usual and hand it on after `lane::SOFT_HOLD` (30 s) while it runs on (`Lease::release_after`); waiters are told it is not known to write and hands the workspace on within that time. A lane declared in MTDF, a known writer, and every other line hold the lease until they end, as before. A wrong guess therefore costs the next writer 30 seconds, and the drift report (R2.7.6) names any file that changed meanwhile. Field case: `gh run watch … > /dev/null 2>&1; echo "exit=$?"; gh release view …` held the workspace for ten minutes because `gh release view` was no known reader, and a `cargo nextest run` failed after waiting its whole timeout; `gh release view|list` and `gh workflow view|list` (and `[`) are now known readers too. Keying the queue by a leading `cd` into another directory was considered and left out: a command run from elsewhere can still write the workspace through an absolute path.
- **R2.7.12**: **Waiting on a cloud action never holds a workspace.** A command that only reads from or waits on something outside every workspace (CI, a deploy, a cloud API) writes nothing there, so it **must not** wait behind a writer or hold back an edit.
  - The classifier knows the cloud waiters and readers: `gh run watch|view`, `gh pr checks`, `aws <service> wait|describe-*|list-*|get-*` (not `s3`, `s3api` or `get-object`, which write local files), `kubectl`/`oc` `get|describe|logs|wait|rollout status`, `gcloud` describing, listing, logging and waiting verbs, `docker`/`podman` `logs|ps|inspect|events|stats`, and `sleep`. A polling loop of them, its `break` and `continue`, and `out=$(…)` assignments (discarding output to `/dev/null` included) are judged by what they run.
  - `run_terminal_command` takes `read_only: true` for a line the classifier cannot read, such as a project script that only waits on CI. It runs in the read-only lane, where the kernel refuses any workspace write, so the request needs no trust, only enforcement. Where the kernel cannot enforce the lane (Windows, a nested macOS ahma) it is not honoured, and the reason says so.
  - A redirection whose target is a shell variable (`> $LOG`) cannot be placed, so its line still takes its turn: write the path out.
- **R2.7.13**: **A holder is named by its command with the secrets removed.** A command line is data that may hold a secret (`curl -H "Authorization: Bearer …"`, `API_TOKEN=… ./deploy`), not a label. The title a holder is known by **must** be its command on one line through the same redaction command output goes through (`ahma_log_monitor`), wherever it goes: the `queued behind` text another session's model is returned, and so sent to that session's provider; the holder file in the runtime directory; an edit's refusal; `ahma queue`; the log. A message names a holder by at most the first 160 characters of that line, and the notice names the waiting command the same way. What a command does to sources (R2.7.8) is classified from the command as written, before anything is removed. Before this rule the whole command line crossed from one session to every other session waiting on the workspace.

### R3: Performance

- **R3.1**: Command dispatch **must** stay low-latency via direct sandboxed spawns; the budget is enforced by the `latency_guard_test` benchmarks.
- **R3.2**: Persistent shell sessions (opt-in via `session_id`) are tracked per session and automatically cleaned up on shutdown. A call **must** ask for a session or a terminal (`pty: true`), not both: a terminal inside a session is not supported, so such a call is refused with the reason (`ShellRunner::from_args`), rather than run in the session without the terminal it asked for.

### R4: JSON Schema Validation

- **R4.1**: All tool configurations **must** be validated against the MTDF schema at server startup.
- **R4.2**: Invalid configurations **must** be rejected with clear error messages.
- **R4.3**: Schema supports: `string`, `boolean`, `integer`, `array`, required fields, and `"format": "path"` for security.

---

## 3.5 Configuration Standard (R-CFG)

Server configuration (everything except MTDF tool definitions) **must** be deterministic, inspectable, and tamper-resistant. Environment variables are ambient, persistent state: they leak across sessions, are settable by any process sharing the user's environment, and are invisible at the invocation site, so they are not a configuration source. R-CFG is the single source of truth for configuration resolution.

### R-CFG1: Configuration Sources and Precedence

- **R-CFG1.1**: There are exactly four configuration sources, resolved highest-precedence first:
  1. **CLI flags** — including flags passed via the `args` array in an IDE's `mcp.json`. This is the canonical way to configure ahma per-project from an MCP client.
  2. **Project settings** — `<workspace>/.ahma/settings.toml` (Preference-tier keys only, see R-CFG2).
  3. **User settings** — `~/.ahma/settings.toml` (or `--settings-path <file>`).
  4. **Compiled-in defaults**.
- **R-CFG1.2**: `AHMA_*` environment variables are **not** a configuration source. A set retired variable (R-CFG7) is ignored, with a startup `warn` naming the replacement flag or key.
  - **R-CFG1.2.1**: **Retirement binds every binary and every subcommand.** A variable ignored by `ahma serve` **must** be ignored by `ahma-tui`, by subcommands with their own configuration resolution (`ahma update`, `ahma uninstall`), and by MCP tool handlers alike; otherwise one variable has two meanings inside one product. The warn-and-ignore verdict **must** live in **one** function every surface calls, low enough in the crate graph that every surface can reach it, and that function **must** return only *whether* the variable was set, never its value, so a caller cannot accidentally honor one. This **must** be enforced by a test that reads the documented retired set and fails on any direct read.
  - The one exception is the **bootstrap installers** (`scripts/install.sh`, `install.ps1`, `install-local.sh`), which run *before* any `ahma` binary exists: there is no flag to pass and no settings file to read. Once `ahma` exists, `ahma update --install-dir` is the supported route.
- **R-CFG1.3**: The only environment variables production code may read are: (a) platform/ecosystem standards (`HOME`, `PATH`, `RUST_LOG`, `NO_COLOR`, `TERM`, `XDG_*`, `APPDATA`, `USERPROFILE`, `OTEL_*`, `TRACEPARENT`), and (b) **internal plumbing** variables used for parent→child process communication (e.g. `AHMA_MCP_ARGS` bridge→subprocess). Internal plumbing variables **must** be listed in a single table in `docs/environment-variables.md` marked `INTERNAL`, **must** be set only by ahma itself, and **must never** widen security scope relative to the parent's resolved configuration.
- **R-CFG1.4**: Every boolean setting **must** be expressible as on *and* off at every source level (`--x` / `--no-x` flag pairs; `Option<bool>` settings keys). OR-combining sources (where any source can enable but none can disable) is forbidden — a higher-precedence source **must** be able to turn a lower-precedence setting off.

### R-CFG2: Trust Tiers

- **R-CFG2.1**: Every setting is classified into one of two tiers:
  - **Security tier (S)**: anything that weakens or shapes the security boundary — sandbox disable/defer, sandbox scopes, working dirs, temp access, package-cache write, task vault, auth token and token path, rate limits, TLS directory, session isolation, update signature verification.
  - **Preference tier (P)**: everything else — timeouts, tool bundles, tools dir, logging, token minimization, instance label, transport tuning.
- **R-CFG2.2**: Security-tier settings **must not** be honored from the project settings file. A cloned repository must not be able to weaken the sandbox that is about to contain it (the `.vscode/tasks.json` attack class). Security-tier keys found in `<workspace>/.ahma/settings.toml` **must** be ignored and reported at `warn` with the key names.
- **R-CFG2.3**: The two most dangerous switches — disabling the sandbox entirely and skipping update signature verification — **must** be CLI-flag-only (`--no-sandbox`, `--insecure-skip-verify`). They may not be set from any settings file, so that they are always visible at the invocation site (process listing, `mcp.json` args) and never persist invisibly.
- **R-CFG2.4**: Nested-sandbox auto-detection (R7) remains the only non-CLI path to a disabled internal sandbox, and **must** log why it triggered.

### R-CFG3: Project Settings File

- **R-CFG3.1**: `<workspace>/.ahma/settings.toml` is loaded when the tools directory auto-detection (R1.2.1) or `--tools-dir` identifies a `.ahma` directory. Same schema as user settings; Security-tier keys rejected per R-CFG2.2.
- **R-CFG3.2**: Merge semantics are per-key scalar override (project over user). List-valued keys replace, never concatenate, so the effective value is always attributable to one source.
- **R-CFG3.3**: `--no-settings` disables **both** settings files for the invocation.

### R-CFG4: Resolve Once, Then Immutable

- **R-CFG4.1**: All configuration **must** be resolved exactly once at startup into an immutable resolved-config structure passed down by constructor argument. No production code may read configuration (env, settings files) after startup; runtime re-reads are a tamper channel.
- **R-CFG4.2**: Only the configuration-resolution module may call `std::env::var*` for `AHMA_*` names. This **must** be enforced by a CI check (grep test or clippy `disallowed-methods`) with an explicit allowlist for R-CFG1.3 reads.
- **R-CFG4.3**: The sandbox scope derived from resolved configuration remains subject to R5.1: set once, never mutated.

### R-CFG5: Provenance and Observability

- **R-CFG5.1**: `ahma settings show --origin` **must** print every effective setting with its value, source (`cli` / `project` / `user` / `default`), and for file sources the file path. Every setting but the ledger keys (R-CFG10.7: grants, which their own commands list: `ahma sandbox list`, `ahma permissions list`, …), each a row of `settings_origin::setting_rows`; every flag that overrides a setting is recorded as its source; and a secret key's value (`auth.require_token`) is shown as `<redacted>` in every report.
- **R-CFG5.2**: At startup the server **must** log one `info` line per setting whose effective value differs from the compiled-in default, including its source. Security-tier deviations, and keys with no known tier, **must** log at `warn`. The report and `ahma settings show --origin` use one provenance resolver (`ahma_common::settings_origin`), so they cannot name different sources for one key.
- **R-CFG5.3**: The documented precedence and the implemented precedence **must** be the same and **must** be covered by a matrix test (every source pair, at least one Preference and one Security key).

### R-CFG6: Strict Parsing (Fail Closed)

- **R-CFG6.1**: A settings file that exists **and can be read** but fails to parse **must** abort startup with a clear error. Silently falling back to defaults is forbidden — a tampered or corrupted file must not silently change behavior. This applies only to a *read-but-unparseable* file: a settings file that cannot be *read* at all — missing, or permission-denied because it lives in the out-of-scope control-plane directory `~/.ahma` (R5.4.8) — is **not** a parse failure and **must** fall back to compiled-in defaults (with a `warn` for the permission-denied case), never abort.
- **R-CFG6.2**: Unknown keys in the `[sandbox]` and `[auth]` tables **must** abort startup (a typo in a security key must not be silently ignored). Unknown keys elsewhere **must** produce a `warn` listing each key (forward compatibility).
- **R-CFG6.3**: On Unix, a settings file that is group- or world-writable **should** produce a startup `warn` naming the file and `chmod go-w`.
- **R-CFG6.4**: "Abort" **must** mean *refuse*, never *let through*, wherever a non-zero exit is not a refusal. A harness reads a hook's non-zero exit as "no decision" and runs the call as written — so a hook entry point (`hooks exec`, `hooks edit-guard`) that exited on an unparseable settings file ran every hooked command **unsandboxed**, unlogged, with nothing said to anyone (field report, 0.22.4: a second `[tools]` table appended to `~/.ahma/settings.toml`). Therefore:
  - A hook entry point that meets an unparseable settings file (user or project) **must** refuse every call it would have sandboxed, in the harness's own deny format, and exit 0. The refusal **must** be one line naming the file, the line, the text on it, the parser's reason and the fix, and **must** end with a command that confirms the fix (`ahma doctor`). It is audited as `refuse_fail_closed`. A call the hook would not have sandboxed (hooks inactive, not a shell call) is not refused.
  - Any other failure of a hook entry point after its arguments parse — an error returned from it, or a panic — **must** likewise become a refusal naming the failure, never a non-zero exit.
  - `ahma doctor` and `ahma settings` are how the file gets fixed, so they **must** run on compiled-in defaults after a one-line warning rather than abort. Every other command aborts per R-CFG6.1.
- **R-CFG6.5**: **A report of a file that does not parse never quotes a secret.** A parse error names its line and quotes it so a person can find it. A line that names a secret (`token`, `key`, `secret`, `password`, `passwd`, `credential`, `authorization`, `cookie`, in any case) is quoted up to its first `=` and no further (`api_key = <not shown>`); a table header is quoted whole. So is a line with a URL that has a part before `@`, whatever the line's name. This holds for `~/.ahma/settings.toml`, a repository's `.ahma/settings.toml`, `~/.ahma/config.toml`, and a repository's `.ahma/mcp-clients.toml`, `.ahma/agent-profiles.toml` and `.ahma/session.toml` (`config::toml_error_summary`, the one function every such report goes through), in the one-line summary, in the full report the startup path prints, and in the `warn` line the log keeps. The parser's own multi-line report is used only where the line may be shown. An unclosed `${` in a config value is reported without the text after it. For such a line the parser's reason is given without what it quotes, because a type error repeats the value (`invalid type: integer …`). Why: the commonest syntax error on a key's line is a missing closing quote, and the report is logged, shown in a terminal and returned to agents.

### R-CFG7: Retired `AHMA_*` configuration variables

- **R-CFG7.1**: The security-tier `AHMA_*` variables (`AHMA_DISABLE_SANDBOX`, `AHMA_SANDBOX_SCOPE`, `AHMA_SANDBOX_DEFER`, `AHMA_WORKING_DIRS`, `AHMA_TMP_ACCESS`, `AHMA_DISABLE_TEMP`, `AHMA_NO_PACKAGE_CACHE_WRITE`, `AHMA_TASK_VAULT`, `AHMA_REQUIRE_TOKEN`, `AHMA_REQUIRE_TOKEN_PATH`, `AHMA_TLS_DIR`, `AHMA_INSECURE_SKIP_VERIFY`) are ignored with a `warn` (R-CFG1.2).
- **R-CFG7.2**: Every other `AHMA_*` configuration variable is ignored the same way; only the R-CFG1.3 allowlist and the INTERNAL/TEST variables of `docs/environment-variables.md` are read.
- **R-CFG7.3**: Retiring or adding a variable updates `docs/environment-variables.md`, `skills/ahma/SKILL.md` and the README in the same PR (AGENTS.md R-DOC).

### R-CFG8: Required Tests

- **R-CFG8.1**: Red team: with `--no-sandbox` in the environment, the sandbox **must** still be enforced (write outside scope blocked).
- **R-CFG8.2**: Red team: a project `<workspace>/.ahma/settings.toml` containing `sandbox.disable = true`, widened `sandbox.scopes`, or `auth` keys **must not** affect behavior, and the ignored keys **must** appear in startup warnings.
- **R-CFG8.3**: Precedence matrix per R-CFG5.3; parse-failure abort per R-CFG6.1; `--no-x` overriding a settings-file `x = true` per R-CFG1.4.

### R-CFG10: One-Line Settings Edits

- **R-CFG10.1**: `ahma settings set <table>.<key> <value>` and `ahma settings unset <table>.<key>` **must** change exactly that key, in its own table, through the renderer the startup sync uses — so a file can never gain a second table — and print the old and new value. The value is read as TOML, else as a plain string, so a string needs no quoting. Field case: a suggested shell line ending in a `#` comment failed in interactive zsh (which does not treat `#` as a comment by default), the human appended a raw `[tools]` table instead, the file gained a second `[tools]`, and every hooked command ran unsandboxed (R-CFG6.4).
- **R-CFG10.2**: It **must** refuse, writing nothing, an unknown key, a value the setting's type rejects, and a file that does not parse (naming its line, R-CFG6.4); and it **must** re-read the file it wrote.
- **R-CFG10.3**: Every remediation ahma prints for a setting **should** be that one command, and any command ahma suggests a human paste **must** be a single line without a trailing comment, valid as written in bash, zsh, fish and PowerShell where the command itself is.
- **R-CFG10.4**: The compiled-in defaults **must** equal what an empty file — and a file with every table present but empty — parses to. A struct whose derived `Default` disagreed with its serde field defaults made "no settings file" quietly differ from "an empty one" (the TUI's permission advisor was off without a file, on with one).
- **R-CFG10.5**: Every setting changed through a human surface — `ahma settings set|unset`, and the settings panel and toggles of `ahma tui` — **must** write one audit record per key to `~/.ahma/permissions-audit.jsonl`: kind `setting`, the dotted key, `<file>: <before> -> <after>`, and the surface that changed it (R-GUI.7). A secret key's values are redacted and a long one cut. It records, it does not grant: `setting` is never listed by `ahma permissions list`. A ledger key is not recorded twice: its dedicated writer already audits it with the richer record.
- **R-CFG10.6**: `ahma settings set|unset --project` edits this repository's `.ahma/settings.toml` (a `--path` that names such a file is treated the same way). A security-tier key **must** be refused there, naming the user-file command — it would be ignored and reported at every startup (R-CFG2.2), and silently writing it made the file look like it had taken effect. A project file is written with its own header and without the security-tier tables, so it does not suggest they are settable there. With no `.ahma` directory it **must** refuse rather than guess a location.
- **R-CFG10.7**: `ahma settings set|unset` **must** refuse a *ledger* key (`sandbox.persistent_scopes`, `sandbox.ssh_sign`, `permissions.tool_approvals`, `log_targets.approvals`, `network.allow`, `web.always_allow`, `web.never_allow`, `open_url.allow`, `open_url.repos`) and name the dedicated command. Those commands check the value against the hard denylist or the host and domain patterns and write the audit record; `settings set` did neither. This only narrows what `settings set` accepts.
- **R-CFG10.8**: The result of `ahma settings set|unset` **must** be readable by a human who does not know the key. After the value before and after, each on its own line, it **must** say in sentences: what the setting does (the R-CFG11.2 description, not a second copy); where the change applies — every repository on this machine for the user's own file (and whether a repository's own file can override the key, per its R-CFG2 tier), this repository only for `--project`, the repository a file belongs to for a repository's file named with `--path` (which need not be the one the command ran in, so its undo names the file and never `--project`), or only an ahma started with `--settings-path` for any other file named with `--path`; for a list, the entries the new value no longer holds, and that `set` replaces the whole list; and the one command that restores the previous value. A value that was already set says that nothing changed and still says where it applies. Field case, 2026-11-19: a human pasted a suggested `settings set tools.long_running …` holding one entry, got `old list -> new list (file)` on one line, and could tell neither that an entry declared earlier for another project was gone nor whether the new entry reached one repository or all of them. **A secret key's value is never printed** (`auth.require_token`, the key marked redacted, R-CFG5.1): `was:` and `now:` read `<redacted>` or `(unset)`, and where a command would have to hold the old value to undo the change, the undo line says to set the key again to the value it had instead. Whether it was set is not a secret; the value is. `SettingsEdit::before_text` and `after_text` take the key for this reason, so no caller can print a value without it; the setup plan's preview goes through the same two functions.

### R-CFG11: Every Setting Explains Itself

- **R-CFG11.1**: `ahma settings explain <table>.<key>` **must** print what the setting does, its compiled-in default, who may set it (you alone, or a repository's `.ahma/settings.toml` too — the R-CFG2 tier), and the command that changes it. With no key it lists every setting by table. An unknown name is refused and the nearest real names are offered. It reads only compiled-in text, so it works from inside the sandbox and is on the read-only lane (R2.7.4).
- **R-CFG11.2**: The description **must** be the comment `render_documented` writes above the key, not a second copy: the settings file and `explain` are one text, so they cannot disagree, and a key `render_documented` does not describe is not a setting. A test fails for any known key without a description.
- **R-CFG11.3**: A ledger key (R-CFG10.7) **must** be explained with its dedicated command (`ahma sandbox grant`, `ahma network allow`, …), never `ahma settings set`.

### R-CFG9: Test-Only Configuration

Production and test code must be separated so that test harness machinery can never alter production security decisions.

- **R-CFG9.1**: Test-only behavior **must** be controlled exclusively through:
  1. `#[cfg(test)]` compile-time gates (preferred — zero runtime cost in production builds).
  2. The `AppConfig.is_server_child` field (set only via the `--server-child` CLI flag or the `AHMA_SERVER_CHILD` internal plumbing variable, which is set by the parent ahma process before spawning a subprocess).
  3. Constructor/function parameters (dependency injection).
- **R-CFG9.2**: Production code **must not** read `NEXTEST`, `CARGO_MANIFEST_DIR`, `CARGO_LLVM_COV`, `CARGO_TARGET_DIR`, or any other cargo-set environment variable. These variables are set by the build/test toolchain and must not influence runtime security decisions. The `--server-child` flag is the exclusive mechanism for subprocess detection in production. **Single carve-out (R-ISO.1):** `NEXTEST` / `NEXTEST_RUN_ID` may be read for exactly one purpose — forcing test isolation of endpoint rendezvous (private sockets instead of the per-user ones), via `ahma_common::test_isolation` only. This influence is fail-closed by construction: the variable can only *restrict* the process to private endpoints; it can never widen filesystem/network access, restart shared services, or weaken a sandbox decision. (Production already reads `AHMA_TEST_ISOLATION` to the same effect, so this adds no new attacker capability.)
- **R-CFG9.3**: Test helper code inside `#[cfg(test)]` blocks or `test_utils` modules **may** read `AHMA_TEST_BINARY`, `CARGO_TARGET_DIR`, `NEXTEST`, and `CARGO_LLVM_COV` to locate test fixtures and adjust timeouts. These reads are acceptable because they are gated behind compile-time test flags and do not run in production binaries.
- **R-CFG9.4**: The `AHMA_HUB_SOCK` variable is a test-isolation helper set by `init_test_hub_isolation()`. It **must** only be read inside `#[cfg(test)]`-gated code paths or in functions that are explicitly documented as test-only. It is INTERNAL plumbing (not user-facing) and **must** be listed in `docs/environment-variables.md` as `INTERNAL/TEST`.
- **R-CFG9.5**: **Environment variable minimization.** Configuration is declared on the command line or in explicit structures (`AppConfig`) and passed down by constructor argument, never queried from the environment at the point of use (R-CFG4.1).

---


## 4. Security - Kernel-Enforced Sandboxing

The sandbox scope defines the root directory boundary. AI has **full read/write access** within it. What holds *outside* it differs by platform and **must not** be stated as one guarantee:

| Platform | Writes outside scope | Reads outside scope | Mechanism | Gap |
|---|---|---|---|---|
| Linux | denied | denied (R6.1.6) | Landlock, applied per spawn (R6.1.4) | trust-handoff deny tier is detected and reported by default; kernel-held for existing paths under opt-in `linux_deny_tier = "namespace"` where user namespaces are allowed (R6.1.7, R-HANDOFF.4) |
| macOS | denied | **allowed**, except a credential denylist (R6.2.3) | Seatbelt (R6.2) | reads not kernel-scoped (R6.2.2) |
| Windows | **allowed** | **allowed** | Job Object: process lifetime only (R6.3.2) | no OS filesystem boundary (R6.3.3, R6.3.9; open: §11) |

Every R5.4 scope surface **must** state its platform's row (R-PERM.5.1). Beyond the scope, reads are limited to what each backend can express: platform-invariant system paths, the toolchain directories shipped profiles grant (R-PERM.5), and explicitly granted feature scopes (`--livelog`).

Confining writes is necessary but not sufficient: a legitimate write *inside* the scope can later be executed by a trusted component that was never sandboxed — see **R-HANDOFF**.

### R5: Sandbox Scope

**Design principles (govern all of R5):** scope is never inferred from spoofable signals; the complete scope is always visible with its provenance; the user is prompted *only* on a genuine security downgrade (never on routine establishment or narrowing); and when the user cannot be asked, ahma fails to a clear, shown default rather than silently widening or running unsandboxed. "No surprises" is the controlling invariant.

#### Scope ownership and lifetime

- **R5.1**: **Per-enforcing-process ownership, lock-once**: A sandbox scope is owned by the **server process that enforces it**, committed once for that process's life and never mutated afterwards (the lock-once invariant): no path through the client, a tool argument or a model can re-lock, replace or widen the committed *workspace* scope. The one addition allowed is a **human-approved** grant (R5.4.5) — a named external directory beside the workspace scope, applied live and, at a persistent tier, also written to settings (R-PERM.2, R-PERM.4.1) — and every such addition is audited and announced (R5.4, R5.4.6). The enforcing process depends on the transport:
  - **Direct stdio** (`ahma serve stdio --server-child`, test harnesses, CLI mode): the server process; its one scope gates every request it serves.
  - **HTTP/Unix bridge**: a **dedicated subprocess** per session, spawned by the per-user hub (R-HUB.4), which owns and commits its own scope. Sessions never share a mutable scope object, and two clients in different workspaces get two independently locked sandboxes (R10). An operator's explicit `--sandbox-scope` is passed to and locked by every session subprocess (R5.2.2). The **hub** never carries a scope (R-HUB.9).
- **R5.1.1**: **Single commit point**: Every scope commit — from `roots/list`, an explicit flag, or the container root — **must** go through one atomic compare-and-swap on the instance scope state machine; there is no second path that can set or widen scope after lock. On **both** transports: the HTTP bridge swallows a post-lock `roots/list_changed` (R10.5), and the direct-stdio path (`configure_sandbox_from_roots`) latches the commit once and treats any later `roots/list` / `roots/list_changed` as a tolerated no-op — it does **not** re-request `roots/list` or re-derive scope.
- **R5.1.2**: **Sandbox configuration never blocks the session's message loop.** Configuring the scope needs a server→client `roots/list` round-trip, and MCP notification handlers run on the loop that dispatches requests, so awaiting it inside `on_initialized` / `on_roots_list_changed` stalls every request pipelined behind it — a slow `roots/list` answer would leave `tools/list` undispatched past the bridge's request timeout. It **must** therefore run off the loop, one at a time (a burst of `roots/list_changed` **must not** start concurrent queries).
- **R5.1.2.1**: Running configuration off the loop **must not** weaken the scope invariant. Every `tools/call` **must** wait (bounded) for an in-flight configuration to settle before executing; read-only protocol traffic (`tools/list`) **must not** wait. The provisional pre-`roots/list` scope is a **subset** of the committed one, so a call that ran early would be denied work about to become legal. On expiry the call proceeds against the scope committed so far — narrower, never wider.
- **R5.1.2.2**: The R5.1.2.1 gate **must** be applied once, at `tools/call` dispatch, and cover **every** tool that resolves a workspace path — including the built-in file tools (`write_file`, `replace_in_file`, `read_file`, `list_dir`, `file_search`, `grep_search`) — never per handler. Exempt are the session's own control surface (`status`, `await`, `cancel`, `restart`, `todo_write`) and `sandbox_grant`, which is itself how a scope gets widened.

#### Scope source (no spoofable inference)

- **R5.2**: **Scope source precedence**: The locked scope **must** be derived from exactly one of the following, in order; the chosen source **must** be recorded for display (R5.4):
  1. **Explicit** `--sandbox-scope` / `--working-dir` (CLI, user settings file, or task vault) — locked immediately; `roots/list` is **not** requested (R5.2.2).
  2. **Client `roots/list`** — the workspace roots reported by the MCP client. An **empty** roots array is **not** a usable answer (R5.2.7); it falls through to the next source.
  3. **Container root, auto-narrowed** — the user-configured container directory, with the writable set narrowed to the one project subtree actually in use (R5.2.3, R5.2.6).

  There is no fourth source; a human widens a committed scope only through a grant (R5.4.5). When none yields a scope the server **must** fail loudly with remediation (R5.2.3) — it **must not** invent one.
- **R5.2.1**: **No marker-based inference**: The server **must not** infer or accept a sandbox scope from project-marker files (`.git`, `Cargo.toml`, `package.json`, etc.) or any other spoofable, ambient signal in the current working directory. The launch CWD is **not** trusted as a scope on its own; it becomes the scope only by being reported through `roots/list` (R5.2 step 2) or named explicitly (step 1).
  - **R5.2.1.1**: **The TUI's launch directory is an explicit human choice, not an inference.** `ahma tui [PATH]` passes `PATH` — defaulting to the directory the human launched it from — as `--sandbox-scope`, an R5.2 step-1 explicit scope: a human typing `ahma tui` in a shell has *chosen* that directory, unlike the MCP server's CWD, which whoever wrote the client config sets. The TUI **must** canonicalize the candidate and pre-flight it through the server's hard rejections (exists — never created by a launcher — and not `$HOME`/an ancestor/a filesystem root, R5.2.4), so a bad launch directory fails at launch with the reason.
- **R5.2.2**: **Explicit scope is locked and never widened**: When the scope is explicit (R5.2 step 1), the server **must not** request or apply `roots/list` and **must not** widen the scope by any means, so a compromised or buggy client cannot widen an operator-chosen scope and roots-less clients get a stable one.
- **R5.2.3**: **Container root — user-owned, never invented**: When the client supplies no usable roots and no explicit scope is configured, the server **must** derive its scope from the **container root**: one directory, configured as `[sandbox] container_root` in `~/.ahma/settings.toml`, that contains the user's projects (e.g. `~/github`). It is surfaced with `source: container` (R5.4) and always auto-narrowed (R5.2.6).
  - The container root is **user-owned configuration only** and **must not** be settable from a client-owned MCP config file (`mcp_config.json`/`mcp.json`, written by `ahma setup` and editable by whoever configures the client). A CLI `--sandbox-scope` remains an *explicit* scope (R5.2 step 1), not a container, and is not auto-narrowed.
  - With no container root configured, the server **must** fail loudly and actionably: no scope is locked, and `tools/call` is refused with the paths and the exact remediation (configure `[sandbox] container_root`, pass `--sandbox-scope`, or answer the elicitation prompt), per R5.4 and R5.4.7. **There is no implicit fallback directory**: a scratch directory the user never chose is a silent redirect, not a boundary.
  - Under the per-user hub (and `serve http|unix`) only the worker knows the container root; the bridge carries no scope (R-HUB.9). An empty `roots/list` answer therefore leaves the session waiting for the worker's own `sandbox/configured` (or `failed`) when a container root is configured, and fails it at once only when there is none.
  - The server **must not** lock to the launch CWD, the system temp directory, the home directory, an ancestor of the home directory, or a filesystem root (R5.2.4).
- **R5.2.4**: **Hard rejections**: The system temp directory, the home directory, **any strict ancestor of the home directory** (`/Users`, `/home`, `/Volumes`, `C:\Users`), and any filesystem root (`/`, `C:\`, UNC root) **must never** be a locked scope, even after symlink resolution (R5.7), for **every** scope source including an explicit `--sandbox-scope`. Any escape hatch **must** live in user-owned `~/.ahma/settings.toml` as an explicit list of paths — never a boolean, CLI flag or environment variable, which a client config can carry.
  - Terminal hooks are a scope source too: a hooked command's working directory becomes its writable scope only when it is none of these. A harness started in the home directory or at a root gets the temp directory as its only writable scope, and its scope disclosure (R5.4.10) says so and to open a project folder.
- **R5.2.5**: **Temp dir is in scope by default, auxiliary only, and one setting closes it**: The system temp directory is the scratch space compilers, package managers and scripts expect, and the kernel sandbox already lets commands write it (R6). So that ahma's own path validation and file tools (`working_directory`, `format: path` arguments, R26) follow commands there, every commit **must** add, as auxiliary scopes after the primary while `[sandbox] tmp_access` is on (the default), every temp directory the kernel lets commands write (`sandbox::temp_write_roots`: `/tmp` on Linux, `/private/tmp` and `/private/var/folders` on macOS) and the canonical platform temp directory (`$TMPDIR`) where no such root holds it, so the scope announced (R5.4) already holds them. One list (`sandbox::temp_scope_roots`) serves the kernel rules, the commit and the native-edit guard, because a path a command may write that ahma's own tools ask about is a question with no security value: Claude Code's scratchpad in `/private/tmp/claude-<uid>/` was asked about on every use while `$TMPDIR` was `/private/var/folders/…`. None is ever the sole or primary scope (R5.2.4): with no workspace yet it waits, and one the hard denylist refuses for this workspace (a parent of a workspace that lies inside it, which would widen the scope above the workspace, R-PERM.4.3) stays out, while the others still join. Nothing is asked (R5.3): a server used to ask once per session, which put a question in front of the most ordinary scratch space while the kernel already allowed it. A one-shot `ahma tool run` or hooked command, whose scope may never be committed, seeds them at startup under the same rule (`sandbox::auxiliary_temp_scopes`).
  - **The expert opt-out is `[sandbox] disable_temp = true` (`--disable-temp-files`).** It **must** close temp at every layer: the kernel temp rule, ahma's scope (it overrides `tmp_access` and `--tmp`), and the native-edit guard (R5.5.6). The setup view lists temp as a switch that is on by default, "temporary files", whose take-back writes `disable_temp = true` (R-SETUP.4.1). `tmp_access = false` is the narrower choice: commands keep the kernel temp rule, ahma's own tools refuse temp paths. `--tmp` is still accepted so existing configurations keep working; it turns `tmp_access` on.
- **R5.2.6**: **Auto-narrowing within the container — narrowing only, never widening**: A container root (R5.2.3) **must not** be the writable scope in its entirety. The writable set **must** narrow to the single immediate child of the container that the session's first path-resolving tool call touches; the rest of the container is committed **read-only**. A container like `~/github` spans every repository the user owns, so without narrowing an injected prompt could plant a `.git/hooks/post-checkout` in an unrelated project.
  - The narrowing signal comes from tool-call input and is **attacker-influenceable**, and is safe only *because it can only narrow* within a container the user already authorized; R5.1.1 still rejects any widening. This is the only sanctioned use of a derived path in scope selection and does **not** relax R5.2.1.
  - The container is committed at the handshake as normal; narrowing is a later, one-shot tightening of that committed scope, not a deferred commit (R5.1.2's gate refuses `tools/call` until a scope is committed). Before narrowing the writable scope is exactly what the user authorized; after it, strictly less.
  - Narrowing **must** be one-shot under concurrency: two tool calls arriving together **must not** both narrow, or the second would re-point the writable scope from tool input. A session that needs a second project **must** obtain it through R5.4.5 (a human-confirmed grant), never by re-narrowing.
  - **Narrowing bounds the container, not the machine.** It does nothing for paths shared across every project by construction — above all the toolchain caches shipped profiles grant `rw` (R-HANDOFF.8).
- **R5.2.7**: **Empty roots is not usable roots**: A client that advertises `roots` and answers `roots/list` with an **empty** array has reported no workspace. The server **must** treat this as "no usable roots" and fall through to the next source (R5.2 step 3, the container root) — never treat it as a scope, never stall waiting for a better one. Disclosure (R5.4) **must** distinguish it from a client that does not support `roots` at all, because the remediation differs.
- **R5.2.8**: **A substituted working directory is a scope decision**: When a tool call omits its working directory and the server supplies one from the locked scope, the tool result **must** disclose the substitution, so the model can tell that ahma, not the caller, chose the directory — otherwise errors like `fatal: not a git repository` read as the user's own.
  - When the scope's source is one the **user did not choose** — a container root (R5.2.3) before narrowing, or any future non-explicit default — the call **must** fail with an actionable error naming the missing parameter, the scope, its provenance and the remediation. Under R5.2.6 the working directory is also the signal that selects the subtree to narrow to.
  - This binds **every** surface that resolves a working directory — the `run_terminal_command` handler and the MTDF-configured tool path alike.

#### Downgrade prompts (ask only when it matters)

Status: of the downgrades below, widening beyond the established scope happens only through human-approved grants (R5.4.5), and a hook about to run unsandboxed is asked (R5.5.3). Client roots broader than an established scope have no live instance, because explicit scopes never request roots (R5.2.2) and a post-commit `roots/list_changed` is a no-op (R5.1.1). Every question is raised through the permission ladder (`PermissionBroker` and `GrantCoordinator`, R-PERM.3), never a second coordinator; scopes are per session (R5.1), so a decision is shared between sessions only as R-PERM.3.8 allows (one answer settles every waiting copy of the same question in the same workspace), and never held pending for a later one.

- **R5.3**: **Prompt only on a genuine downgrade**: The server **must** prompt **only** when an action would reduce the security posture: widening the writable set beyond the established scope, accepting client roots broader than an established scope, or a terminal hook about to run unsandboxed (R5.5.3). The system temp directory is not one: it is in scope by default (R5.2.5). Disabling kernel enforcement is never prompted: it is CLI-flag-only (`--no-sandbox`, R-CFG2.3), so it is visible at the invocation site. First-time scope **establishment** and any **narrowing** are applied and shown (R5.4), never prompted. Routine operation **must not** generate confirmation prompts ("no security theater").
- **R5.3.1**: **Elicitation channel**: Downgrade prompts are delivered via MCP `elicitation/create` to every attached session whose client advertised `elicitation` at `initialize`. The prompt **must** show the literal paths affected (never a vague "Allow workspace?"). The default-focused choice **must** be the narrowest/safest option; a *widening* choice **must** require an explicit, non-default selection (Enter alone **must not** widen).
  - **Elicitation is an optional upgrade, never a dependency.** Every flow that uses it **must** work without it; no scope decision may be reachable *only* through elicitation.
  - **The server's wait stays under the client's patience.** Clients cancel a server-initiated request at an undisclosed deadline (≈60 s measured), so the elicitation wait **must** be bounded by the per-client elicitation budget (`McpClientType::elicitation_budget`), strictly below that client's measured cancel deadline. It is a separate value from the uniform request budget (R2.6.5): a human reading a path and choosing needs far longer than a `tools/call` is allowed. The bound binds **every** elicitation the server raises, including R-PERM.3 grant prompts.
  - **A client-side `cancel` is not a user's answer.** MCP `cancel` means "dismissed without an explicit choice", and a client timeout produces it with no human involved. The server **must not** record `cancel` as a denial, **must not** suppress a later prompt for the same path on its strength (the ask-once rule of R5.4.7 binds *decided* outcomes), and **must** fall through to the out-of-band path (R5.3.2) with remediation the agent can relay.
- **R5.3.2**: **Cannot-ask fallback**: When no attached client can be asked (none advertises `elicitation`, or the prompt was cancelled undecided) and no explicit scope is configured, the server **must not** silently widen, invent a scope, or run unsandboxed. It falls through to the container root (R5.2.3) if configured, and otherwise refuses tool calls with remediation naming the out-of-band paths — the TUI grant modal, or `ahma sandbox grant <PATH>` — the only ways to establish a broader scope.
- **R5.3.3**: **One question, many surfaces**: A question shown on more than one live surface (the client's prompt and the TUI) is one decision under one `decision_id`, owned by the server, not any client. The first answer wins; the server **must** dismiss the question on the other surfaces (`notifications/cancelled` for that `decision_id`). When the session that raised an open question terminates, the server **must** resolve it as cancelled-not-decided and dismiss it everywhere. Surfaces are asked one at a time (R-PERM.3), so two answers never race.
- **R5.3.4**: Retired: answers never race, because surfaces are asked one at a time (R5.3.3).
- **R5.3.5**: **Decision freshness**: A `decision_id` **must** bind to the session generation that created it. An answer arriving after the handshake deadline (R10) or after the session was recycled **must** be rejected, never applied to a new session.
- **R5.3.6**: Retired: a scope belongs to one session (R5.1), so a TUI answer with no session to apply it to is not held for a later one; a human widens the next session's scope with a grant (R5.4.5).

#### Visibility (nothing silent)

- **R5.4**: **Scope is always visible with provenance**: The complete locked scope — every writable root, every read-only root, whether the temp directory is in it, and whether kernel enforcement is on — with its **`source:`** (`explicit` | `roots/list` | `container`) **must** be rendered through one canonical representation and surfaced at:
  - (a) the startup banner and the `status` MCP tool, whose `SANDBOX` section also names the enforcing sandbox (R7) and every persistent grant in force with its provenance and workspace — the one surface the agent, and a human reading its transcript, reach without a TUI;
  - (b) the persistent TUI scope panel, which **must** also list every session attached to the hub with the sandbox it reported. An instance **must** report its writable roots, read-only roots, grants in force and enforcement token to the hub at registration and again at every commit, narrowing and applied grant;
  - (c) the `notifications/sandbox/configured` payload (R5.6); and (d) the body of every scope-related error (e.g. the 409 returned before lock).

  The execution audit log (R-HANDOFF.10) **must** carry the session id, client and scopes on every `tool_call`, and a terminal hook **must** record every decision it makes (`hook_decision`). No scope decision may be communicated only via an internal log line.

#### Subprocess propagation and defaults

- **R5.4.1**: **Scope propagation to subprocesses**: When the stdio MCP server spawns a background bridge or per-session subprocesses, it **must** forward only genuinely explicit `--sandbox-scope` values (never the provisional CWD or temp). The scratch flag (`--scratch`, forwarded under its deprecated alias `--sandbox`), `--tmp` and `--disable-temp-files` are forwarded as booleans so each subprocess derives the scratch and temp auxiliary scopes itself (`build_stdio_server_args`).
- **R5.4.2**: **Default install carries no scope and no downgrade**: The MCP server configuration `ahma setup` installs for Cursor, VSCode, Claude, Antigravity, Codex and LM Studio **must not** include `--tmp` (temp is in scope by default, and whether it stays there is the user's setting, R5.2.5) and **must not** inject a scope the user did not choose — no `--sandbox-scope`, and no directory pre-created by setup. These files are **client-owned** (R5.2.3). A client that reports no usable roots reaches its scope through elicitation (R5.3.1) or the container root (R5.2.3).
  - Generated configs **must not** carry `--sandbox`: it is a deprecated alias for `--scratch` (an auxiliary scratch directory) and never toggled the kernel sandbox, so it advertises a protection it does not provide.
  - **Antigravity supports `roots/list`**, verified on the wire: it declares `roots: {listChanged: true}` and `elicitation: {form: {}, url: {}}` at `initialize` (protocol `2025-11-25`, `clientInfo.name = "antigravity-client"`) and answers `roots/list` with `{"roots": []}` — roots-**empty** (R5.2.7), not roots-less. Client capability claims in this document **must** cite wire evidence.
  - **Antigravity's grant matching is token-based word-prefix matching, so a rewriting hook must self-register clean token-prefix patterns.** The shipped `agy` binary (`cortex/utils/commandutils.MatchesConfig`, `cortex/shared.coversCommand`) splits a command into words and matches tokens in sequence: plain tokens byte-for-byte, `regex:`-prefixed tokens via Go `regexp`. A grant like `command(/path/to/ahma hooks run-shell)` therefore covers every command beginning with those words, including all trailing flags of the wrapped form (`--wrapped-by ahma-hooks-wrapper-v1 --cwd <cwd> [--session-id <id>] --command <cmd>`). Bare regex syntax without `regex:` (trailing `.*`, character classes, `\.`) and single quotes inside `command(...)` match literally and **must not** be used. The hook registers these patterns in `permissionOverrides` and as user grants in `~/.gemini/antigravity-cli/settings.json` (`permissions.allow`) and `~/.gemini/config/config.json`.
- **R5.4.3**: **Write Protection**: The system **must** block any attempt to write outside the locked scope, including via command arguments (e.g. `touch /outside/file`).

#### Persistent scope grants (external tool directories)

- **R5.4.4**: **User-granted persistent scopes survive `roots/list`**: Directories in `[sandbox] persistent_scopes` (`~/.ahma/settings.toml`) are external locations a trusted tool needs outside the workspace (a build cache, a shared toolchain). Each entry carries an `access` (`rw` default, or `ro`), the `workspace` it was granted for (R5.4.11), and optional `granted_by` / `granted_at` / `note` provenance. Every persistent scope that applies to the session **must** be folded into the initial scope set before first enforcement and re-appended on each `roots/list` update — `rw` into the writable set, `ro` into the read-only set — and the set of applicable grants is re-decided at every commit against the scopes being committed.
- **R5.4.5**: **Grants are authored only by the unsandboxed control plane, never by a sandboxed command — and never on the model's word**:
  - **One write path.** `persistent_scopes` lives in `~/.ahma` (R5.4.8), so no sandboxed command — a `run_terminal_command` child, a build script — can author a grant. Grants are written only through `ahma_common::scope_grant::persist_grant`, shared by the CLI (`ahma sandbox grant`), an approved elicitation answer relayed by the permission broker, and the TUI modal; it applies the hard denylist and appends the audit record itself, so no surface can skip either.
  - **`sandbox_grant` requests; it never writes.** Without `confirm: true` it only previews (the absolute settings-file path and the exact line). With `confirm: true` it raises the question through the R-PERM.3 ladder and returns the answer the broker recorded — approved and for how long (`once`, `session`, `always`), declined, still waiting at the TUI, or nobody could be asked — never a guess read back from the settings file, which cannot see `once`/`session` answers or which workspace a record belongs to. It **must never** persist on `confirm: true` alone, for **any** client type: a client that cannot show a prompt cannot approve, and is not assumed to have asked a human first.
  - **Hard denylist.** Refused outright, even when a human approves: the filesystem root; the exact `$HOME`; any parent of a live workspace scope (except the enclosing git repository root or main-worktree repository of an active scope, which is the project itself); credential directories and everything inside them (`~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.kube`, `~/.docker`, `~/.config/gh|gcloud`; matched by path prefix after resolving the deepest existing ancestor, so a key file is refused like its directory and a not-yet-existing path cannot slip past through a symlinked parent); `~/.ahma` and everything in it; and OS system directories. It binds records already in the file too: a denylisted record is skipped when the sandbox loads its grants, with a warning naming the revoke command. No model-supplied input can override it. A worktree's main repository is the one its `.git` pointer names only in the shape git writes, `<main>/.git/worktrees/<name>` (`scope_grant::resolve_worktree_main_repo`, the one resolver every surface uses): the pointer lies in the workspace, where anything can write it, and an unchecked copy took the folder three levels above any pointer target as the main repository, so a crafted pointer could make an unrelated ancestor pass for the project's own root.
  - The AI may *propose* a scope and form the exact line; only the human *approves* it.
- **R5.4.6**: **Grants are inspectable and reversible by name**: `ahma sandbox list` **must** show every persistent scope with its access level and provenance and name the absolute settings file that holds them — the file the user reviews and edits by hand or through `ahma sandbox revoke`. `ahma sandbox grant`/`revoke` and the `sandbox_grant` tool **must** confirm the change and name that same file. When each kind of grant takes effect is R-PERM.4.1.
- **R5.4.7**: **Auto-detection raises the grant question, never the grant**: when a sandboxed command is blocked by an out-of-scope path — rejected up front by path validation (path known exactly) or surfaced by a stderr denial signature (a heuristic *candidate* path) — the server **must** surface the denial as a structured `sandbox_denial` payload on the tool error (path, access, current scopes, remediation) and/or a "grant access to X?" prompt. Remediation flows only through R5.4.5, so detection itself **must not** widen the live session. The same `(path, access)` **must** be asked at most once per session (a denied or already-granted path **must not** re-prompt), and a stderr-extracted path **must** be canonicalized and shown literally, so a forged denial line can at worst raise a human-gated prompt.
- **R5.4.8**: **`~/.ahma` is out of scope for read *and* write** (canonical statement; other requirements point here): `~/.ahma` holds ahma's control-plane state — settings, persistent grants (R5.4.4), task vault, credentials — and is **never** part of any workspace scope: kernel-unwritable and kernel-unreadable from inside the sandbox, and on the hard denylist (R5.4.5), so a sandboxed tool can neither author grants nor read ahma's secrets.
  - Consequence: whenever ahma itself runs inside its own sandbox (its test suite, a nested or re-entrant ahma, an ahma spawned by another ahma), reading `~/.ahma/settings.toml` fails with `PermissionDenied`. The loader **must** treat that, like `NotFound`, as "no user settings" — falling back to the compiled-in defaults (sandbox on) with a `warn` — and **must not** abort. R-CFG6.1 owns the parsing rules: a readable file that fails to parse still aborts.
- **R5.4.11**: **A grant is bound to the workspace it was made for**: a persistent scope **must** record the `workspace` (project root) of the session whose human approved it, and the sandbox **must** apply it only to a session whose committed scope lies inside that workspace, contains it, or is enclosed by it as a git worktree (`scope_grant::grant_applies`), so a broad grant approved for one project cannot widen another project's agent.
- **R5.4.11.1**: **Sibling checkouts share a grant through the folder holding them.** A binding applies to every session inside it (R5.4.11), so when the human approves, in the harness dialog, a directory already granted for another workspace, the grant **must** be rebound to the folder holding both workspaces (`scope_grant::binding_for`) and the narrower bindings dropped — but only when the granted path is a directory outside both workspaces (a cache or a toolchain a tool keeps beside the checkouts, never a single file), and that folder is at least two levels deep, not home or above, and not a volume root; otherwise the new workspace gets its own binding. The dialog **must** name the shared binding before the yes ("every workspace under <folder>"), never "this workspace" (R7). Field case: `/bin/ps`, approved in a second clone, was rebound to the folder holding every repository on the drive while the dialog said "this workspace". Field case: four clones of one repository side by side, where a grant in one did not apply in the others. The rule is path-based on purpose: nothing a repository contains (its remote URL, its history) can make a directory inherit another's grants.
  - The broker and the TUI modal stamp the session's committed primary scope; `ahma sandbox grant` defaults to the git repository enclosing the current directory (`--workspace <DIR>` names another; `--global` is the explicit opt-out).
  - A record with no `workspace` is a legacy global grant: it still applies everywhere, and `ahma sandbox list`, `ahma permissions list` and `ahma doctor` **must** say so and how to narrow it.

#### Terminal hooks (one-time consent, never silent)

- **R5.4.10**: **A hooked session is told its scope once, where it can read it**: the first rewritten command of a hook session (keyed by the harness's `session_id`) **must** carry a scope disclosure — ahma's kernel sandbox is enforcing, the writable directories, the platform's read limit (R6.2.2 on macOS), that only a human can widen it, and how this harness reaches that human (where the hook contract has `ask`, as in Claude Code: run the refused command once more, unchanged and without a pipe that hides its failure, R-PERM.10; `ahma explain blocked` first) — and again whenever the scope set changes; every other command stays silent. The disclosure **must** use the fields the harness renders (Claude Code: `hookSpecificOutput.additionalContext` for the model and top-level `systemMessage` for the user; Cursor: `agent_message`/`user_message`); a field the harness ignores (`hookSpecificOutput.agentMessage`) is silence.
- **R5.5.3**: **Hook fall-open requires one-time, session-scoped consent**: A terminal hook that can sandbox the command runs normally. When the hook binary **executes** but cannot sandbox (stale/incapable, or the kernel sandbox is unavailable), it **must not** silently run the command unsandboxed:
  - The **first** such invocation in a session **fails closed**: it returns `deny` to the IDE with the reason, `ahma hooks doctor` / repair guidance, and how to approve unsandboxed mode. `ahma hooks doctor`, `ahma hooks approve-unsandboxed` and `ahma hooks revoke` manage this state.
  - **Residual (binary cannot execute at all)**: if the hook binary is missing or crashes/times out before deciding, the IDE-level `failClosed` setting governs. The default install keeps `failClosed: false` as a deliberate anti-wedge valve, because consent itself needs the binary to run; this failure is loud (the IDE surfaces it) and repaired with `ahma hooks doctor` / reinstall.
  - Consent is collected **out-of-band** (an `elicitation/create` to an attached client/TUI, or `ahma hooks approve-unsandboxed`) — never mid-command — and, being maximal widening, **must** be an explicit, deliberate action, never an Enter-default.
  - Consent is scoped to **workspace + session generation**, **must not** persist across restarts, and lapses after eight hours. Its marker lives in ahma's owner-only runtime directory — never the shared temp directory, where another user could pre-create it or a sandboxed command write it; with no runtime directory, consent cannot be recorded and fall-open stays closed.
  - While consent is active, every surface (R5.4) **must** show a prominent banner that hooks are running unsandboxed and how many commands have done so.
- **R5.5.4**: **Hook default-enablement is gated on the permission ladder, per client**: `ahma setup` **must not** install hooks for a client until it passes the gate of **R-PERM.6**, and **must** state the reason rather than omit them unexplained.
- **R5.5.5**: **An explicit hook allow is a scoped grant, not a default response**: where a `PreToolUse` contract distinguishes an explicit allow (bypasses the client's own permission system for that call) from an undecided response (the client's normal permission flow still runs), a hook **must** emit the explicit allow **only** when ahma substitutes its own sandbox for the call (a rewrite into `ahma hooks run-shell`).
  - Every other outcome — hooks inactive, the command already wrapped, or the R5.5.3 fail-open with no sandbox — **must** leave the decision unset: ahma is not the control for that call, and force-approving it would disable the client's permission system on ahma's behalf.
  - Claude Code's `hookSpecificOutput.permissionDecision` has an undecided outcome (`ahma_mcp/src/hooks/mod.rs::build_structured_hook_output`). Whether Cursor's `permission` and Antigravity's `decision` fields have one is unverified, so their builders are not yet held to this rule (open: §11).
- **R5.5.6**: **Native file edits are confined to the same scope as hooked shell commands**: a harness's own file-edit tools (Claude Code `Edit`/`Write`/`MultiEdit`/`NotebookEdit`, Codex `apply_patch`, Copilot `edit`/`create`, Cursor `Write`, Antigravity `write_to_file`) never pass through the shell sandbox, so `ahma hooks install` **must** install the pre-edit guard (`ahma hooks edit-guard`) by default with every shell hook (`--no-edit-guard` declines it; `ahma hooks status` shows `installed+guard` vs `installed`). The guard **must** admit exactly what a hooked shell command may write: a persistent `rw` grant widens a native edit only where it applies to the edit's scope (R5.4.11, `edit_guard::allowed_edit_scopes`), never because it exists. Found in review: a grant bound to one repository admitted a `Write` from a session in another, where the same path written by `touch` was refused.
  - The guard **must** refuse an edit whose target, canonicalised as far as it exists, lies outside the hook's scope for the session's directory (the enclosing repository per R5.2.1, plus persistent `rw` grants and the temp directory unless `disable_temp` closed it, R5.2.5 — exactly what a hooked shell command may write), with a reason naming the path, the scope and the human-only remediation (`ahma sandbox grant <dir>`). The R2.7.8 write-queue refusal is checked after the scope.
  - The guard is active under the same switch as the shell hook (`AHMA_HOOKS`, auto-detection).
- **R5.5.7**: **A harness's own working set needs no grant**: directories a harness keeps for its own bookkeeping that hold no project data — Claude Code's plan-mode documents (`~/.claude/plans`) and per-session scratchpad (`/tmp/claude-<uid>/`) — **must**, when they exist, be writable by that harness's native edit tools and hooked shell commands without a grant, and **must** appear in the hook scope disclosure (R5.4.10). `disable_temp` (R5.2.5) does not remove them: they are the harness's own working set, not the machine's shared temp space, even where they lie under `/tmp`.

#### Lifecycle notifications and path canonicalization

- **R5.6**: **Lifecycle Notifications**: The system **must** emit JSON-RPC notifications for sandbox lifecycle events:
  - `notifications/sandbox/configured`: sandbox initialized from roots (payload `{"scope": {...}}`, the canonical R5.4 summary: `enforced`, `write`, `read`, `tmp`, `source`, `active`, `active_disclosure`, plus `host` when a host sandbox is involved and `reads_unrestricted`/`platform_note` where reads are not kernel-scoped).
  - `notifications/sandbox/failed`: initialization failed (payload `{"error": "message"}`).
  - `notifications/sandbox/terminated`: the session ended (payload `{"reason": "reason"}`).
  - The payload shapes are defined once, as typed structs in `ahma_common::mcp_methods` (`SandboxLifecycleParams`, `SandboxScopeSummary`, `SandboxTerminatedParams`); emitters and parsers **must** use them, and parsers **must** be lenient — a missing or malformed field takes its default — because the transition announced has already happened.
- **R5.6.1**: **Best-Effort Delivery over Pipes**: In HTTP bridge mode, lifecycle notifications are written as raw JSON-RPC to the subprocess's stdout for the bridge to intercept. Delivery is best-effort: a broken pipe (Unix `EPIPE`, Windows OS error 232) during teardown **must not** panic the process. All stdout notification writes **must** use `utils::stdio::emit_stdout_notification`, which logs a broken pipe at `debug` as non-fatal and logs other I/O errors at `warn` and returns them to the caller. Code **must not** use `println!` or `print!` for protocol data on stdout; they panic on write errors.
- **R5.6.2**: **Every request is answered**: a stdio request that parses as JSON but not as an MCP message (wrong `params` shape, for example) **must** be answered with a JSON-RPC error carrying its `id` (code `-32600`), and the transport **must** go on reading, so the client is never left waiting on that `id`. Notifications and responses are owed nothing and are skipped.
- **R5.7**: **Path Canonicalization**: All paths **must** be canonicalized with `dunce::canonicalize` before validation, so a symlink pointing outside the sandbox cannot bypass it. `dunce` is used instead of `std::fs::canonicalize` to avoid the Windows `\\?\` extended-length prefix.

### R6: Platform-Specific Enforcement

#### R6.1: Linux (Landlock)

- **R6.1.1**: Uses Landlock (kernel 5.13+) for kernel-level FS sandboxing.
- **R6.1.2**: If Landlock is unavailable and sandbox is not explicitly disabled, server **must** refuse to start with upgrade instructions.
- **R6.1.3**: If the user explicitly opts into compatibility mode with `--no-sandbox`, the server **must** start unsandboxed and warn that Ahma sandboxing is disabled until the kernel is upgraded. (`AHMA_DISABLE_SANDBOX` is retired and ignored, R-CFG7.1.)
- **R6.1.4**: **Spawn-time enforcement (per command)**: `landlock_restrict_self(2)` restricts only the calling thread and threads/processes created after it, so enforcement inside a running async runtime does **not** cover commands spawned from pre-existing worker threads. Every child created through `Sandbox::create_command` (including PTY execution) **must** have the Landlock ruleset — built from the sandbox's current scopes — applied in `pre_exec`, between `fork` and `exec`, where the child is single-threaded. Process-level enforcement at startup remains as defense-in-depth for the server itself, except under `linux_deny_tier = "namespace"` (R6.1.7): there the ruleset is still built and validated, but the server thread is not restricted, because a child inherits its forking thread's Landlock domain and could then not mount.
- **R6.1.5**: **Availability probing**: Landlock availability **must** be determined by calling `landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)` — never by kernel version or `/sys/kernel/security/lsm`, both of which report false positives in containers (seccomp-blocked syscall, unmounted securityfs, LSM compiled out).
- **R6.1.6**: **Reads are confined on Linux**: Landlock rules are file-descriptor-based allow-lists, so the read-only set is as explicit as the writable one: platform-invariant system directories are added read+execute by the backend (`sandbox/landlock.rs`, `add_landlock_system_rules`), toolchain directories arrive through shipped profiles (R-PERM.5), and anything not named is unreadable. This **must not** be generalized to the other backends (§4 table).
- **R6.1.7**: **Landlock cannot carve a deny hole inside an allowed subtree**: the ABI ahma targets grants access through `PathBeneath` rules, with no deny rule and no ordering, so a path *beneath* an allowed directory cannot be subtracted. Any rule of the form "the workspace is writable **except** these paths inside it" is unenforceable by the Linux kernel and **must** be implemented as an application-layer check and disclosed as such (R-HANDOFF.4). macOS SBPL is last-match-wins, so a later `deny` genuinely subtracts.
  - **Detection where the kernel cannot prevent.** Where the deny tier is not kernel-enforced (Linux; Windows, R6.3.9; any sandbox that is not enforcing), every command that may write **must** be bracketed by a bounded inventory of the deny-tier set (resolved as in R-HANDOFF.2: every `<git_dir>/hooks` and `<root>/.ahma`, excluding ahma's own log directory). Any created, modified, removed or newly executable entry **must** be reported as a `TRUST-HANDOFF WRITE` line leading the result after the identity line (R2.6.2), at `warn`, as an operation alert, and as a `handoff_write` audit event (R-HANDOFF.10). Piped, PTY and persistent-session commands alike carry the report in their result (`handoff_writes`, `handoff_alert`) and raise the alert before their end is published (`RunGuards::report_handoff_in`); only an ending that builds no result (a timeout, a cancellation, a failure to start) reports it to the log and the audit trail alone. It is detection only: nothing is reverted, and a target past the bound is disclosed as incomplete on every command. Owned by `sandbox::handoff_watch`. Detection stays on in every mode, because prevention covers only paths that exist at spawn and a child may fall back.
  - **Prevention, opt-in.** `[sandbox] linux_deny_tier = "namespace"` (default `"detect"`) runs each command in its own user and mount namespace, entered in `pre_exec` before Landlock, with every existing deny-tier path bind-mounted read-only (never `noexec`, so git still runs the hooks it is meant to). Availability is probed once per process (the full sequence plus an `EROFS` check on a scratch bind) and, when unavailable, disclosed once at `warn` and on every R-PERM.5.1 surface with the reason (unprivileged user namespaces denied, as on Ubuntu 23.10+ with AppArmor's `userns` restriction; Docker's seccomp profile; an inherited Landlock domain). A child that cannot enter the namespace runs without it and detection remains the control; a failure after `unshare` fails the spawn. Owned by `sandbox::deny_tier`. Prevention by default stays open (§11).
- **R6.1.8**: **Moves within writable areas work**: a rename or hard link that changes a file's directory **must** succeed when both directories are writable. Landlock ABI 1 refuses every such operation with `EXDEV` ("Invalid cross-device link"); `mv` hides it with a copy fallback, but any program calling `rename(2)` across directories failed. The ruleset therefore targets ABI 2 and grants its `Refer` right wherever it grants writes, and nowhere else. On kernels before 5.19 the right is dropped (best effort) and the old behaviour remains.

#### R6.2: macOS (Seatbelt)

- **R6.2.1**: Uses `sandbox-exec` with Seatbelt profiles (SBPL).
- **R6.2.2**: **On macOS the sandbox is a write boundary, not a read boundary**: the profile opens with `(deny default)` and confines **writes** to the locked scope, the necessary temp paths and the paths shipped profiles grant (R-PERM.5). **Reads are not confined**: the backend emits a bare `(allow file-read*)` (`sandbox/seatbelt.rs`, `get_macos_system_rules`), because on Apple Silicon and macOS 26+ the APFS firmlink / cryptex layout makes `bash` and `dyld` resolve paths to vnodes that match no `/usr`, `/System`, … subpath, so subpath read rules would deny the commands rather than confine them. This limitation **must** be disclosed per R-PERM.5.1 (`sandbox/profiles.rs::macos_read_disclosure`).
- **R6.2.3**: **On macOS a denylist, not the scope, is what keeps secrets unreadable**: each entry is emitted as `(deny file-read* (subpath …))` **after** the global allow and **before** the workspace-scope allows, so under last-match-wins an explicit scope grant still wins while the denied paths stay denied by default. The set is owned by `sandbox/credential_reads.rs` and **must not** be enumerated here — it is tuned so no common build / test / VCS tool breaks, is extensible via `[sandbox] deny_credential_reads`, and covers ahma's own control plane (R5.4.8), plaintext cloud and VCS credential stores, private key material, and container daemon sockets (R-HANDOFF.6). The login keychain has its own `[sandbox] allow_keychain` toggle (default on): it is encrypted at rest and `securityd` gates secret extraction regardless of file access, so denying it mostly breaks `gh` and `git-credential-osxkeychain`.
  - A denylist denies only what is named, so it is a **weaker** guarantee than a scope and **must** be described as one wherever it is surfaced.
  - Denying key *files* while keeping `SSH_AUTH_SOCK` in the child environment is deliberate (R-HANDOFF.5).
  - **One list.** Every path on the default read denylist is also on the hard grant denylist (R5.4.5, `scope_grant::CREDENTIAL_READ_DENIED`, which both read), so no grant can make it readable again; `~/.ssh` and `~/.config/gh` are never granted although their tools read parts of them.
  - **`~/.ssh` is denied whole**, emitted with the exec-config denies (after every scope and grant allow), and only the client files that hold no secret are let back in after it: the directory itself, `config`, `config.d/`, `known_hosts*`, `*.pub`, `allowed_signers` and the `agent/` socket directory. A private key is unreadable whatever it is named; denying only `id_*` left every other name readable.
  - **Linux** reads nothing in home by default, so the same ssh client files plus `~/.gitconfig` and `~/.config/git` are granted read-only (`credential_reads::client_config_read_paths`, files with `ReadFile` alone): git otherwise ran with no identity and no credential helper, and ssh without `known_hosts`.
- **R6.2.4**: **CRITICAL**: `/var` is symlink to `/private/var` on macOS; profiles **must** use real paths.
- **R6.2.5**: **Package Cache Write** (default on): `~/.cargo/registry/` and `~/.cargo/git/` (and cargo's root lock files) are writable so `cargo add` / `cargo update` work inside the sandbox without a `--sandbox-scope ~/.cargo` that would also grant cargo's binaries and credentials. The writable set is computed from `$CARGO_HOME` (or `~/.cargo`) and excludes `bin/`, `config.toml` and `credentials.toml`; the path list lives in the shipped `rust` profile (R-PERM.5). `--no-package-cache-write` / `[sandbox] package_cache_write = false` downgrades those `rw` rules to `rx`; it is the mitigation for the cross-project persistence channel this write opens (**R-HANDOFF.8**) and **must** be documented as such.
- **R6.2.6**: **Signals stay inside the command's own sandbox**: the Seatbelt profile **must** grant `(allow signal (target same-sandbox))`, not a blanket `(allow signal)`, so a sandboxed command can signal only the process tree it started under the same profile — not another session's build or any unrelated process of the same user. ahma **must** recognise the shell's `kill: (N) - Operation not permitted` and explain it as a boundary (the pid, that it belongs to another session, that a human must stop it). `[sandbox] signal_other_processes = true` is the explicit opt-out, and ahma **must** log a warning at startup when it is on.
- **R6.2.7**: **The GPU is a withheld capability, not a grantable path**: the Seatbelt profile **must not** grant `iokit-open` by default. `[sandbox] allow_gpu = true` is the explicit opt-in and **must** add only the Metal user-client classes Apple's own profiles allow (`AGX*`, `IOAccel*`/`IGAccel*`, the IOGPUFamily device client a paravirtualised GPU presents in a VM, and `IOSurface`), never a blanket `(allow iokit-open)`. As a capability it **must not** be offered at any grant prompt or by `sandbox_grant`; ahma **must** recognise the failure signatures (`failed to create command queue`, a nil Metal device, a Seatbelt `iokit-open` denial) and tell the agent it is a setting a human changes, with the exact key, and **must** disclose the withheld GPU on every R5.4 surface while it is off (R-PERM.5.1). The opt-in covers Metal compute, not only opening the device: a 256 MB buffer, a kernel compiled at runtime and a dispatch all succeed with it (a macOS CI probe holds this), so a GPU workload that fails inside the sandbox with `allow_gpu` off needs that one setting, nothing more. A failed Metal buffer allocation (ggml's `failed to allocate buffer`, a nil `MTLBuffer`) is the same capability; and a Metal failure while `allow_gpu` is on is reported as a suspected remaining denial, with the lines to quote, never as the tool's own failure. The note **must** give the one command a human runs, `ahma settings set sandbox.allow_gpu true`, and when it takes effect. A command that exits 0 while its output shows such a Metal failure ran its GPU work on the CPU or skipped it, and nothing else says so: that result **must** carry the GPU note too, worded for a run that finished, and **must not** carry any other denial note, because test suites print "Operation not permitted" while passing (field report, 2026-10-31: 0 of 29 GPU cells ran and the agent could not tell the human what to change).
- **R6.2.8**: **A sandboxed command can see processes**: the Seatbelt profile **must** grant `process-info*` so `pgrep`, `lsof` and ahma's own listing work; the process list is visible to every process of the user, so denying it protects nothing. `/bin/ps` is setuid root and **no** sandbox can execute a setuid binary, so ahma **must** ship `ahma ps` (pid, parent, start, whether the process is itself sandboxed, command line; read-only, never queued), and the hook, the skill and the denial text **must** say "use `ahma ps`" rather than leave `bash: /bin/ps: Operation not permitted` reading as a broken sandbox.
  - **R6.2.8.1**: **A refused setuid program is never a grant.** A shell's own exec-failure line (`bash: <p>: Operation not permitted`, `sh: line N: <p>: …`, zsh's `operation not permitted: <p>`) whose `<p>` is a setuid or setgid file (`setuid::refused_exec_program`) **must** be skipped by the denial scanner, and never lent as the path a later keyword-only line borrows, so no surface (MCP sync and async, the terminal hook, the grant channel) offers a grant or arms the R-PERM.10 dialog for it; `setuid_denial_note` says what to do instead. The same shell line for a redirect into an ordinary file stays the refused write it is: only the file's setuid/setgid bit tells the two apart. Field case: a hooked `ps` came back as "a write to `/bin/ps`", read+write was offered at risk NORMAL, and a yes saved it.
  - **R6.2.8.2**: **A path with spaces is read whole, and only on evidence.** The denial scanner takes an absolute path on into the words after it (`/Applications/Google Chrome.app`, `…/Application Support/…`) when the longer reading exists, or when it was quoted, its quote closes there and its folder exists; otherwise it keeps the first word, so an unquoted path never swallows the prose after it. Chrome's own `sandbox_extension_issue_file_to_process failed for <app>` is no refusal of ahma's and is skipped on every surface. Field case: Chrome's lines came back as refused writes to `/Applications/Google` and `~/Library/Application`, folders that do not exist; the first was offered at risk HIGH, approved, and saved.
  - **R6.2.8.3**: **A tool's own "not writable" is a refused write.** Tools that check before they write say so without an errno: AGP's "Unable to create debug keystore in <dir> because it is not writable", "cannot write <path>", "Permission to write <path> … denied". With an absolute path on the line these are refused writes like `Operation not permitted` (`denial_scan::says_not_writable`), on every surface, and they make the kernel records worth reading. A wrong match costs one trial grant, never a saved one (R-PERM.10.3).
- **R6.2.11**: **A command may open pseudo-terminals of its own, and no other**: the profile allows `pseudo-tty`, `/dev/ptmx`, and `/dev/ttys*` only together with the `com.apple.sandbox.pty` extension the kernel issues to the process that allocated that terminal (Apple's own form). Test runners and `script` need a terminal (the iOS test runner failed with `openpty: Operation not permitted`); another process's terminal, such as the user's own shell, stays unreachable.
- **R6.2.12**: **An atomic save works on every volume a command may write**: wherever the temp directories are writable, the profile **must** also allow `/Volumes/<name>/.TemporaryItems/folders.<uid>` for each non-boot volume that holds a writable root. Foundation saves atomically by writing into a temporary directory on the target's own volume and renaming it into place; on the boot volume that is `$TMPDIR`, elsewhere it is that volume's per-user temporary items. Without it every Cocoa tool (Xcode, `xcodebuild`, anything using an atomic `NSData` write) failed to save a file *inside* a workspace on an external disk, with "Operation not permitted" naming the in-scope target (field case: `<workspace>/build/DerivedData/info.plist`). The read-only lane gets none of it (R6.2.9).
- **R6.2.13**: **A refused Mach registration is unrunnable, and outranks every path in the run.** The profile allows Mach lookups but no `mach-register`, and Chromium-based programs (Chrome, Edge, Electron, Playwright's browsers) register a service at startup and die without it. A failed command whose kernel records show `mach-register`, or, when no record can be read, whose output shows `bootstrap_check_in <service>: Permission denied (1100)` (`sandbox::mach`), **must** be reported as unrunnable here (`SandboxError::Unfixable`, a `Blocked: <program> can't run inside ahma's sandbox` line naming the service) on every surface (MCP sync and async, the terminal hook). Paths refused in the same run are incidental: they are listed, never offered, never asked about, and never recorded for R-PERM.10. The text tells the agent that no grant fixes it, not to hand the human a script, and to run the same command again so the escape is asked (R-ESCAPE). Field case: headless Chrome died on `com.google.Chrome.MachPortRendezvousServer`; ahma offered a grant on a folder from a neighbouring line, the human approved it, nothing changed, and the agent then asked the human to run a full-privilege script by hand.
- **R6.2.14**: **Xcode can mount its Metal Toolchain, and an unmounted one is never called missing.** Since Xcode 26 the Metal Toolchain is a downloaded disk image that Xcode mounts on first use after each boot, at a mount point it creates under `~/Library/Developer/DVTDownloads/MetalToolchain/mounts`. The `apple` profile **must** make that directory writable, and only that one: the downloaded asset beside it stays read-only. When the toolchain still cannot be mounted, Xcode reports the *installed* toolchain as missing (`cannot execute tool 'metal' due to missing Metal Toolchain; use: xcodebuild -downloadComponent MetalToolchain`) and logs `Failed to remount the Metal Toolchain`. ahma **must** recognise either line (`sandbox::build_diagnostics`) and say that the toolchain is installed but not mounted, that no directory grant helps, that the agent must not run the suggested command itself (inside the sandbox it fails the same way), and that a human runs that same command, `xcodebuild -downloadComponent MetalToolchain`, once outside any sandbox: with the toolchain installed it downloads nothing and mounts it until the next reboot. Field case (2026-11-12): an iOS build stopped at its first `.metal` file and the agent reported iOS as unbuildable inside the sandbox; once the owner ran that command in a plain terminal, an ahma-sandboxed `xcodebuild` compiled the shader and ran the tests.
- **R6.2.15**: **No clipboard inside the sandbox**: the profile allows Mach lookups in general but **must** deny the pasteboard server (`com.apple.pasteboard.1` and its legacy name `com.apple.pboard`), after that allow so the deny wins, so `pbcopy`, `pbpaste` and `osascript`'s `the clipboard` fail in a sandboxed command. `ahma web` puts its pairing code on the clipboard (R-GUI.2); a command an agent runs that could read it could pair a tab and answer its own questions. There is no setting to turn it off.
- **R6.2.16**: **An XPC service bundled in a framework is unreachable from inside any sandbox.** A program can ship helper services inside its frameworks (`Foo.framework/XPCServices/`), which a process that loads the framework reaches by name. macOS does not make such a service available to a sandboxed caller, whatever the profile allows: measured on macOS 27, a probe that loads Xcode's `DVTKeychainService.framework` reaches `com.apple.dt.Xcode.KeychainService` unsandboxed and finds nothing under `sandbox-exec`, even with `(allow default)`. The service runs outside the caller's sandbox with its own rights, so no rule ahma could add would be narrow anyway. The kernel refuses and records nothing; the lookup fails as for a missing service (`lookup with error 3`; a sandbox refusal is error 159). A failed command whose output shows `connection to service named <service> was invalidated: Connection init failed at lookup with error 3` (`sandbox::bundled_xpc`) **must** be reported as unrunnable here (`SandboxError::Unfixable`, a `Blocked:` line naming the service) on every surface, ranked as R6.2.13 is: after a kernel record that names a grantable refusal, before the stderr path scan. The text tells the agent that no grant fixes it, not to hand the human a script, and to run the same command again so the escape is asked (R-ESCAPE). For a service ahma knows it says what still works inside: for Xcode's account service, a device build whose provisioning profile is installed and valid signs inside the sandbox and `xcrun devicectl` installs and launches it, so only the account step (`-allowProvisioningUpdates`, creating or renewing a profile, registering a device) needs the escape. Field case, 2026-12-17: `xcodebuild -allowProvisioningUpdates` for an iPhone failed on "missing Xcode-Username" with that lookup error, and ahma said nothing about why.
- **R6.2.9**: **xcrun tools run in the read-only lane**: the read-only lane (R2.7.4) grants no temp writes, since a workspace under the temp directory would become writable, except xcrun's cache file, matched exactly (`/private/var/folders/*/*/T/xcrun_db…`). macOS developer tools such as `strings`, `otool` and `nm` are xcrun shims that write it on first use and failed with "couldn't create cache file" without it.
- **R6.2.10**: **Launching apps through LaunchServices is never granted**: `open App.app`, `open -a` and `open <URL>` hand the launch to LaunchServices, which starts the app outside every sandbox; ahma has no quarantine, so an app planted in the workspace would run unconfined. `lsopen` stays denied, with no setting and no prompt. A web link is opened another way, outside the sandbox and only with a human's consent: the link broker (R-LINK), which a command reaches through `BROWSER`, `GH_BROWSER` or `ahma open-url`. A whole-line `open <URL>` reaches it by itself (R-LINK.10). A refused launch (LSOpen `-10810`, `-10822`, `-54`) **must** be explained with what to do instead: for an `http`/`https` link, the exact `ahma open-url '<URL>'` to run, and such a refusal is not an R-ESCAPE (no run outside the sandbox is offered for it); for an app, its binary run directly (`App.app/Contents/MacOS/App`), which keeps it in the sandbox; a file is the human's to open.

#### R6.3: Windows (AppContainer / Job Objects)

> **Security gate**: Windows GA requires this section at `tests-pass`. Until then strict mode **must** fail closed (`SandboxError::PrerequisiteFailed`) so the server never runs unsandboxed without the explicit `--no-sandbox` opt-out.

Status: AppContainer spawn isolation is built but disabled (`sandbox::windows::appcontainer_spawn_enabled`); until R6.3.3 holds both ways Windows has no OS filesystem boundary (open: §11).

##### Architecture decision

Two mechanisms, both in `sandbox/windows.rs`:

1. **AppContainer** (Windows 8+) — the path-confinement mechanism. Each tool subprocess runs under an AppContainer SID granted read+execute on the Windows system directory and full access only to the locked scope.
2. **Job Objects with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`** — applied unconditionally at server startup by `enforce_windows_sandbox`, so every child is killed when the server exits. It restricts no paths; R6.3.3 needs AppContainer.

##### Acceptance criteria (required before GA)

- **R6.3.1**: `check_windows_sandbox_available()` **must** return `Ok(())` when the AppContainer API is available (Windows 8+; probed by calling `CreateAppContainerProfile` with an invalid name) and `PrerequisiteFailed` on older systems.
- **R6.3.2**: `enforce_windows_sandbox(roots)` **must** apply Job Object containment at server startup so child processes die on server exit; its signature mirrors `enforce_landlock_sandbox` (`&[PathBuf]`), and already running inside a job is non-fatal.
- **R6.3.3**: Writes outside the scope **must** be blocked at the OS level, *and* a write inside it **must** still succeed — a sandbox that blocks everything proves nothing. It is met only when a `windows-latest` run shows in-scope writes and reads succeeding and out-of-scope ones blocked. The AppContainer path, measured on `windows-latest` by `appcontainer_dacl_diagnostics` (a shell-free probe, `ahma.exe` re-entered under the reserved first argument `__ahma-appcontainer-probe`, handled before CLI parsing), holds both ways: inside the container a write or read inside the scope succeeds and one outside is denied. It stays disabled, with its three behavioural tests `#[ignore]`d, because ordinary tools cannot run inside it: writing to `NUL` is denied (measured: the device's DACL is `D:(A;;0x1201bf;;;WD)(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1200a9;;;RC)`, which grants Everyone but has no ALL APPLICATION PACKAGES entry, and `\\.\NUL`, `NUL` and `\\?\GLOBALROOT\Device\Null` are all refused), and so is stat, list or canonicalize of every ancestor of the scope, which also breaks Windows PowerShell 5.1 started from an 8.3 short path (open: §11). A traverse ACE on the owned ancestors is not enough (CI run 37133176285, `exp-ancestor-*`): a non-inheritable `FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE` ACE for the container SID, or for ALL APPLICATION PACKAGES, on `%TEMP%`, `AppData\Local` and `AppData` makes those three stat inside the container, but canonicalizing the scope, listing its parent, and stat-ing the profile root, `C:\Users` and `C:\` stay denied; the last two need an administrator, as `NUL` does. The experiment's restore puts back every ACE but sets the DACL's auto-inherited (`AI`) control flag, so a production version would also have to restore the control flags.
  - **R6.3.3.1**: Two AppContainer limitations follow from the design and **must** be disclosed on the R5.4 surfaces, not worked around silently:
    - **(a)** AppContainer blocks loopback unless the container is registered via `CheckNetIsolation LoopbackExempt`, and the egress proxy (R-WEB.16) binds `127.0.0.1`, so `--restrict-network` and AppContainer isolation are **mutually exclusive**. With both requested, ahma **must** fail startup with an error naming both remedies, and egress restriction **must not** take effect that session: a proxy that `HTTP_PROXY`-honouring tools cannot reach, while other tools open their own sockets, would make the operator believe egress is gated when it is not, and R-WEB.16.8's approval prompt could never fire to say so (R7). The exclusion is conditional on the container: the spawn path (`sandbox/command.rs`) and the proxy (`shell/modes/server.rs`) both read `appcontainer_spawn_enabled()`, and while it is off `--restrict-network` **must** work on Windows as it does elsewhere.
    - **(b)** The user's `%TEMP%` lies outside every scope, so `TEMP`/`TMP` are redirected to the per-container folder (`GetAppContainerFolderPath`); a command's output will not be found in the user's `%TEMP%`, and R7.5's honest register applies.
- **R6.3.4**: `tools/call` issued before sandbox lock (state != `Locked`) **must** return HTTP 409 / JSON-RPC `-32001` on Windows, identical to Linux/macOS behavior.
- **R6.3.5**: Filesystem root scopes (`C:\`, `D:\`, UNC `\\server\share`) **must** be rejected by `canonicalize_scopes` with `SandboxError::PrerequisiteFailed`, identical to Unix `/` rejection.
- **R6.3.6**: PowerShell (built into Windows 10/11) **must** be documented as a runtime requirement; the server should emit a clear startup error if `powershell` is absent.
- **R6.3.7**: All existing integration tests that exercise sandbox gating logic **must** pass on Windows CI with no `#[ignore]` waivers.
- **R6.3.8**: **Cross-Platform Test Scripts**: Tests that generate and execute scripts **must** provide equivalent `bash` (Unix) and `PowerShell` (Windows) logic, **must not** rely on `bash.exe` or `sh.exe` on Windows (no WSL dependency), and **must** use one uniform helper (e.g. `write_cross_platform_script`).
- **R6.3.9**: **Reads are not confined on Windows either, for a different reason than on macOS**: a Job Object (R6.3.2) restricts no paths in either direction (`enforce_windows_sandbox`); path confinement comes only from AppContainer (R6.3.3). Application-layer path validation (R5.7, `path_security`) binds paths ahma itself resolves, not a spawned command's own syscalls. The R5.4 surfaces **must** state this (R-PERM.5.1) rather than display a scope the kernel is not enforcing.

##### Windows path model

- Sandbox scope paths use native Windows absolute paths (e.g., `C:\Users\name\project`).
- File URIs from MCP clients are parsed by `ahma_common::file_uri`, which handles `file:///C:/...` (drive letter) and `file://server/share/path` (UNC) forms.
- `normalize_path_lexically` never pops a `Prefix` or `RootDir` component (enforced by `scopes.rs`).

### R7: Nested Sandbox Detection and Deferral

A "host sandbox" is an outer kernel sandbox ahma runs inside (Cursor, Claude Code's Bash sandbox, VS Code, Docker). ahma can *name* a host from environment markers (`CURSOR_SANDBOX`/`CURSOR_AGENT`, `CLAUDECODE`/`CLAUDE_CODE_ENTRYPOINT`, `VSCODE_*`, `/.dockerenv`/`container`), but a marker proves only which harness launched the process, never that its sandbox is on. ahma **must not** chase a host's private internals (e.g. its injected build-cache env vars) to coexist and **must not** stand down on a marker; it applies its own sandbox on every execution path, defers only on the kernel's own proof (R7.6), and **always discloses which sandbox is active** (R5.4).

- **R7.1**: System **must** detect when running inside a host sandbox and, where possible, name it (Cursor/Claude Code/VS Code/Docker/an outer ahma); otherwise report it as an unidentified outer sandbox. Naming is for disclosure; it never changes enforcement.
- **R7.2 (terminal hooks — apply ahma's sandbox; defer only on kernel proof)**: An ahma terminal hook **must** rewrite every shell command into `ahma hooks run-shell` so it runs under ahma's own kernel sandbox, whatever host marker is set. Markers (`CLAUDECODE`, `CURSOR_SANDBOX`, `VSCODE_*`, …) may name an outer sandbox, never decide one: Claude Code sets `CLAUDECODE=1` whether or not its Bash sandbox is on. The only deferral is `run-shell`'s when the kernel refuses to nest ahma's profile (R7.6), disclosed on **every** such command on stderr, naming the host when a marker allows. `AHMA_PREFER_OWN_SANDBOX` is retired; own-sandbox is the only behaviour. Host build-cache friction (a redirected `CARGO_TARGET_DIR` the host denies) is diagnosed and explained (R5.5.3 remediation), not avoided by standing down.
  - **R7.2.1**: **Only a lone wrapper call is "already wrapped".** The hook passes a command that is already an `ahma hooks run-shell --wrapped-by ahma-hooks-wrapper-v1 …` call through unchanged, so that test **must** also require that nothing else runs: no unquoted `;`, `&`, `|`, redirection, parenthesis, substitution, `$` or second line, and no `$`/backtick inside double quotes; the only multi-line form is the hook's own ask form (R-PERM.10.2) with its `AHMA_CMD_<8 hex>` closing word as the last line and nowhere earlier. A PowerShell call prefix counts only where it starts the line. Every wrapper argument is quoted unless it holds only plain characters, for the `ahma`-on-PATH form (project-scope hooks) as for the absolute one. Field case, found while making the dialog readable: `ahma hooks run-shell --wrapped-by ahma-hooks-wrapper-v1 --command true; <anything>` counted as wrapped, and a project-scope hook turned `cargo build && rm x` into `… --command cargo build && rm x`; in both, the second command ran outside every sandbox.
- **R7.3 (MCP / standalone — stay authoritative)**: When ahma itself executes commands (the MCP `run_terminal_command` path, or standalone), the host sandbox does **not** wrap those executions, so ahma **remains authoritative** and applies its own sandbox. If it cannot, it **must** fail loudly with instructions (use `--no-sandbox` to defer to the host explicitly) — it **must never** silently run unsandboxed.
- **R7.4**: When `--no-sandbox` is used, the outer sandbox provides security and ahma's internal sandbox is disabled; the active-sandbox disclosure **must** reflect this (deferred-to-host when a host is detected, otherwise disabled).
- **R7.5 (honesty limit)**: Detecting a host does **not** prove its sandbox is *enabled*, which is why detection alone never decides enforcement (R7.2). Whenever ahma defers (R7.4 `--no-sandbox`, R7.6 kernel refusal), the disclosure **must** state that protection now depends on the host.
- **R7.6 (macOS Seatbelt cannot nest — defer at every execution path, never fail opaquely)**: macOS refuses to apply a Seatbelt profile inside a process already confined by one whose profile denies *anything* (`sandbox_apply: Operation not permitted`; only a no-op `(allow default)` outer profile permits nesting), so every real sandbox, ahma's included, forbids it. Every child of a confined process inherits the confinement, so running a command bare inside one is still kernel-sandboxed by the outer boundary.
  - ahma **must** decide when a `Sandbox` is **constructed** (not at the first spawn) whether this process can apply its own profile, from the kernel's answer (`sandbox_check` on its own pid) confirmed by a refused nesting probe — never environment markers alone (R7.5). This binds the in-process library path (tests, embedders) exactly as it binds `ahma serve` startup.
  - When nesting is refused the instance defers: commands spawn bare, `is_enforced()` is false, every R5.4 surface (startup banner, `sandbox/configured`, `ahma status`, TUI) reports `deferred_to_host`, and the deferral is logged at `warn` with the R7.5 disclosure and remediation.
  - When the outer sandbox is ahma itself it **must** be named (R7.1): every command ahma sandboxes carries `AHMA_OUTER_SANDBOX_PID=<pid>` (a marker ahma sets, not a setting it reads — R-CFG2.3 is unaffected), and a nested ahma that finds it reports "an outer ahma" with remediation naming `run_terminal_command`.
  - A `sandbox-exec` that cannot *execute* at all (missing, or SIGKILLed by the outer profile) remains the R7.3 hard stop: that is not proof of an outer sandbox. Linux Landlock and Windows Job Objects nest fine and are unaffected.
  - A **confined process must not spawn the per-user hub** (R-HUB.3): a hub that inherited an outer sandbox would defer every client's enforcement to it. Hooks in that state skip registration; a frontend fails loudly with the R7.5 remediation. The exception is test isolation (R-ISO.1): a process under a test harness resolves only its run's private endpoint, so the hub it starts is that run's alone.
- **R7.7**: **A child tool that applies its own sandbox is a capability refusal, not a path.** SwiftPM's manifest loader and `xcodebuild` package resolution call `sandbox-exec` themselves, so inside ahma's sandbox they fail with `sandbox_apply: Operation not permitted`. ahma **must** recognise that signature, explain it as the nesting limit, **must not** offer a directory grant for it, and names the tool's own switch (`swift build --disable-sandbox`; for `xcodebuild`, `-IDEPackageSupportDisableManifestSandbox=YES` on the command itself, which the agent can add with no human step; for Swift macros, whose plugin server sandboxes itself too and fails with "produced malformed response", `OTHER_SWIFT_FLAGS=$(inherited) -disable-sandbox`) as the way through.
- **R7.8**: **Say when a client's own terminal is outside the sandbox.** ahma confines what it runs: its MCP tools, and a harness's native shell tool only when ahma's terminal hook is installed (user or project scope) and active for that harness. For the connected client, `status` (the `SANDBOX` section) and the TUI session list **must** say which applies: "inside ahma's sandbox too" when the hook is installed and active, otherwise that the client's own terminal runs **outside** ahma's sandbox and only commands sent through ahma are confined. A client with no hook ahma can install (VS Code, Claude Desktop, Zed, LM Studio, Ollama) is always the second. A client ahma cannot identify is not described. The fact travels to the hub as the instance's `native_terminal` (`hooked` or `unconfined`).

### R-HANDOFF: Trust Handoff — Legitimate Writes That Something Trusted Later Executes

**Problem this family solves.** The requirements above answer "may the agent write here?"; this family answers "who reads it later, and what do they do with it?". In this class of attack **the agent never breaks the sandbox**: it writes a file it is entitled to write, and a **trusted component that was never sandboxed** — the user's `git`, an IDE extension host, the harness's hook engine, a container daemon — executes it later. The pattern is published (Pillar Security, 2026, against Cursor, Codex, Gemini CLI and Antigravity; one instance carries a CVE, R-HANDOFF.1), and ahma is in scope because its workspace is *freely* writable by design.

**Design principles (govern all of R-HANDOFF).** The deliverable is **make the handoff visible**, not "block the attack": blocking every file something later auto-executes would break `git config user.email` and "set up my editor for this project", and prompting on each would reintroduce the fatigue R5.3 forbids. So the response is two-tier (R-HANDOFF.3), boundaries are defined against abstractions rather than path spellings (R-HANDOFF.2), and wherever enforcement is not possible the gap is stated, per R7.

- **R-HANDOFF.1**: **The threat class is in scope and has a fixed shape**: (a) the agent writes a file the sandbox legitimately permits; (b) a trusted, unsandboxed component discovers it **by convention**; (c) it executes on a later trigger by the user or the harness. Illustrative instances:
  - a script under a git hooks directory, run by the user's next `commit` / `checkout` / `push`;
  - a `pyvenv.cfg` plus a planted `bin/python`, run by the VS Code Python extension's discovery from the **unsandboxed extension host**;
  - a `.vscode/tasks.json` entry with `runOn: folderOpen`, run the next time the folder is opened;
  - a harness settings file's `Stop` hook (`.claude/settings.local.json`), run by the harness's hook engine at the end of a turn — **CVE-2026-48124**, CVSS 8.5;
  - a container daemon socket used to start a `--privileged` container with a host bind mount, so the *daemon* performs the write (R-HANDOFF.6);
  - a program in a folder on `PATH` (`~/.local/bin`, `~/.cargo/bin`, `/opt/homebrew/bin`, any absolute `PATH` entry), run by name from the human's next shell. Outside the workspace this is reached only through a grant, so every grant surface names it as a high risk (`scope_grant::auto_execution_warning`, for a `PATH` folder or a folder holding one), a dialog's yes never saves a write grant on it (R-PERM.10.3), and `ahma doctor` reports a saved one a dialog made, with the revoke as its fix (`DialogGrantRunsLater`). Field case 2026-11-26: a yes saved a write grant on `~/.local/bin`, shown at normal risk.

  The specification is the shape (a)–(c) plus the two-tier response (R-HANDOFF.3), not this list. The concrete path sets are shipped data owned by the sandbox modules, as profiles are (R-PERM.5), so they can be inspected, disabled and extended.
- **R-HANDOFF.2**: **A boundary is defined against the abstraction, never against a path spelling**: a path regex like `^.*/\.git/config$` is defeated by `git init --separate-git-dir=.git-alt`, which `git` honours while the pattern never matches. A rule that protects something a trusted consumer owns **must** be computed from the **resolved** form that consumer uses — the resolved git directory (`git rev-parse --git-dir`, following the `gitdir:` indirection in a `.git` *file*), the resolved virtualenv root, the harness's own settings-resolution order — and **must** be re-resolved rather than cached across a session. A rule that can only be written as a pattern **must** be labelled best-effort where it is surfaced.
  - **R-HANDOFF.2.1**: **Widening the boundary needs evidence the workspace cannot manufacture.** A command in a linked worktree or a `--separate-git-dir` checkout writes git storage *outside* the workspace (`<main>/.git`, `<main>/.git/worktrees/<name>`), so it needs a grant — which **must not** be computed from the same resolution the deny rules use:
    - the **deny** set follows *any* `gitdir:` pointer, deliberately — a lying pointer only adds a harmless extra deny. It follows every reading of a pointer (`ahma_common::git::gitdir_pointer_deny_candidates`): git's own grammar, which keeps trailing spaces, and the looser one other tools accept, since neither covers the other;
    - the **grant** set may include only a directory already inside a scope, or one that **proves it knows this workspace** through a back-reference the trusted consumer writes: `<git_dir>/gitdir` naming the `.git` pointer file that was followed (`git worktree add`), or `core.worktree` in `<git_dir>/config` (`git init --separate-git-dir`). A `commondir` hop is followed only out of an already-verified directory, and only when the common dir owns the worktree dir that named it.

    The `.git` pointer file is inside the workspace and agent-writable, while the back-reference is outside it, so forging one needs the very access being requested; a shape test ("contains `HEAD` and `objects`") can be forged and is not sufficient. Everything **must** fail closed and be disclosed per R7 — a refused pointer or `commondir` hop as a warning, once per `(path, reason)` per process; a plain `.git` directory outside every scope (what a pre-scope tool probe finds) at debug — and grants **must** be emitted *before* every deny group, so credential denies, the SSH private-key deny and `<git_dir>/hooks` outrank them under last-match-wins. Hook denial stays platform-asymmetric (R-HANDOFF.4).
  - **Re-resolution has a floor, and the floor is disclosed.** A kernel policy is fixed at spawn, so a repository created *during* a command is covered from the *next* command; resolution scans to a bounded depth, so a repository cloned far below the workspace root is not reached by the kernel rules. ahma's own write tools resolve at write time and have neither limit. Per R-HANDOFF.4 both limits **must** be stated where the protection is described.
- **R-HANDOFF.3**: **Two tiers, and they must not be collapsed into one**:
  1. **Deny-write** — paths no legitimate agent task needs to write. **No question is asked**: the write fails with the R5.4.7 `sandbox_denial` payload and the R-PERM.3 rung-3 remediation. Hook directories under a resolved git dir, container daemon sockets, private key material, ahma's own control plane (R5.4.8) and ahma's project tool-config directory (R-HANDOFF.7) belong here.
  2. **Allow, and disclose loudly** — paths legitimate to write *and* auto-executed later: editor task/launch configuration, harness settings files, per-project VCS configuration. The write **succeeds** and **must** be surfaced as a first-class event (R-PERM.7) on the R5.4 surfaces, naming the file **and the trigger that will execute it** ("this runs the next time you open this folder") — the file name alone does not tell a user that a write became a future execution.

  Tier membership and each entry's human-readable reason are owned by `sandbox/exec_config.rs`; this document does not hold the list.
- **R-HANDOFF.3.3**: **A deny-write path with a legitimate author has a named, disclosed opt-in**: some deny-write members are written by real workflows — a repository's own git hook, a project's `.ahma/` tool definitions — and a default with no way out pushes users to disable the sandbox wholesale. Each such path therefore **must** have an operator toggle that defaults to denied; removes the path from the kernel rules and the application-layer guard **together** (relaxing only one fails later with a bare `Operation not permitted`); is disclosed at startup per R7, naming what became writable **and what will execute it**; and is named **in the denial message itself**. Paths with no legitimate author — hub sockets, fabricated interpreters — get no toggle, and their denial **must** say so.
- **R-HANDOFF.3.4**: **A grant question names what will run the target**: when a grant would let the agent write a path *outside* the scope that something trusted executes later — a shell startup file (every new shell), a login item (`~/Library/LaunchAgents`, `~/.config/autostart`; at login) or a `.git/hooks` directory (git on commit, checkout and push) — the prompt classifies it high risk and says in one factual sentence what will run it and that nobody will be asked when it does. These are warnings, not refusals. The list lives with the denylist (`scope_grant::auto_execution_warning`).
- **R-HANDOFF.4**: **Enforcement is asymmetric across platforms, and the asymmetry is a requirement-level fact**: the deny-write tier is a **hole inside an allowed subtree**, and platforms differ on whether the kernel can express one.
  - **macOS — kernel-enforced, for rules that are concrete subpaths.** SBPL is last-match-wins, so a `(deny file-write* …)` after the workspace allow subtracts (as the credential read denies do, R6.2.3). A *shape*-matched rule (the virtualenv interpreter case, where a kernel deny on every `bin/python*` would break `python -m venv`) is application-layer everywhere, so the kernel deny set and the write-tool-only set are **different sets** and code **must not** blur them.
  - **Linux — application-layer by default** (R6.1.7; kernel-held for existing paths under opt-in `linux_deny_tier = "namespace"` where user namespaces are allowed). ahma enforces the hole in its own file tools, so it is **bypassable via `run_terminal_command`**: a shell child inherits the workspace-wide Landlock write right. Such a write is detected and reported after the command (R6.1.7), never prevented.
  - **Windows** — the application-layer check is the only control (§4 table); shell-command writes are detected as on Linux (R6.1.7).

  Per R7 and R7.5 this asymmetry **must** be disclosed wherever the protection is claimed: a Linux user **must** be able to learn from ahma itself that the protection stops at the shell, because an application-layer check presented as kernel-enforced is relied upon.
- **R-HANDOFF.5**: **A child's environment is part of the handoff surface**: two categories **must** be stripped from every sandboxed child environment, alongside the secret-pattern scrub owned by `sandbox/command.rs`:
  1. **Code-injection variables** — those that make an unrelated process load or run something of the agent's choosing (`BASH_ENV`, `LD_PRELOAD`, `DYLD_INSERT_LIBRARIES` and its family, and future platform equivalents).
  2. **Client-redirect variables** — those that re-point a trusted client at an attacker-chosen endpoint (`DOCKER_HOST`; R-HANDOFF.6).

  `SSH_AUTH_SOCK` is deliberately **kept**: the socket lets a process *use* keys, not read them, so git-over-ssh keeps working while the key files stay denied (R6.2.3). It names the command's broker (R-CRED.1); only `[sandbox] ssh_agent = "off"` removes it (R-CRED.11). The stripped set is data owned by `sandbox/command.rs` and is not enumerated here.
- **R-HANDOFF.6**: **Delegated execution is execution**: a local daemon that accepts work over a socket — a container runtime above all — is a "do this outside the sandbox" service: a `--privileged` container with a host bind mount turns write access to a socket into unrestricted host write access. Daemon sockets therefore belong to the deny-write tier (R-HANDOFF.3 tier 1), their reads to the credential deny set (R6.2.3), and their client-redirect variables to the stripped set (R-HANDOFF.5). Containerized builds stay available by granting the socket explicitly through R5.4.5, where a human sees what is handed over. What denies the socket is a rule on `connect(2)`, not on the file: on macOS a `network-outbound` unix-socket deny on each known socket, after `(allow network*)` (a `file-read*`/`file-write*` deny on the socket does not stop a connect; the profile relied on one and was open). On Linux nothing denies it yet (open: §11).
- **R-HANDOFF.7**: **ahma's own project tool configuration is not agent-writable, and does not hot-reload**: a workspace's `.ahma/` tool-config directory defines commands ahma itself runs, so an agent that could write it could define a tool and call it. It is in the deny-write tier despite sitting inside the workspace. There is no tools-directory watcher (R1.4); reload happens only through the explicit `restart` tool. This is separate from R5.4.8 (the user-level `~/.ahma`); the project directory is a different trust tier (R-CFG2).

#### Known limitation: shared toolchain caches are a cross-project channel

- **R-HANDOFF.8**: **A machine-global package cache is cross-project persistence, and this is a disclosed residual risk**: the shipped `rust` profile grants **read-write** on `$CARGO_HOME/registry` and `$CARGO_HOME/git` (both pre-created), and profiles ship **enabled by default** (`sandbox/profiles.rs`); cargo needs the write to extract `.crate` archives and materialize git dependencies. Consequently **an agent working in project X can edit the extracted source of a cached crate, and that code runs — as a build script or proc macro — when the user later builds an unrelated project Y**, with no sandbox rule violated.
  - R5.2.6's container narrowing does not help: the cache is shared by every project on the machine.
  - The mitigation is `--no-package-cache-write` / `[sandbox] package_cache_write = false`, which downgrades the profile's `rw` rules to `rx` so the toolchain stays runnable (R6.2.5). It **must** be documented as the answer to this named risk, and the risk **must** appear alongside the profile in the R5.4 scope surfaces and in `ahma permissions list` (R-PERM.5.2).
  - This is a residual risk, not a bug: `cargo add` / `cargo update` need the write, and the alternative — granting all of `$CARGO_HOME` — would hand over `credentials.toml` and every binary on the user's PATH, which the profile's `deny_write` assertion prevents. The requirement is **disclosure plus an available opt-out**.
  - Any shipped profile that grants `rw` on a machine-global cache opens the same channel and **must** state its cross-project consequence in its own description.
- **R-HANDOFF.9**: **Build-time code execution is part of the agent's write set**: build scripts (`build.rs`) and procedural macros run at build time with the **full write set of the sandbox** — the workspace, the temp scopes, and every `rw` path an enabled profile granted. **Adding a dependency is adding code that runs locally**; the sandbox bounds *where* that code can write, never *whether* it runs. R5.4.5 relies on this bound (a build script cannot author a grant), and R-HANDOFF.8 is the case where it composes into cross-project persistence.
- **R-HANDOFF.10**: **Every execution leaves durable provenance, on the default path and not only in a vault**: a trust handoff (R-HANDOFF.1) is discovered after the fact, and operation output says what a command printed, not that it ran.
  - ahma **must** write an append-only execution audit log on **every** execution path — synchronous, asynchronous, PTY and session — not only inside a task vault. Each execution records a `tool_call` **before** the process is spawned, and exactly one matching `tool_complete` on **every** terminal path (success, failure, timeout, cancellation, spawn error), so no panic, `SIGKILL` or power loss can leave the log without a record of what was asked for.
  - Sandbox denials **must** land in the same log, whether refused by path validation or surfaced as a kernel denial at runtime (R5.4.7). The wire format **must** be the vault's (`ahma_mcp::vault::audit::AuditEvent`), so one reader parses both logs, and a test **must** assert the compatibility. A call both logs record **must** carry the same `operation_id` in each, on every path, so they join on it.
  - Recorded fields **must** be redacted through the *same* function operation output uses, and every free-form field **must** be individually bounded, which keeps one event one `write` syscall so concurrent `O_APPEND` writes do not interleave without a process-wide lock.
  - A deny-tier write the kernel did not stop (R6.1.7) **must** land in the same log as a `handoff_write` event, one per entry.
  - **What the workspace queue cost is recorded, not reconstructed.** Every `tool_call` **must** carry its lane, its workspace and, for an exclusive call, why it takes its turn (R2.7.3) and what it does to sources (R2.7.8); every `tool_complete` of a call that took a place in line **must** carry `queue_wait_ms` (`0` when its turn came at once) and the operation that held the workspace when it first had to wait, on every ending, a call never run because its turn did not come (R2.7.1) included. An edit refused for a running writer (R2.7.8) **must** be an `edit_refused` event naming the file and the holder. Field case, 2026-11-29: the queue's cost over 24 days (122 waits, about five hours) could be measured only by joining harness transcripts to holder ids, because the log said neither who waited nor for how long; deciding which command kinds may overlap needs the measurement first.
  - **An audit write failure must never fail the operation it records** (R-PERM.2.2, generalized), but **must** be reported at `warn` naming the path.

### R-CRED: Credentials Used, Never Read

**Problem this family solves.** A sandboxed command may never read a credential file, and no grant can change that (R5.4.5, R6.2.3). What a command needs is to *use* a credential — `git push` signing in to a server over SSH — and before this family the only ways through were outside ahma: load the key into the human's SSH agent first, or rewrite the remote to HTTPS. A forwarded agent is also all-or-nothing: any sandboxed process may sign for any server with any key it holds, silently. The broker replaces both with one question per destination.

- **R-CRED.1**: **The child talks to a broker, never to a key.** A sandboxed command's `SSH_AUTH_SOCK` names a socket served by the unsandboxed ahma process that spawned it, for that command alone. Key bytes never enter the sandbox; the broker reads a key file, or forwards to the human's own agent, outside it. The broker is the only agent the command can reach (R-CRED.11).
- **R-CRED.2**: **List and sign, nothing else.** The broker answers identity listing and signing. Adding, removing or locking keys, smartcard requests and every extension other than `session-bind@openssh.com` are refused and audited.
- **R-CRED.3**: **Consent is per key, destination and workspace.** A signature is given only for a destination a human allowed, at the tiers of R-PERM.2 (once, session, lease, always), through the R-PERM.3 ladder. A login's destination is the server's host key; an `SSHSIG` signature's is its namespace. A request whose purpose cannot be read is asked about once at most, never remembered.
- **R-CRED.4**: **The destination is what the server proved, not what the client said.** The host key comes from the connection's `session-bind@openssh.com`, whose signature by that key over the session id **must** verify, and a login request **must** carry the bound session id. The name shown to the human comes from `known_hosts` and is shown as verified only when a line for that name holds the bound key; a `@revoked` key is refused. Verification is checked against OpenSSH's own signatures for every host-key type (`ssh-ed25519`, `ecdsa-sha2-nistp256/384`, `rsa-sha2-256/512`); SHA-1 `ssh-rsa` is never accepted.
- **R-CRED.5**: **An unbound login is not remembered.** A login whose connection sent no verifiable binding (an old client, a library) offers once and session only.
- **R-CRED.6**: **Forwarding is refused.** A signature on a connection bound with `is_forwarding` would hand the capability to another machine; the broker refuses it without asking.
- **R-CRED.7**: **The human's agent is found where the human's shell finds it**, never from the long-lived hub's environment: the terminal hook's own `SSH_AUTH_SOCK`, the client's environment forwarded as a session option, then the platform's login agent. A candidate is used only if it is a socket owned by the user that answers.
- **R-CRED.8**: **One crypto provider.** Host-side signing, verification and `known_hosts` hashing use `aws-lc-rs`. The host signs with unencrypted ed25519 and ECDSA P-384 key files itself (R-CRED.12); RSA, other ECDSA, security-key and passphrase-protected keys are used through the human's agent, and a key the agent does not hold gets one actionable line.
- **R-CRED.9**: **The broker runs outside every Landlock domain.** On Linux it runs on a thread started before any `restrict_self`, so a restricted worker can still reach the key it signs with and nothing else changes.
- **R-CRED.10**: **Every use is audited and every refusal says what to do**, in one line (R-PERM.9), from the broker's own record of what it refused, not scraped from the command's output.
- **R-CRED.11**: **The broker cannot be gone around.** The human's agent signs for anyone who connects, and its socket path is no secret (`launchctl getenv SSH_AUTH_SOCK`, launchd's predictable listener), so a command that ignores its `SSH_AUTH_SOCK` would otherwise sign without consent. `[sandbox] ssh_agent` chooses, user-owned like all of `[sandbox]` (R-CFG2.1), an unknown value failing startup (R-CFG6.1):
  - **`"broker"`** (default): R-CRED.1, and the sandbox **must** refuse a command a `connect(2)` to the human's agent. On macOS that is a `network-outbound` unix-socket deny, after `(allow network*)`, on the adopted upstream's canonical path (the only spelling the kernel matches) and on launchd's per-session listener by pattern (`/private/var/run/com.apple.launchd.*/Listeners`, older `/private/tmp/…`), with the broker's agent directory allowed after those denies. The upstream is adopted once per process, at startup, and is both the socket brokers forward to and the socket denied, so the two cannot name different agents. A path a profile cannot hold as itself (`"`, `\`, a control character, non-UTF-8) is not adopted: it is refused with a warning and brokers sign only with key files.
  - **`"passthrough"`**: the behaviour before the broker — no broker, no deny, the human's `SSH_AUTH_SOCK` passed through — for an agent that confirms each use itself (`ssh-add -c`). ahma **must** warn at startup while it is set.
  - **`"off"`**: no broker, `SSH_AUTH_SOCK` removed from every command whatever `env_allow` says, and the denies as in `"broker"`.

  The deny is profile-wide, so every spawn path takes a broker lease (sync, async and PTY commands, and hooked commands); a command that still runs without one in `"broker"` mode (a lease that could not be started) has no agent at all. Open (§11): on Linux nothing denies the connect — Landlock at the ABI ahma uses does not mediate `connect(2)` to a pathname socket, and ahma says so at startup.
- **R-CRED.12**: **The human is told where a key's type stands, once, where they decide, and ahma offers a stronger one it can use.** The NSA lists P-256, Ed25519 and short RSA for replacement (R-CRYPTO.4); a key keeps working whatever its type, because refusing one would only stop a push.
  - The host **must** sign with an unencrypted ECDSA P-384 key file as it does with an ed25519 one, so the advice below costs no setup: `ssh-keygen -t ecdsa -b 384`, which every OpenSSH since 5.7 has. A file whose private half is not that of the public key it names is malformed, not signed with.
  - The question that allows a key for a server **must** carry one line about the key's type when there is something to say: an ECDSA P-256 key or an RSA key under 3072 bits every time, with that command; an Ed25519 key only while no grant names the key, saying that the NSA lists it, that no break is public, that it stays supported and that ahma keeps watching. A P-384 key, a longer RSA key and a security key (`sk-*`: replacing one means buying hardware) get no line.
  - Where the doctor advises a new key (R-DOCTOR.6) it **must** name that same command.
  - The line is decided where the request is (`ssh_sign::SshKeyKind::consent_note`) and travels with the recorded refusal, so every surface that asks reads the same words.

Status: implemented for terminal hooks and for MCP commands (`run_terminal_command`: sync, async and PTY): the broker, consent from recorded grants, the Claude Code dialog before a refused hooked command runs again (R-PERM.10: asked before that command again or before any command that can use the agent — `ssh`, `scp`, `sftp`, `rsync`, or a `git` subcommand that reaches a remote or signs — and never before an unrelated one such as `cargo build` or `git status`; so `git fetch` asks after `git fetch origin` was refused, and a signature refused to an MCP command is asked before the next such hooked command), a refused signature as an alert on the running MCP operation, `ahma permissions grant|list|revoke ssh-sign`, and agent discovery from the process's own `SSH_AUTH_SOCK` or, on macOS, launchd's. `[sandbox] ssh_agent` and, on macOS, the refused direct connect to the human's agent (R-CRED.11). Open (§11): asking at the MCP client or the TUI while a command waits; the client's environment forwarded as a session option; the PTY path; the direct-connect deny on Linux.

### R-LINK: Web Links Opened Outside the Sandbox, With Consent

**Problem this family solves.** `gh pr view --web`, `gh auth login --web`, `cargo doc --open` and `open https://…` fail inside the sandbox: LaunchServices is never granted (R6.2.10), and the kernel cannot tell a web link from an app launch. Opening a link is worth allowing, but it is egress the human should choose: the whole address goes to the site, in the browser where they are signed in, and an address can carry data from the project.

- **R-LINK.1**: **The command asks a broker; it opens nothing itself.** On macOS and Linux every command ahma runs gets a link lease: a socket in the broker directory, served by the unsandboxed ahma process that spawned it and answering only that command's process group (R-CRED.1's rule); and `BROWSER` and `GH_BROWSER` naming `ahma-open-url`, ahma's own binary under a name that selects the link helper before any CLI parsing. `ahma open-url <URL>…` is the same helper by name. The helper forwards each argument and prints the broker's one line; it decides nothing. Only a command that holds a lease may connect into the broker directory: the lease is taken before the command's sandbox is built, and that profile alone gets the connect (no process-wide switch).
- **R-LINK.2**: **Only `http` and `https`, checked once, opened as checked.** The argument **must** begin `http://` or `https://` (any case), hold no whitespace, control character or backslash, and be at most 8 KiB, raw and as opened; parsed as a WHATWG URL it **must** have a host, no user name or password, and a DNS name or IPv4 address as host (an IPv6 literal is refused). The host side opens the parser's serialization, never the raw argument. Anything else — a path, `file:`, a custom scheme, `javascript:`, `data:` — is refused with one line and never asked about; a local file is named so the agent can hand its path to the human (`links::policy::LinkTarget`).
- **R-LINK.3**: **The OS default handler opens it, outside every sandbox.** macOS runs `/usr/bin/open <URL>`, Linux `xdg-open <URL>`, with the ahma process's environment, never the command's. A failed open says so and gives the address. Under a test harness the opener records the address in the test home and launches nothing (R-ISO.1).
- **R-LINK.4**: **Consent is per site, for one repo or for every repo, and is narrow by default.** Saved grants are site patterns (exact, one-label wildcard, `*` for any public site, as `[network] allow`) in the user's settings file: `[open_url] repos` for one repo, keyed by its canonical root, and `[open_url] allow` for every repo (security tier, R-CFG2.1; ledger keys, R-CFG10.7; kind `open-url`). A new grant is for one repo unless the human chooses every repo (R-LINK.6, R-LINK.11). **A site and its subdomains** is two patterns written and revoked together, a registrable domain and its one-label wildcard (`github.com` and `*.github.com`, which covers `api.github.com` but not `a.b.github.com`); it is offered only for a public DNS host — not an IPv4 address, not local, not internationalised, not outside the egress list — whose registrable domain's suffix is in the ICANN section of the public suffix list built into ahma (the `psl` crate's snapshot), never under a suffix many owners share (the list's private section: `github.io`, `vercel.app`, `herokuapp.com`, an S3 bucket's, …, and ahma's own short list for hosts the list does not mark, `googleusercontent.com`), where a wildcard would allow anyone's site (`links::policy::domain_family`). A local host — `localhost`, `*.localhost`, `.local`, `.internal`, `.lan`, `.home.arpa`, a name without a dot, a loopback, private, link-local, shared or unspecified IPv4 address, or a name that resolves to one when the broker looks it up before deciding — is never covered by `*` and needs a grant naming it. A session grant lives in the MCP session, or, for a hooked command, in an owner-only file under the runtime directory bound to the harness process (≤ 12 h, R-PERM.4.4) and to the repo it was given in, which it applies to only for a command whose workspace is that repo or lies inside it, compared as resolved paths (`OpenUrlSessionGrant::applies_in`); unlike a folder grant (R5.4.11) never for a folder that only contains it. Order: R-POLICY.2's. A grant, saved or for the session, withdraws this session's deny of that site: a denied site is never asked again, so a grant can only be the later answer, and the deny's refusal line names exactly that grant (R-LINK.6).
- **R-LINK.5**: **A link is egress, and cannot get past the egress rules.** While network restriction is on (`--restrict-network`, `[network] restrict`), on every surface whether or not it runs the egress proxy, `*` covers only sites the effective egress allow list allows (R-WEB.16, R-PERM.5.3, and the session's network grants); any other site needs a grant naming it, and its question **must** say the site is not on the network allow list and that a yes opens its links in the browser only. A link grant never widens subprocess egress, and an egress grant never opens links.
- **R-LINK.6**: **Asked where every grant is asked, and never answered by the agent.** An ungranted link on the MCP path is asked through the R-PERM.3 ladder while the command waits, for at most the elicitation budget, with the answers, deny first: deny, this time, always for this site — this repo only, always for this site — all repos, always for this site's domain and its subdomains — this repo only (only where R-LINK.4 offers it), always for any site — this repo only (only where it would cover the link, R-LINK.4, R-LINK.5). No surface offers more than six answers. Each lasting answer widens the narrowest, this site in this repo, on exactly one axis; that one is listed first of them and is the usual lasting answer. A grant wider on both axes is given only with the CLI (R-LINK.11). Every surface shows each lasting answer with the site it names (`Always for github.com — this repo only`), from one function (`links::policy::LinkQuestion::label`). An approval surface that may not save (R-GUI.9) offers deny, this time, this site for this session. A hooked command is never paused. When its text says which link it will open — a whole-line `open`, `ahma open-url` or `$BROWSER` of one link, or a `gh` command that opens the browser (`--web`; a `-w` only where it means `--web`; `gh browse` without `-n`/`--no-browser`), whose site is the host `-R HOST/OWNER/REPO` or `GH_HOST` names, else `github.com` (`links::policy::predicted_link`) — and the policy above would ask, the harness's own dialog asks before its first run, and nothing is recorded as refused, since nothing was. Any other link is refused at once with one line, recorded per workspace (R-PERM.10 storage), and asked in that dialog when the same command — or an `ahma open-url`, `$BROWSER` or whole-line `open` of a link to the same site — runs again. That dialog is yes or no, so it says why it asks (the command opens the link, or was refused it when it last ran), shows the question and the guidance (R-LINK.7) and names every answer in the order above: no is deny; yes is always for this site — this repo only, saved for the git repository the command works in (keyed as R-LINK.11's grant for this repo is, audited with the surface `harness`), and the approved run opens it at once; outside a git repository, or when the settings file cannot be written, yes is this time — the approved run may open that site's links, audited as a once grant, nothing remembered; each wider lasting answer is the `ahma permissions grant open-url` line a human runs, which names its binding explicitly (`--workspace '<repo>'` or `--all-repos`), so it means the same wherever it is pasted. The TUI may answer first, while that harness lives: it offers deny, this site for this session, always for this site — this repo only, always for this site — all repos, always for this site's domain and its subdomains — this repo only, always for any site — this repo only, each only where offered above — no "this time", since nothing waits — and its answer settles the recorded refusal, so the dialog does not ask it too; its deny is remembered for that harness's session as a no in the dialog is. `ahma web` and `ahma desktop` may answer first too, showing the same question, the guidance and every answer the TUI offers, but giving only what both a surface that may not save (R-GUI.9) and a hooked command allow — deny and this site for this session — and naming each lasting answer's `ahma permissions grant open-url` line instead (`ahma_tui::harness_asks::HarnessLinkAsk::unsaved_choices`). "Always for any site" is offered only where it would cover the link (R-LINK.4, R-LINK.5), and never for every repo. A deny is remembered for the session, so a declined site is not asked again in it and its refusal line names only the grant; a site is asked at most once at a time, and again after a yes only when that yes was for one run; copies settle as R-PERM.3.8 says; link questions asked while an MCP command waits count toward R-PERM.4.5. A hooked command's recorded refusal is raised by no session and charged to none: it is bounded instead by one question per site per harness session, whether the dialog or another surface asks it. Nobody to ask: refused, naming `ahma permissions grant open-url <site>`.
- **R-LINK.7**: **Every decision carries the same short guidance.** Every question, the `ahma permissions grant` help and preview, the settings file's comment on `[open_url]`, and the feature's docs page **must** say, from one text (`ahma_common::open_url::GUIDANCE`): opening a link sends its whole address to that website and opens it in the everyday browser where the human is signed in; an address can carry data from the project, so allow only sites you trust; one site is safer than any site, and one repo safer than all repos; ahma opens only http and https links in the default browser, never files or apps; undo with `ahma permissions revoke open-url`. A grant for any site says first that naming one site is safer. A question shows the site on a line of its own (ASCII; an `xn--` name flagged as internationalised), the address up to 300 characters with the length of the rest, and a note for a local host and for a site outside the egress list.
- **R-LINK.8**: **A command opens a few links, not a stream.** At most 5 links per command; a sixth is refused with one line.
- **R-LINK.9**: **Every grant and every open is recorded.** Grants and revokes of kind `open-url` go to `permissions-audit.jsonl` with tier and approver surface (R-GUI.7), the subject naming the repo for a one-repo grant (`github.com in /path`), written by one persist function and one revoke function (`ahma_common::open_url`), and a hooked command's session grant by the one function that records it and the one that ends it there; every open and refusal goes to the execution audit log (R-HANDOFF.10) as `link_opened` / `link_refused` with scheme, host and path, and only the lengths of query and fragment.
- **R-LINK.10**: **A whole-line `open <URL>` is a link open.** A command line that is exactly `open` or `xdg-open` (bare or `/usr/bin/`) and one `http`/`https` URL, bare without shell metacharacters or quoted as a literal, runs as `ahma open-url <URL>` inside the sandbox, on every surface, saying so in one line. Any other form runs as written.
- **R-LINK.11**: **The CLI.** `ahma permissions grant open-url [SITE]` previews the exact line and the guidance (with no site: any public site, after the warning that naming one is safer; with network restriction on, that any site means any site on the network allow list) and writes only with `--yes`; it is for the git repository enclosing the current directory (its main repository for a worktree, as a hooked command's workspace is keyed), or the one `--workspace <DIR>` names, and for every repo only with `--all-repos`; outside a git repository — or in one rooted at the home directory or a filesystem root — with none of these it is refused, preview too, naming all three ways, and writes nothing (`--this-repo` is accepted and is the default; it never falls back to the temp directory a hooked command's scope does). A grant it writes names the revoke that undoes exactly it (`--workspace '<repo>'` or `--global`). `--and-subdomains` also writes SITE's one-label wildcard, and is refused, writing nothing, unless SITE is a registrable domain R-LINK.4 would offer it for; for a subdomain the refusal names the domain to use. A wildcard over a shared suffix named directly (`*.github.io`) is written as named, and previewed with the warning that it allows anyone's site there. A URL, a port or a path is refused as not a site, and `--for` is refused: the grant lasts until revoked. `ahma permissions revoke open-url [SITE]` removes that site, or with no site every site, everywhere unless `--global` (only the grants for every repo; `--all-repos` is the same), `--this-repo` or `--workspace` narrows it — with `--and-subdomains` SITE's one-label wildcard too, and without it a wildcard left behind is named — and ends a hooked command's session grant for it now (never with `--global`: a session grant is for one repo); `ahma permissions list` shows them as kind `open-url` with the repos they apply in.
- **R-LINK.12**: **Windows has no link broker yet.** With no filesystem boundary (R6.3) nothing stops a command launching a browser itself, so no lease is served and `BROWSER` is left alone; documented. When R6.3.3 holds, the broker serves Windows too.

Status: in-progress. Implemented: the link policy (R-LINK.2, R-LINK.4–R-LINK.7 and R-LINK.10 as pure decisions, `ahma_mcp::links::policy`), the `[open_url]` grants and their audited writers (R-LINK.4, R-LINK.9 for grants), and the CLI (R-LINK.11); on macOS and Linux, for hooked commands and for commands run over MCP (the synchronous, asynchronous and PTY paths, in either lane), the helper and per-command broker (R-LINK.1, `ahma_mcp::links`), opening through the OS default handler (R-LINK.3), saved grants with the egress rule (R-LINK.4, R-LINK.5; over MCP the session's network grants count as allowed egress), the per-command cap (R-LINK.8), the open/refusal audit (R-LINK.9), the whole-line `open` (R-LINK.10; over MCP said as an alert on the operation), and the refused-link note that is not an R-ESCAPE (R6.2.10). Asking (R-LINK.6): for a hooked command, in Claude Code's dialog before a command whose text names the link it opens runs, and when a refused command runs again (`hooks::harness_ask::next_link_ask`), a yes there saving the site for the repo, and first in the TUI, `ahma web` or `ahma desktop` (deny and this site for this session there, R-GUI.9), with the hook-side session grant file (R-LINK.4, `ahma_tui::harness_asks::answer_link`, `ahma_common::open_url::record_session`); over MCP, while the command waits, in the client's `elicitation/create` (rung 1, `links::live::PeerLinkAsker`) with the deny-first answers, the guidance, the budget of R-PERM.4.5, one question per site at a time, a deny remembered for the session, one strike for a failing client, an alert on the waiting operation, and once and saved answers audited as `harness`; with nobody to ask, refused with the grant line saying why nobody was asked (rung 3, R-PERM.3.2). Open (§11): the TUI's, `ahma web`'s and `ahma desktop`'s answers on the MCP path (rung 2), a persistent shell session's commands, and on Linux the D-Bus path.

### R-DENY: Denials Read From the Kernel

**Problem this family solves.** ahma learned what the sandbox refused by scraping a command's output for "Permission denied". That found refusals in a `grep` of a log, missed every tool that reports none or in its own words, and on macOS could not tell a refused read from a refused write. Each tool whose error text it did not recognise got a hand-written note (GPU strings, LSOpen codes, `ps`, `kill`). The kernel already records exactly what it refused.

- **R-DENY.1**: **The kernel's record decides.** Where the kernel's denial records can be read (macOS: Seatbelt's unified-log records, read by the unsandboxed parent), a refusal is what the kernel recorded for the command's processes — operation and target — not what the output says.
- **R-DENY.2**: **One table, no tool names.** A denial is sorted by its operation alone (`kernel_denials::classify`): a file read or write on a grantable path is a grant question with the access actually refused; on a never-granted path it is one line saying no grant can change it (R-PERM.4.3); `iokit-open` of a GPU class is the `allow_gpu` capability; `iokit-open` of a USB class (`IOUSB*`, `AppleUSB*`) is a host service's resource (R-PROC.6), which says which server reaches it and the line that starts it outside the sandbox, from the profiles' data, and offers no grant, setting or escape; `signal` is `signal_other_processes`; `network-outbound` is a host approval; anything else (opening an app, a setuid program, an operation the sandbox withholds) is unfixable and says so. Each gets one R-PERM.9 line.
- **R-DENY.3**: **The record is read when the output suggests a refusal, and its absence proves nothing.** Only a failed command whose output mentions a refusal is looked up, so other failures cost nothing. A record can reach the log after the command has failed under load, so an empty answer is asked once more after 0.3 s, and if none comes the command is judged from its output as before: no record is never taken to mean the sandbox refused nothing. Measured: with the whole test suite running in parallel (hundreds of denials a second), macOS drops some records altogether, so a kernel record is authoritative when present and is never required.
- **R-DENY.4**: **A refusal ahma cannot name still gets one line.** A failed command whose output reads like a refusal (`Operation not permitted`, `Permission denied`, `Read-only file system`, a tool's "not writable") but that nothing else explained — no grantable path, no kernel record, no capability or build note — **must** carry one line saying ahma's sandbox recorded nothing it can grant and pointing at `ahma explain blocked` before the human is asked to run anything outside the sandbox (sync result and async alert alike). Silence was what let an agent conclude, wrongly, that the human had to build outside the sandbox.

Status: implemented on macOS for MCP commands and terminal hooks, sync and async: the default deny carries a per-command tag, a failed command's records are read back and routed through the classifier, and a grantable one is asked about with `GrantReason::KernelRecord`. Text scanning (`denial_scan`) remains for Linux and Windows, for the explicit denies (untagged), where `log` cannot be read, and where no record arrives in time. Measured on a macOS 15 CI runner (2026-10): an unprivileged `log show --last 1m --predicate 'eventMessage CONTAINS "<tag>"'` returns a command's records in under a second, immediately after it exits; a rule written `(deny … (with message "<tag>"))` puts the tag on the record's second line, which attributes a denial to its command exactly; records name the rule's operation (`file-write*`), and every process also records `/dev/dtracehelper`, which is noise. The runner's user is an administrator; a user who is not may read no records, and then text scanning stays.

### R-ESCAPE: One Run Outside the Sandbox, Approved by a Human

**Problem this family solves.** Some refusals no grant or setting can change: opening an app (LaunchServices runs it outside any sandbox), a setuid program, an operation the sandbox withholds. The only way past was the human's own terminal or the TUI's `!`, which the agent's harness dialog could not offer.

- **R-ESCAPE.1**: **Offered only for what nothing else fixes, on the kernel's word.** A command whose kernel records (R-DENY) show a refusal classed unfixable, and no grantable one, is recorded per workspace with a digest of the exact command. Nothing is offered for a path a grant can open, a credential, a capability a setting enables, or a host. Two exceptions to "on the kernel's word", each read from the command's output only because no record was available: a tool that applies its own Seatbelt profile inside ahma's (`sandbox_apply: Operation not permitted`, e.g. `xcodebuild` resolving Swift packages) leaves no kernel record, and the error also names the in-sandbox alternative (`-IDEPackageSupportDisableManifestSandbox=YES`); a refused Mach registration (R6.2.13), whose record macOS may drop; an XPC service bundled in a framework, which macOS does not start for a sandboxed caller and so leaves nothing to record (R6.2.16); and a program that checks for a sandbox itself and refuses to run inside one, printing a line that is exactly `<program>: Cannot run while sandboxed` (`sandbox::self_refusal`; Apple's `log`, whose `log collect --device-udid … --start …` is the only way to an iPhone's past unified log). The kernel refused nothing there, so this signature outranks every kernel record of the run. Field case, 2026-11-13: `log collect` came back bare, and the agent fell back to handing the human `! sudo log collect …`, which could not run either (R-ESCAPE.4). A command that prints such a line falsely gains a question to the human, who sees the command, and nothing more. Every other output-only signature (a LaunchServices launch, a `kill`, a GPU) stays an explanation and offers nothing.
- **R-ESCAPE.2**: **Asked when that exact command runs again, in the harness's own dialog, deny by default.** The dialog says what was refused, that a yes runs this exact command once outside ahma's sandbox with its writes unconfined, and that the run is recorded. Once per harness session, whatever the answer.
- **R-ESCAPE.3**: **A yes runs it once.** The approved command carries a one-use token bound to its digest and valid for an hour; the hook spends it, says on stderr before the run that the command runs outside the sandbox, records `unsandboxed-once-approved` in the execution audit log, and runs it in the platform shell. A token the agent wrote itself is refused (R-PERM.10(d)).
- **R-ESCAPE.4**: **`sudo` is asked about before it runs, and asks for its password in a dialog.** `sudo` is setuid, so no sandbox runs it (R6.2.8), and an agent's shell has no terminal for its password: Claude Code's Bash and its `!` prefix both answer "a terminal is required to read the password". Field case, 2026-11-13: an agent handed the human `! sudo log collect …`, and it failed for that reason. Therefore: (a) in Claude Code, a hooked command that runs `sudo` as a segment's program (`harness_asks::runs_sudo`: past loop and conditional keywords, `VAR=value` and wrappers such as `env` or `timeout`, in every segment and substitution; never `echo sudo`, a heredoc body or a comment) is recorded as an escape at once and asked about as R-ESCAPE.2 says, with no doomed sandboxed run first; a harness whose hook cannot ask gets a deny that says why and that the human runs it in their own terminal window, never as a `!` line (`HooksDecision::Explain`, audit label `refuse_unrunnable`); `setuid_denial_note` says the same and never suggests a `!` line. (b) On macOS, the approved run gives each leading `sudo` `-A` (`harness_asks::with_sudo_askpass`: exactly the `sudo` that `runs_sudo` found; quoted text, arguments and heredoc bodies are kept byte for byte) and sets `SUDO_ASKPASS` to an owner-only launcher under the runtime directory for `ahma askpass`, which is dispatched before arguments are parsed or settings read. It shows the macOS password dialog naming the approved command, passing that text to `osascript` as an argument, never into the script, and prints the answer to sudo through sudo's pipe; cancelling fails the command as a wrong password would. ahma never logs or stores the password; the audit line records the rewritten command. If the launcher cannot be written, the command runs as approved, unrewritten. Elsewhere nothing is rewritten.

Status: terminal hooks in Claude Code. Open (§11): offering it at the MCP client and in the TUI.

### R-PERM: Unified Permissions Model

**Problem this family solves.** When the sandbox blocks something the user legitimately wants, the user can grant an exception. Kernel denial detection (R5.4.7), persistent grants (R5.4.4–R5.4.8), elicitation prompts (R5.3.1), the TUI modal (R-WEB.6) and the dedup coordinator (R-WEB.7) converge on one ledger (R-PERM.1), one record shape (R-PERM.2) and one question ladder (R-PERM.3), so that a hook denial has a path to a user decision (R-PERM.6) and toolchain carve-outs are data, not code (R-PERM.5).

**Design principles (govern all of R-PERM), inherited from R5:** the kernel denial *is* the discovery mechanism — ahma cannot predict what applications it has never seen need, but the kernel reports the exact path at the moment of need. The loop is **deny → detect → ask once, with context → remember at a chosen tier → apply**. Nothing is silent; nothing self-widens; the user is asked only on a genuine downgrade; when nobody can be asked, ahma fails closed to a shown default.

#### One ledger

- **R-PERM.1**: **All persistent permissions live in `~/.ahma/`, and nowhere else**: filesystem scope grants (R5.4.4), web-domain grants (R-WEB.5), per-workspace tool approvals, log-symlink targets (`log-target`, R9.2) and hook unsandboxed consent (R5.5.3) **must** share one control-plane directory. `~/.config/ahma/` is not a permission store: an `approvals.json` or `log_exceptions.json` found there **must** be migrated once, non-destructively, leaving the legacy file with a `.migrated` suffix. The ledger directory is `~/.ahma` (R5.4.8), so a sandboxed command **cannot** author it.
- **R-PERM.1.1**: **Tool trust is keyed by workspace, and never leaks between them**: a `tool`-kind grant records the **canonicalized workspace root** it applies to. Approving `cargo_build` in one project **must not** approve it in another, because the code it would run is different. The key is canonicalized (`workspace_key`) so a symlinked or non-normalized spelling still matches the grant given and cannot dodge a revocation.
- **R-PERM.1.2**: **One answer is one question**: a tool call that needs approval is asked about at most once per `(workspace, tool)` at a time. Parallel calls to the same tool **must** share the question, and each **must** re-check the persisted grants once it holds the question, so an "always allow" (or a trust, R-PERM.1.3) for the first covers those queued behind it. The grant is persisted under the workspace the *asking agent* checks (its locked sandbox root, carried as `ApprovalRequested.workspace`, field-only per R24.5), never the answering surface's working directory.
- **R-PERM.1.3**: **Trusted folders**: the first time `ahma tui` opens a folder it asks once, "Trust this folder?". Yes records trust for the canonical folder (as the `*` entry of its `tool_approvals`, so an older reader keeps asking). In a trusted folder every tool that runs **inside the folder's kernel sandbox** runs without asking. Trust **never** covers what reaches past that boundary: tools on external MCP servers (`server::tool`), `sandbox_grant`, `logs_approve`, `fetch_webpage` (its own egress gate, R-WEB.6), `!` commands (R-HUB.9), or any change to `~/.ahma` or a project's `.ahma/` (R5.4.8, R-HANDOFF.7). Trust is never offered for — and `trust_workspace` refuses — a filesystem root, the home directory, or an ancestor of it. Enter, Esc and `n` answer "ask per tool" (R5.3.1). Revoke with `ahma permissions revoke tool '*' --workspace <dir>`.
- **R-PERM.1.4**: **A tool is classified by where it runs, then by its name.** What ahma knows about a tool (a built-in changes nothing, R1.5.5; a configured tool's author declared `mutates: false`, R1.5.6) is knowledge about **ahma's own** tools. A tool on an external MCP server (`server::tool`) is never treated as changing nothing because of its name: sharing one with a read-only built-in or configured tool earns it nothing, so wherever ahma's agent loop asks before a tool that may change something, it asks before every external tool. A saved "always allow" is for the exact name asked about, server included, and never answers for a tool of the same name on another server or for ahma's own; neither does a trusted folder (R-PERM.1.3). A name's origin is read in one place (`mcp_client::external_tool_name`, split at the first `::`), the one dispatch uses, so a call is classified by where it will be sent.
- **R-PERM.2**: **One record shape, one preview, one confirmation**: every grant, of every kind, is representable as `{kind: fs-scope | web-domain | net-host | tool | log-target | ssh-sign | open-url | hook-unsandboxed, subject, access, tier, granted_by, granted_at, surface, note}`, with `tier` one of `once` | `session` | `lease` | `always`.
  - A `once` grant is **never** stored; for a filesystem scope it is applied live for the next command the session starts that may write, and retired when the one after it starts (`Sandbox::add_once_grant`, `Sandbox::spend_once_grants`): a read-only command (the R2.7.4 read lane) cannot use a write grant, so it never spends one. It passes the live gate (R-PERM.4.3) like every tier, and settles nothing beyond its command: a later need for the same path is asked again. A `session` grant lives **only** in memory and dies with the instance.
  - Only the persistent tiers (`always`, and `lease`, which ends on its own, R-PERM.2.3) are written to disk, and only after the preview-and-approve exchange R5.4.5 mandates, for every kind: the user is shown the **absolute file path** and the **exact line(s)** to be written, and nothing is written without explicit approval.
  - The R5.4.5 hard denylist gates **every** write path into the ledger because it runs inside the one persist function those surfaces share; the MCP tool has no write path of its own.
- **R-PERM.2.1**: **One CLI, one audit trail**: `ahma permissions list | grant | revoke` **must** manage every kind through the same preview-and-confirm path, showing provenance (`granted_by`, `surface`) for each record. Kind-scoped aliases (`ahma sandbox grant|list|revoke`, `ahma egress allow|list|revoke`, `ahma network allow|list|revoke`) **must** keep working, because ahma emits them as remediation. Every persist and revoke **must** append one record to an append-only audit log in `~/.ahma/`.
- **R-PERM.2.2**: **Recording a decision must never destroy it** (R-WEB.9.3, generalized to every kind): an **audit-log write failure is non-fatal** and **must not** fail the grant it records (it is logged, not propagated), and a **legacy-migration failure (R-PERM.1) must never block startup** (the worst case is re-approving a tool once). Neither relaxation runs the other way: a failure to **persist a grant** is fatal to that grant and **must** be reported.
- **R-PERM.2.3**: **A grant can be a lease, and a lease never cuts off work in flight**: a saved filesystem grant may carry `expires_at` (Unix seconds; `ahma sandbox grant --for <dur>`), for something a task needs outside the project for a while rather than forever.
  - Every grant prompt offers it between `session` and `always` — "read-only / read-write for 24 hours (saved; ends on its own)", `l`/`L` in the TUI, `read-only-24h`/`read-write-24h` in the elicitation form — and the advisor may recommend it.
  - An expired lease is **never applied** — not at load, not by terminal hooks or the edit guard (which rebuild their scope per command from the same filtered list) — and stays in the file, shown as expired with the renew command, until renewed or revoked. The settings writer carries the field, so a lease survives ahma regenerating the file.
  - A running server withdraws a lapsed lease **when the next command starts** (`Sandbox::begin_command`), never under a running command, whose kernel policy was fixed at spawn; withdrawal only narrows (R5.1).
  - `ahma sandbox renew` extends a lease through `persist_grant`, so the denylist and audit apply; a grant without an expiry has nothing to renew.
  - Every listing shows when a lease ends, and `ahma permissions list --expiring <dur>` and the `status` tool's SANDBOX section (leases ending within 12h, each with its renew command) let a long unattended run be checked **before** it starts.

#### R-DOCTOR: ahma explains itself, and repairs only with consent

- **R-DOCTOR.1 — One set of checks.** `ahma doctor` and the TUI's `/doctor` run the same checks (`ahma_common::doctor`): settings parse, granted folders that no longer exist, approvals for folders that no longer exist, the hub's build (as its own `/health` reports it) against this binary's, this folder's trust, and the most repeated warnings in the latest log. Each finding says what it costs and what would fix it. The checks are read-only. Each finding carries the check it comes from (`doctor::FindingId`); code and tests match on that, never on the title, which is prose and is reworded freely.
- **R-DOCTOR.2 — A fix is shown, then confirmed, one at a time.** A fix changes nothing until the user answered `y` to that exact fix (TUI modal, or `--fix` on a terminal; without a terminal nothing changes). Every fix writes through `AhmaSettings::update` and is recorded in the permission audit log.
- **R-DOCTOR.3 — The model advises; it never applies.** `/doctor <question>` sends the report and the question to the chat model with rules it must keep: it cannot change settings (they are outside every sandbox, R5.4.8), it names the `/settings` row, `/doctor fix <n>` or `ahma` command the user can use instead, and it never suggests widening access without saying what that would allow. Nothing in its answer reaches a fix. (The setup view's model may propose changes, but only as data in a closed grammar that is validated and applied on the user's per-item `y`: R-SETUP.4.4. Prose is still never read.)
- **R-DOCTOR.4 — Tests never touch the real home.** In debug builds under a test harness, a test that did not choose a home (`AHMA_TEST_HOME`) gets a private per-run one in the build's target directory (`<target>/tmp/th`), which a test binary and every `ahma` it spawns resolve alike and which lies inside the workspace, so the suite also runs inside ahma's own sandbox. A runtime directory that cannot be created is reported and treated as unavailable, and a failed spawn names its command and working directory.
- **R-DOCTOR.5 — Antigravity permission health and repair.** `ahma doctor` and `ahma doctor --fix` **must** inspect `~/.gemini/antigravity-cli/settings.json` and `~/.gemini/config/config.json`. `ahma doctor` warns about bloated one-off wrapped command entries (`command(...)` containing `hooks run-shell` and `--command`, `--payload-base64` or `--cwd`) and malformed entries (`.*`, `\.`, or multiline entries without `regex:`); `--fix` prunes them and ensures the clean prefix token grants (`command({exe} hooks run-shell)`, `command(ahma hooks run-shell)`, etc., R5.4.2) are installed. An entry in either file that auto-approves `sandbox_grant` or `network_grant` (`mcp(Ahma/sandbox_grant)`) **must** count against these grants being clean, and `--fix` **must** remove it and record each removal in the audit log: those tools only *request* a wider scope, and approving them without a prompt leaves no human in the loop (R5.4.5). The same report's grant-tool warning names this fix for the `~/.gemini` entries; another harness's allow list stays the person's to edit. Field case, 0.23.3: `mcp(Ahma/sandbox_grant)` in `userSettings.globalPermissionGrants` drew that warning with no fix, while this check called the grants clean. `--fix` **must not** rewrite a file it cannot parse: it once replaced an unparseable file with `{}`.
- **R-DOCTOR.6 — Git can authenticate from inside the sandbox, or the doctor says exactly what to run.** The sandbox denies reads of `~/.ssh` except its client files (R6.2.3), so a sandboxed `git push` over SSH signs through the SSH key broker (R-CRED.1): with an unencrypted ed25519 or ECDSA P-384 key file itself, and with any other key only through the human's agent (R-CRED.8). `ahma doctor` **must** sort the key files under `~/.ssh` the way the broker does (one header check, `ssh_sign::host_signs_key_file`, held to the broker's parser by a test) and report an empty or missing agent only when no key is one the broker signs with, naming that key and its `ssh-add` line (on the host ssh reads the key file directly, so an empty agent is invisible until the first sandboxed push). With neither a key nor a credential helper, the first action it names is an SSH key (`ssh-keygen -t ecdsa -b 384`, R-CRED.12), which works with every git host, and a host's own CLI second. It **must** report whether git's `credential.helper` can run under the sandbox (`osxkeychain` needs `[sandbox] allow_keychain`, the `gh` helper needs `~/.config/gh` readable) and, when it cannot, name the one key or command; the build diagnostics **must** recognise an HTTPS authentication failure (`could not read Username for 'https://…'`, `Authentication failed for 'https://…'`) with the same exact remediation the SSH `Permission denied (publickey)` gets.
- **R-DOCTOR.7 — A helper left running inside a sandbox is found by its shape, not its name.** A long-lived process started by a sandboxed command (a sccache server, a Gradle or Kotlin daemon) inherits the sandbox, outlives the command and serves every session while able to write only the checkout it was born in, so every other checkout fails with a bare `Operation not permitted`. `ahma doctor` **must** report any process that is Seatbelt-confined, has been reparented to launchd, and runs the user's own executable (under `$HOME`, so an App-Sandboxed application never matches) or a host service an enabled profile declares, wherever it is installed (adb in `/opt/homebrew/bin`, R-PROC.6), with the one restart line; `--fix` restarts the protocol it knows (`sccache --stop-server` / `--start-server`, or a host service's own stop and start from its profile) and refuses when the doctor is itself confined. An unconfined ahma server also restarts a confined sccache at startup, and the build diagnostic names the shape. Since R-PROC.5 a command's helpers end with it, so this finding is what remains: a helper started before that rule, one a human declared may stay, and one that hid from the rule.
- **R-DOCTOR.9 — An sccache failure is explained, not mistaken for the wrapped compiler.** When a sandboxed build fails in sccache (`sccache: error: Operation not permitted`, typically first seen as cargo's `process didn't exit successfully: \`sccache <rustc> -vV\``), the only path in that output is the wrapped compiler, which is not what the sandbox refused, so ahma **must not** offer a grant on it (`denial_scan` ignores that line). When the user's own `SCCACHE_DIR` (which the profile never overrides, R-PERM.5.5) is outside the write scope, ahma **must** report that directory as the denial — a `RuntimeDenial`, so every harness offers its grant — with a sentence that names the directory, says it is the cause and gives `ahma sandbox grant <dir>` for a human to run. Otherwise it **must** attach one remediation, written for an agent that does not know sccache, that says: (1) this is a sandbox problem, not the code, and re-running will fail the same way; (2) the fix that always works, `RUSTC_WRAPPER= cargo …`; (3) one command that tells the cases apart, `sccache --show-stats`: failing with `Operation not permitted` means the sandbox refuses loopback (a host sandbox such as VS Code, Cursor or Antigravity), which no grant fixes; printing statistics means a server confined by the sandbox it started in, which a human restarts from a plain terminal; and (4) the exact server command for *this workspace* — the port and cache directory the `sccache` profile sets, or the user's own `SCCACHE_SERVER_PORT` / `SCCACHE_DIR` — because a plain `sccache --start-server` listens on another port. Status: tests-pass (`build_diagnostics`, `denial_scan`, `adapter`).
- **R-DOCTOR.8 — The doctor reports whether prompts are being read.** From the permissions audit log it **must** report, over the last 200 answered grant prompts, the median time-to-decision, how many were answered in under three seconds, and how often the advisor was followed; a median under three seconds is a warning that names the habit, because a prompt answered faster than it can be read is theater (reflex approvals are measured at about two seconds).

#### R-HELP: ahma tells an agent how to work inside the sandbox

An agent that meets `Operation not permitted` has three bad options: retry the same command, copy caches into the workspace, or stop and ask a human, and each costs a round trip. `ahma_help` says what to try first, in the agent's own terms, and names the one command to ask a human for when nothing else works.

- **R-HELP.1 — A built-in tool, available before the scope settles.** `ahma_help` takes one optional `topic` (`start`, `temp`, `blocked`, `slow`, `readonly`, `roots`); with none, or an unknown one, it returns the index (an unknown topic is an answer, not an error). It is exempt from the scope gate (R5.1.2): it changes nothing and an agent most needs it when the scope has not settled. The HTTP bridge, which the default editor path runs through (`serve stdio` → hub → bridge), **must** let a `tools/call` for any scope-exempt built-in through while the sandbox is still awaiting roots or configuring, also after the handshake timed out (`ahma_common::mcp_methods::SCOPE_EXEMPT_TOOLS`, held equal to `BuiltinTool::is_sandbox_exempt` by a test); every other tool still gets 409 / -32001 (RB.1.1), and a failed or terminated session refuses everything. The server instructions **must** name `ahma_help`, because they are how an MCP client's model learns it exists. An agent that reaches ahma only through a terminal hook has no MCP tool: `ahma explain [topic]` prints the same text in command form, never queues (it is on the read-only list), writes nothing, and where it cannot know a fact (inside a hooked command `~/.ahma` is unreadable, so whether `--disable-temp-files` is on is unknown) it says so instead of guessing.
- **R-HELP.2 — The text is this session's, not a recital.** `temp` and `start` **must** say whether the temp directory is available to commands, and where. The kernel sandbox lets commands write `/tmp` on Linux and `/private/tmp` and `/private/var/folders` on macOS, unless the session runs with `--disable-temp-files` (`[sandbox] disable_temp`), in which case the text says temp is not available and names the workspace alternative, with no temp recipe. When `TMPDIR` points outside the directories the kernel allows (on Linux, anywhere but `/tmp`) the text **must** say so and give the fix. The Seatbelt and Landlock temp rules and this text read one list (`sandbox::temp_write_roots`), so they cannot drift apart. This is a statement about what commands may do; whether ahma's own path validation and file tools accept temp too is `[sandbox] tmp_access` (on by default, R5.2.5), and the text says which, or that it cannot know.
- **R-HELP.3 — The ladder, in order.** `blocked` **must** tell the agent, in this order: (1) find the tool's own option or environment variable for the cache, temp, output or home directory (`<tool> --help`); (2) point it at the temp directory for what can be lost, or at a gitignored folder in the workspace for what is worth keeping between sessions; (3) only then ask a human, once, for the narrowest directory — and step 3 **must** say how each channel asks: a hooked shell in Claude Code by running the refused command once more, unchanged and without a pipe that hides its failure (R-PERM.10 arms the dialog only on a failed command); ahma's MCP tools by `sandbox_grant` with `confirm: true` (R5.4.5); anywhere else by the human running `ahma sandbox grant <dir>`. It **must not** tell the agent never to re-run a refused command, since in Claude Code that re-run is the question. It **must** tell the agent not to copy caches or toolchains into the workspace, to keep working at steps 1 and 2 until the human has answered, and to report a step that stays blocked rather than drop it. A path no grant can unlock (R-PERM) keeps only its own refusal text. The hook scope disclosure (R5.4.10) carries the same channel instruction for its harness, so an agent learns it before its first refusal.
- **R-HELP.4 — The errors point at it.** The runtime-denial remediation names `ahma_help topic=blocked`, the "no sandbox scope" refusal and the bridge's 409 name `ahma_help topic=roots`, and the terminal-hook and CLI refusals name `ahma explain blocked` (never the MCP tool, which a hooked agent does not have). The bridge's "Sandbox initializing from client roots" text is matched by the proxy and by tests and **must not** be reworded; a pointer may only be appended.

Status: tests-pass (`help_tool`, `ahma_help_test`, `sandbox_gate_covers_every_tool_test`).
- **R-DOCTOR.10 — A session that never loaded the repository's hooks is reported.** Claude Code reads the shared `.claude/settings.json` only from the folder a session starts in, not from the git root above it (`.claude/settings.local.json` is the exception: from a subfolder it is read at the git root, Claude Code 2.1.211 and later). A session started in `repo/rust/` therefore never ran the shell hook declared in `repo/.claude/settings.json`, so its commands ran outside ahma's sandbox and nothing said so (field report, 0.22.5). `ahma doctor` **must** warn when the checked folder is below its git root, the root's `settings.json` carries ahma's shell hook, and none of these does: the folder's own `settings.json` or `settings.local.json`, the root's `settings.local.json`, the user's `~/.claude/settings.json`. The warning names the root file, the folder, and the two fixes: start the session at the git root, or `ahma hooks install` for a user-level hook. The sandbox itself is unaffected once a hook runs: the hook scopes from the payload's `cwd` up to the git root (R5.5), and ahma reads no `CLAUDE_PROJECT_DIR`. The same holds from the other side: a session started in a folder that *holds* checkouts loads none of their project hooks (field case, 2026-11-18: sessions started in the folder above three checkouts never ran the project hook that wakes an agent when its owner answers). `ahma doctor` **must** report, when the checked folder is in no git checkout and declares no hooks itself, each checkout one or two folders below it (hidden folders skipped, a bounded number of folders looked at) whose `.claude/settings.json` or `settings.local.json` declares hooks, with the hook events and the advice to start the session in the checkout it works on. It is information, since a project's own hooks are the project's business, and a warning naming `ahma hooks install` when a hook missed this way is ahma's shell hook and the user's own settings carry none. Status: tests-pass (`doctor`).
- **R-DOCTOR.11 — The doctor says where temp stands.** Temp is open by default (R5.2.5): a trade most people want, made for them, so the doctor is where they learn of it. `ahma doctor` **must** report, as information, whether the kernel temp folders (`sandbox::temp_write_roots`) are open to commands, ahma's file tools and native edits, open to commands only (`tmp_access = false`), or closed (`disable_temp`), and name the one command that changes it: `ahma settings set sandbox.disable_temp true` to close temp, `ahma settings unset …` to undo either setting. It is a note, not a fix: nothing is wrong either way, and a fix would make every default report say something needs fixing. Status: tests-pass (`doctor`).
- **R-DOCTOR.12 — `ahma doctor <words>` asks the doctor.** Words after `ahma doctor` **must** open `ahma tui` with `/doctor <words>`, as `ahma setup` opens `/setup`, so a person who wants something changed can say it (`ahma doctor turn temp off`) without knowing which setting does it. The report is shown at once; the words are asked once the session's hub connection is healthy, because the answer arrives through the hub and a turn sent before the session subscribes would lose it. `fix <n>` opens that fix's confirmation instead (other words beginning "fix" are a question). The rules of `/doctor <question>` hold: the model can point at a fix, a setting or a command, never apply one. Without a terminal the report is printed with a line saying to ask in one; the words conflict with `--fix` and `--path`. Status: tests-pass (`cli`, `app`).
- **R-DOCTOR.13 — The close never contradicts the report.** Many findings have no fix doctor can apply: a harness's allow-list, a log's warnings, a hook in the wrong folder are the person's to change. A report that offers no fix **must** end with "Nothing to fix." only when it holds no warning and no problem; otherwise it **must** count them and say each one says what to change (`doctor::no_fix_close`, shared by `ahma doctor`, `/doctor` and `ahma_command doctor`). Field case, 0.23.3: a warning that an Antigravity allow-list auto-approved `sandbox_grant` was followed by "Nothing to fix.", which reads as all clear to a person and to a model alike. Status: tests-pass (`doctor`).
- **R-DOCTOR.14 — The doctor says where this machine's cryptography stands, and is silent about what is fine.** The advice of December 2026 (R-CRYPTO) reaches further than ahma's own code: the person's SSH client and keys and their Rust toolchain make connections ahma does not. `ahma doctor` **must** report each of the following only when there is something to say, with one line of why and the one command or line that fixes it, or a plain statement that there is nothing to do yet:
  - hosts listed in `tls.allow_tls12` (R-CRYPTO.5), with the command that clears the list;
  - `ssh` offering a classical key exchange ahead of a post-quantum one, or having none. `ssh -G` gives the order ssh would use; ssh takes the first algorithm on its list the server also has, so a classical one in front is used even with a server that offers a hybrid. Measured 2026-12-18 on macOS 27 (OpenSSH 10.6): the built-in order starts with `ecdh-sha2-nistp256`, and a connection to `github.com` negotiates it; with `KexAlgorithms ^mlkem768x25519-sha256,sntrup761x25519-sha512` it negotiates `mlkem768x25519-sha256`. The finding gives those two lines for `~/.ssh/config`, naming only algorithms this ssh has;
  - the type of every public key under `~/.ssh`, judged as the consent line judges it (R-CRED.12, one function): P-256 and RSA under 3072 bits are a warning with the command for a new key; Ed25519 is a note that says nothing needs doing; anything else is not mentioned. Only `.pub` files are read;
  - Cargo and rustup, whose downloads ahma does not make: no Cargo has post-quantum key exchange on macOS or Windows (cargo issues #17864 and #17857), elsewhere 1.89 is the first that does, and rustup before 1.29.4 (released 2026-12-14) does not prefer it (Rust Foundation, December 2026). A version a release fixes is a warning with the one command; where no release fixes it the finding is a note that says so rather than naming a command that changes nothing;
  - a stored local TLS certificate that still has a P-256 key (R-CRYPTO.6).

  These checks make no network connection. `ahma doctor --tls-probe` adds one that does: it completes a TLS handshake with each endpoint ahma is configured to use (where it looks for updates, and every model provider with an `https` URL), sends nothing else, and reports the version and key-exchange group each settled on, one line per endpoint: post-quantum, classical because the server offers nothing else, TLS 1.2, or no handshake and why. The flag takes no value, so the probe cannot be pointed at a host the person did not already configure, and it is not one of the arguments `ahma_command` passes for an agent (R-PROC.7). Observing the machine and judging what was observed are separate (`doctor::crypto::CryptoProbe`, `doctor::crypto::check`), as for R-DOCTOR.6, so the judging is tested with no `ssh`, `cargo` or network.

#### The question ladder (where a permission question is asked)

- **R-PERM.3**: **Surfaces are tried in a fixed order, and the harness is preferred**: when a permission question must be asked, ahma **must** try, in order:
  1. **The initiating MCP client (harness)**, via `elicitation/create` (R5.3.1) — *iff* it advertised `elicitation` at `initialize` **and** has not been demoted this session. The user is already looking at it, and it carries the context of the work that triggered the denial.
  2. **An attached ahma approval surface** (`ahma tui`, or `ahma web` under R-GUI), via its grant question (R-WEB.6 semantics: the modal renders over both chat and monitor modes; **Enter and Esc both deny**; the persist option names the settings file and the exact line).
  3. **Nobody can be asked → fail closed** (never open): the operation fails with the R5.4.7 `sandbox_denial` payload **and** a copy-pasteable remediation command (`ahma sandbox grant <path> --ro|--rw`). This rung works in every harness, including clients that render only tool-result text, and is the *only* rung guaranteed to exist.
- **R-PERM.3.1**: **Demotion is for broken surfaces, not for "no" answers or silence**: an elicitation **transport error or unreadable reply** demotes that client's elicitation channel for the rest of the session ("one strike"), and later questions skip to rung 2. ahma's own wait expiring is a dismissal, like the client's `cancel`: nobody answered in time, which is a person not looking, not a broken surface; no decision is recorded and the client is asked again next time. A **decline is an answer**: it resolves the question as Deny and the client stays trusted as an asking surface.
- **R-PERM.3.2**: **The user is told where the question went**: whenever a fallback occurs (rung 1 unavailable or demoted, or rung 2 absent), the resulting message **must** state that the preferred surface could not be asked.
- **R-PERM.3.3**: **Multiple live surfaces are coordinated, not raced**: when rungs 1 and 2 are both live for one question, the server owns the decision under one `decision_id` and applies R5.3.3 (first answer wins; the other surface is dismissed via `notifications/cancelled`).
- **R-PERM.3.4**: **One prompt body, every section, at every surface**: a scope-grant question **must** be rendered from one structure (`ahma_common::grant_prompt::render`) so the human reads the same complete question wherever it is asked; a prompt without *what for* is answered by reflex.
  - **Sections, in order**: who is asking (client, workspace, session); what was blocked (the command, the path the kernel named, the evidence line, whether the path is exact or read from output, how many times it has been asked); what the agent says it needs (its own words, labelled as its claim); the minimum that would work (read-only unless a write was refused); what a grant lets every later command in the workspace do; the risk class with its warnings and observed facts (names and counts, never file contents); and the settings row a saved answer writes — then the choices, deny first.
  - **The settings row is the answer's own**: the saving answers do not write the same row, so no surface may show one row as what every answer writes. `grant_prompt::settings_block` is the one source of the row for a given answer: `access` is that answer's, and a 24-hour answer has an `expires_at` line that says it ends 24 hours after the answer (the second is fixed only when the answer is given, so it is not shown as a number). Before an answer is chosen the section shows the row of the narrowest `always` answer that would work, names that answer, and says in one line how a wider or 24-hour answer differs; once a saving answer is chosen (R-PERM.3.5) it shows that answer's row alone. A test holds the row shown for each saving answer to the row `persist_grant` writes for it.
  - **Per surface**: the elicitation form sends the sections as its message and the choices as a titled single-select (`oneOf` const/title pairs, `deny` first, never a free-text box); the TUI modal, the hook's terminal text and the `sandbox_grant` result render the same body (a client that cannot show a prompt is told to relay it unchanged). Only the TUI shows key letters.
  - **Context is required**: the sender attaches what it knows (`GrantContext`), and a sender that knows nothing still yields a complete body saying "unknown", never a shorter one. Carrying the context is the notifier's **required** method (`ScopeGrantNotifier::notify_violation_with`), with no default, so no implementation can silently drop it. The terminal hook fills the same sections from what it knows (the harness its environment names, the harness session, its scopes and the command), with risk from the same function as the server's.
  - The full body is pinned by a golden fixture (`ahma_common/src/testdata/grant_prompt_full.txt`), so any change to what the human reads is a reviewed diff.
- **R-PERM.3.5**: **A surface never takes a grant before it can be read** (a pointer surface applies the same rule per tab, R-GUI.6): questions arriving while one is open wait in order and never replace it, so a key answers the question on screen. A question that takes the screen, first or after another left, ignores granting keys for its first moment (`GRANT_ARMING_DELAY`), however long it waited; deny keys act at once. A key that saves a grant to settings first shows the exact line that answer writes (its own access and, for a 24-hour lease, that it expires 24 hours after the answer; R-PERM.3.4), and a second press of the same key saves only after a frame has shown that whole settings section: the first press scrolls it into view, a different saving key pressed next shows its own line instead and needs its own second press, and on a terminal too small to show it the answer is refused with a hint, never taken unseen.
- **R-PERM.3.6**: **"Attached" means someone is watching**: rung 2 is used only while the hub reports at least one approval surface subscribed (`ahma web` subscribes only while a paired tab holds its stream open, R-GUI.8) (`HubMsg::Viewers`, sent to an instance when it registers and whenever the count changes; zero while the instance is disconnected). A hub connection alone is not a surface. With nobody watching, the question falls to rung 3 and is not left in flight.
- **R-PERM.3.7**: **A waiting question outlives the TUI that showed it, not the session that asked it**: the hub keeps every unanswered scope-grant and web-approval question, oldest first, and replays it to a TUI that subscribes later (a TUI that already holds it ignores the repeat). When the asking instance disconnects, the hub dismisses its waiting questions at every TUI. The hub cannot tell a reconnect from an exit, so each time an instance registers it asks again, oldest first, every question it put to the hub that is still unanswered; a re-registration (R-HUB.6, which every grant applied to the session triggers) or a hub restarted while the session lives loses none of them, and a question answered or closed meanwhile is not asked again.
- **R-PERM.3.8**: **One answer settles every waiting copy.** Agents in parallel hit the same wall at once — Claude Code runs subagents side by side — and a human asked the same question N times answers by reflex. So one answer **must** settle every copy waiting for it, within its reach (`scope_grant::answer_settles`): only in the **same workspace** (a yes in one repository is never a grant in another, and a question whose workspace is unknown is never settled for it); a grant settles the same path and everything under it, a read under a write; a no settles exactly the same path and access; a log-target question and a filesystem question for one path are different questions. Each copy is answered **at its own tier** (`once` per waiting command, `session` per waiting session, `lease`/`always` saved once). How each surface keeps it:
  - **Terminal hooks**: choosing the next question and recording it asked are **one locked step** (`harness_asks::ask_next`), so parallel hooks of one harness session raise one dialog; a yes saves the grant, which then covers the others' next commands.
  - **Hub**: an instance reports every answer with the question it answered (`ClientMsg::ScopeGrantResolved.answer`, from `GrantCoordinator`'s answered outbox, including answers given in the MCP client's own prompt). The hub sends the same answer to every waiting copy it settles, to the instance that raised each, under that copy's own `decision_id`, and withdraws them from every TUI. Answers given while no hub was connected are dropped, never forwarded later: a session answer must not settle a question its human did not see.
  - **TUI**: answering a question also answers the copies in its own queue at once, so a copy from an instance too old to report its answer does not stay waiting.
  - **A second asker** (`sandbox_grant`, `fetch_webpage`) for a question already in front of the human is told it is waiting and that its answer covers the whole session, never "not raised" or a refusal.
  - Grants that land at once from several sessions are all kept: every read-change-write of `settings.toml` holds one cross-process lock (`config::lock_settings_for_write`) and writes through its own temp file.
  - Not covered yet: agent-loop tool approvals (keyed by instance), and a copy still open at an MCP client's own elicitation prompt (only the client can close it).
- **R-PERM.3.10**: **A grant question's answers are always on screen, and the question on top is the one the keys answer.** A key-driven surface shows every answer and the deny default at any size down to 60×16: the answers sit in a footer that never scrolls or clips, each answer whole on its row. The body above scrolls (↑↓ j k, PgUp PgDn, g G, the mouse wheel), says how much is hidden and which keys show it, and keeps its indent when wrapped; the popup grows with its content up to the terminal less a margin. Scroll keys are not answer keys and answer nothing. With a filesystem and a web question open at once, the one drawn on top is the one keys go to (the filesystem question): drawn the other way, a key on the visible web question answered the hidden filesystem one. The same holds for every overlay: keys go to whatever is drawn on top, so a grant question over help or settings takes Esc (deny) and its answer keys before them. The drawing order and the key order are one list (`ahma_tui` `state::OVERLAYS_TOP_FIRST`), read by both: kept as two hand-written sequences they drifted, and with the trust question and a doctor fix open at once a `y` on the visible fix trusted the folder underneath (likewise the setup view, drawn over settings, while settings took the keys).
- **R-PERM.3.9**: **A question is not a wait.** A question raised because a command failed **must not** delay that command's result or hold the workspace (R2.7.1): the result goes back and the workspace passes to the next writer while the human reads the question (`grant_channel::raise_stderr_denial_question`). An approval applies live to the next command. Before this rule, a dialog nobody was looking at kept the failed operation "running" and every writer in the workspace queued behind it for up to the elicitation budget.
- **R-PERM.4**: **Ask at most once per `(subject, access)` per session**, across all surfaces and concurrent operations (R5.4.7, generalized). An answer settles what it covers and no more: a denial suppresses that `(subject, access)` for the life of the instance and **must not** re-prompt; a read-write grant also settles a later read, a read grant does not settle a later write, and a `once` grant settles nothing beyond its command. A path the session can already reach is not a question: `sandbox_grant` says it is already allowed. The one exception is an explicit user re-raise (R-PERM.7.1).
- **R-PERM.4.1**: **When an answer applies**: on the MCP server path, an offline filesystem grant, revoke or renewal (`ahma sandbox grant|revoke|renew` CLI or manual config edit) takes effect from the server's next command for its workspace (R5.4.6, R5.4.11): a running server re-reads the ledger file when it changes, at the start of a command, and brings its live scopes in line (a grant applies, a revoked or expired grant stops applying, a renewed lease applies again). A file it cannot read or parse leaves the grants in force unchanged until it can. A grant a human approves at a prompt raised by the broker, the TUI modal or `sandbox_grant` takes effect **immediately** for that session; at the `always` tier it is also persisted, at the `session` tier (`read-only-session` / `read-write-session` in the elicitation, `r` / `y` in the TUI) it is applied live, audited, and never written. On the **terminal hooks** path the sandbox is re-derived per command, so a grant takes effect on the next command with no restart, and the confirmation message **must** say which applies (R-PERM.9).
- **R-PERM.4.3**: **Every live widening passes the hard denylist**: the `session` tier never reaches `persist_grant`, so the denylist **must** also run where a live grant is applied (`Sandbox::add_live_grant`), and a request for a path it refuses **must never be raised as a question** at any surface (`GrantCoordinator::begin` returns nothing and logs why). A denial on a file directly under `$HOME` offers the *file*, never the directory, and a file inside a credential directory is refused outright like the directory. Everything inside the trees holding the OS's own programs (`/bin`, `/sbin`, `/usr` but not `/usr/local`, `/lib*`, `/boot`, `/System`, `/Library/Apple`; `C:\Windows`) is refused too (`scope_grant::system_program_tree`): every sandbox already reads and runs them, and a write there is never needed for a build. `/dev`, `/etc` and `/var` are not trees of programs and are refused only as exact directories, since a device or a serial port is a legitimate grant. A saved grant that is now refused is never applied, and `ahma doctor` offers to remove it. A prompt whose right answer is always "no" trains the reflex click.
- **R-PERM.4.4**: **The `session` tier reaches terminal hooks and native edits**: a session answer given at a harness prompt, the TUI modal, or `ahma sandbox grant --session` **must** be recorded under `runtime_dir()/session-grants/` (owner-only; one file per grant naming the workspace, the owning pid and the time) and honoured by `ahma hooks run-shell` and the edit guard for commands in that workspace until the owning process ends or 12 hours pass, whichever is first; it is never written to `settings.toml`. Every consumer (the hooked command's sandbox, the edit guard, the harness-ask checks, the TUI's question list) sees it as a `grant::ResolvedGrant` whose `GrantLife::Session` says it is one, read from the store it came from and never from a grant's text; a saved grant whose note happens to say "for this session only" is saved. A hooked command's sandbox keeps its session grants when it reloads a changed settings file (R-PERM.2), since that file does not hold them: they were once carried as records of the file's own kind, with a fabricated note, and a reload dropped them. `ahma sandbox list` shows the session grants in force.
- **R-PERM.4.5**: **A session has a prompt budget**: ahma raises at most five automatic grant questions per ten minutes per session (`GrantCoordinator::PROMPT_BUDGET`); past that nothing is raised, the agent's `sandbox_grant` result says the budget is spent and tells it to ask the human in conversation and continue with what it has, and the ask-once memo still applies. An explicit human re-raise (R-PERM.7.1) is not counted.

#### Sandbox profiles (no app-specific exceptions in code)

- **R-PERM.5**: **Toolchain carve-outs are shipped data, not compiled-in special cases**: the sandbox backends **must not** hard-code application or toolchain paths (`~/.cargo`, `~/.rustup`, `~/.nvm`, `~/.npm`, `~/.go`, the cargo package-cache write set). Each carve-out **must** be a declarative **profile** — a data file naming scopes, their access, and any `never` exclusions within them (e.g. cargo's `bin/`, `config.toml`, `credentials.toml`) — folded into the effective scope through the **same code path** as a user grant, with provenance `builtin-profile(<name>)`. A profile is a **pre-answered bundle of grant questions**, so it can be shipped, contributed, inspected and disabled.
  - Profiles **must** be visible in `ahma permissions list` and the R5.4 scope displays with their provenance, and individually disableable (`[sandbox] profiles`). Default is **opt-out**: builtin profiles ship enabled, visible and refusable.
  - Platform-invariant rules (`/usr`, `/bin`, `/etc` read/execute; device-path denials; credential-directory denials) are **not** profiles and stay in the backends. The test is *app-specific*, not *platform-specific*.
- **R-PERM.5.1**: **Every platform states what its kernel does not enforce**: a platform limitation is not a grant and cannot be a profile, so it **must** be disclosed on every R5.4 surface — startup banner, `ahma status`, TUI scope panel — in the honest register R7.5 requires. One function, `sandbox::profiles::platform_enforcement()`, returns the notes for the running platform (the §4 table): macOS reads (R6.2.2, compensated by R6.2.3), Windows in **both** directions while AppContainer is off (R6.3.9), and Linux's trust-handoff deny tier, bypassable from `run_terminal_command` (R6.1.7, R-HANDOFF.4). Each note **must** say what is not enforced *and* what to do instead. `notifications/sandbox/configured` carries the machine-readable form as `reads_unrestricted`, `writes_unrestricted` and `platform_notes`, add-only per R24.5.
- **R-PERM.5.2**: **A profile's cost is disclosed with the profile**: wherever a profile is listed, a profile that grants `rw` on a path shared across every project on the machine **must** show its cross-project consequence and its opt-out (R-HANDOFF.8); a grant whose consequence is invisible is not meaningfully refusable.
- **R-PERM.5.3**: **A profile declares hostnames, not only paths**: a toolchain carve-out that grants `~/.cargo` but not `index.crates.io` breaks `cargo build` the moment `--restrict-network` is on. A profile **must** therefore be able to declare the hosts its toolchain needs, each with a mandatory human-readable `reason`, resolved through the same shipped-data path as its scopes.
  - The reachable set is the **union** of the operator's `[network] allow` and the enabled profiles' hosts; neither suppresses the other.
  - Host grants **must** be refusable **independently of path grants**: `[network] profile_hosts = false` drops all profile-contributed hosts while keeping the filesystem carve-outs, and `[network] deny_profile_hosts` does it per profile.
  - A **shipped** profile **must not** declare `*`; that is meaningful only as an operator's explicit choice in `[network] allow`.
  - Network restriction stays **opt-in** (`[network] restrict` defaults to `false`); profile hosts make it usable when chosen.
- **R-PERM.5.4**: **Every reachable host names its grantor**: wherever the effective allowlist is displayed — startup disclosure, `ahma permissions list` — each host **must** carry the source that granted it (`builtin-profile(<name>)` or `[network] allow`) and, for a profile host, the profile's reason, so an operator can find the single line that removes it (R-PERM.5.2 applied to egress).
- **R-PERM.5.5**: **A profile may set variables, never over yours**: a profile may declare environment variables (`[[env]]`: name, value, mandatory `reason`) set on every sandboxed command, with `${WORKSPACE}` and `${WORKSPACE_PORT}` (a port in 20000–59999 derived from the workspace path by a fixed hash, so it survives upgrades) besides the environment. A variable already in the environment **must not** be overridden: the user's choice wins. A profile may say when its variables apply (`[[when]]`: any one of an environment variable or file containing a string; `[[unless]]`: none of them), so a variable for one tool is set only where that tool is in use: the `sccache` profile applies where the compiler wrapper names sccache. It overrides a cache location in sccache's own config file on purpose, because a server started inside the sandbox can write only the workspace. Each variable **must** be shown with its value and reason wherever the profile is listed (R-PERM.5.2), and goes when the profile is disabled. A variable marked `cache_dir = true` names a cache directory: before a command runs, ahma creates it (only inside the workspace) with a `.gitignore` of `*` and a `CACHEDIR.TAG`, so a cache never shows up as project content or in a backup, whatever the repository's own ignore rules. The motivating case is `sccache`: a compile-cache server started by a sandboxed build can write only that checkout, so one shared server breaks every other checkout (R-DOCTOR.7). The `sccache` profile gives each workspace its own cache and port, so a server born confined only ever serves the checkout it can write; such a server is confined by design and is neither restarted nor reported as a problem.
- **R-PERM.5.6**: **A rule may open a folder itself, not what is in it.** A profile rule of `kind = "folder"` makes the folder writable as an entry — on macOS a Seatbelt `literal` write — so a tool's `access(W_OK)` / `File.canWrite` check on it passes, while a new file inside it, or an existing one with no rule of its own, stays refused. Landlock cannot express it (a directory rule reaches everything beneath) and does not gate `access(2)`, so there the rule is skipped. A folder rule counts as covering only its own path when deny-write invariants are checked. The `android` profile uses it for `~/.android`, with `debug.keystore` and `debug.keystore.lock` writable beside it and the adb key pair read-only. Field case: AGP's `validateSigningDebug` checks `~/.android` is writable and locks `debug.keystore.lock` on **every** debug build that uses the default keystore, before it looks for the keystore; with only the keystore writable, every sandboxed debug build failed with "Unable to create debug keystore in ~/.android because it is not writable", ahma printed nothing, and the agent told the human to build outside the sandbox — which would not have fixed the next build either.

#### Hooks gating

- **R-PERM.6**: **Hooks are enabled per client, gated on the ladder — not on perfect classification**: `ahma setup` **must** enable hooks for a client only once it satisfies:
  1. **The loop closes in that client**: a denial round-trips deny → question (on whichever rung applies) → grant → the *next* command succeeds (R-PERM.4.1).
  2. **The fail-closed message is legible in that client**: the R-PERM.3 rung-3 message is surfaced where the user will see it — never *only* as a bare `Operation not permitted` line inside a build log.
  3. **Nested sandboxes defer only on kernel proof**: inside a host whose sandbox genuinely confines the command, the kernel refuses to nest ahma's profile and `run-shell` defers with a disclosure (R7.2, R7.6); a host *marker* alone never makes a hook stand down.
- **R-PERM.6.1**: A hook denial has no MCP session of its own. Rung 1 is available **only** when a live MCP session for the same workspace can be asked; otherwise the ladder starts at rung 2 (attached TUI) and falls to rung 3 (a remediation block printed to the terminal the command ran in, *after* the command's own output, so it is not lost in scrollback).

#### Making the question findable

- **R-PERM.7**: **A denial is a first-class, visible event**, not just an error string: every denial **must** appear in the operation stream with the operation identity of the command that caused it (R24.7), so it is visible in the TUI monitor and chat views and in replay after late attach.
- **R-PERM.7.1**: **A denied operation is selectable and re-raisable**: in the TUI, selecting a denied operation and confirming **must** re-raise the grant question through the same broker, with the same preview. As an explicit human action it bypasses the R-PERM.4 ask-once memo.
  - *Implementation*: the denial travels the hub wire on `OpFinished.denial` (`{path, access}`, add-only per R24.5; `status` stays `"Failed"` for pre-upgrade readers); the TUI promotes it to `OpStatus::Denied` and renders `denied: <path> · [a] ask`; `a` sends `ClientMsg::ReRaiseScopeGrant`, which the hub routes to the owning instance, where `GrantCoordinator::reopen` clears the ask-once memo for that `(path, access)` and raises a normal `ScopeGrantRequested` — same broker, modal and persistence path.

#### The advisor (a model recommends; it never answers)

- **R-PERM.8**: **A model may recommend an answer to a grant question, and never give one.** Only the model selected in the surface that shows the question advises; a sampling-based advisor (the asking client's own model over MCP sampling) is out of scope, because the asking agent's model judging its own request is circular. The prompt **may** carry one labelled line: `advisor: <deny|once|session|always> · <access> — <reasons> (confidence N%)`. The rules:
  1. The advisor sees the request **minus the agent's claim** — who asked, what the kernel refused, the command line, the observed facts about the target (names and counts, never file contents), the risk class — and never the agent's transcript, because a judge shown the actor's own summary approves most of what it is shown.
  2. It **never** changes the pre-selected default (deny), never answers, and runs only after the hard denylist (R-PERM.4.3).
  3. It is time-boxed (`[permissions] advisor_timeout_secs`, default 6) and fail-quiet — the prompt is complete without it.
  4. Path names and command lines are declared untrusted in its instructions.
  5. Every answer records the advice and whether it was followed in the audit line (`advice`, `advice_followed`), which makes rubber-stamping measurable (R-DOCTOR.8).
  6. Its tier guidance is the policy's: `once` for a single command outside the project, `session` for caches and build outputs, `always` only for a path asked in two or more sessions and read-only unless a write was refused.

  `[permissions] advisor = false` turns it off. The provider is pluggable (`ahma_core::advisor::advise` takes any client).

#### What the human is told

- **R-PERM.9**: **Every user-facing permission message leads with whether the user must do anything.** The first line after a grant, a denial or a disclosure **must** be one of `Nothing more to do…`, `One thing to do: <the exact command or key>…`, or `Blocked until <who> <does what>…`, computed from the surface it is printed on (terminal hooks and the edit guard re-read grants per command; a running MCP session, until it watches the ledger, needs its connection restarted or the prompt it raised answered) — never hedged with "may" or "the next time a server starts", and never two answers in one message. When the user must act, the message names the exact action — the full command to paste, or the key to press and where — never "restart your IDE" or "grant it in the TUI".
- **R-PERM.9.1**: **A refusal is reported once, in proportion.** A terminal-hook command that failed with a refusal outside the workspace gets the full prompt body once (it was printed twice: to stderr and again as the returned error), led by what was refused rather than "blocked", since the command may have failed for another reason. A command that **succeeded** although one of its accesses was refused (a lock-holder file, a cache it can do without) gets one line: what was refused and the `ahma sandbox grant` that would allow it. That line **must** recognise every refusal wording the failure path does — one list, `denial_scan::refusal_access`, so the two cannot drift (cargo-deny's "…lock on a read-only path" was known to one and not the other). When the command line ends in an output filter (`… | tail`, `… | grep`), the line **must** say the pipe hid the failure and that re-running without it arms the dialog (R-PERM.10): the filter's exit status became the command's, so a refusal that broke the tool looked like success.
- **R-PERM.10**: **A hooked command refused a path asks before it runs again, in the harness's own dialog.** A terminal-hook command cannot be asked mid-run (the hook answered before it started, and the kernel policy is fixed at spawn), so its out-of-scope refusal — at runtime, or of a path rejected before the command started — **in a command that failed** is recorded per workspace with a digest of the command (its surrounding whitespace trimmed), owner-only under the runtime directory, outside every scope. When the same command — or, per R-PERM.10.1, one running the same program — is run again in that workspace from a harness whose hook contract has `ask` (Claude Code), it is answered `ask` (a hook input carrying no session id, under `session_id` or `sessionId`, counts as one shared harness session for rule (a)); a different command is never held for it, so a "no" stops only the retry it was about (a refusal recorded without a digest, by an older ahma, is asked before any command), with the dialog text naming the directory, the refused paths it covers, what yes and no mean, and the `ahma sandbox revoke` that undoes a yes. A yes runs the sandboxed command carrying a one-use token, valid for one hour and for that exact command, which applies a session grant bound to the harness process and the workspace before the sandbox is built (so this command has it), and persists the grant only if that run shows it helped (R-PERM.10.1, R-PERM.10.3). Rules: (a) **one question per directory per harness session**, whatever the answer, so a no is remembered without the harness reporting it; (b) refusals with a common parent become **one** question when widening to the parent is safe: never home or above, never a folder many tools share (`~/.cache`, `~/.config`, `~/.local`, `~/Library`, `~/Library/Caches`, `~/Library/Application Support`, …) or one containing it, never a folder containing a credential directory, never a folder of projects (two or more git repositories), never a parent of the workspace, and never what the denylist refuses; (c) a path a live grant already covers is not asked, and "covers" is the sandbox's own rule for which grants apply to the workspace (`scope_grant::grant_applies`, through `harness_asks::grant_covers`): the question was once decided by a narrower rule, so a grant made for a folder inside the workspace, or for the repository holding a worktree, was enforced and still asked about; (d) a command the agent wrote with an approval token is refused, so a token can never approve its own question; (e) **the TUI lists these questions** in its grant queue beside the hub's (R-PERM.3.7), so the human can answer before the dialog appears. It reads the records itself (it runs as the human, outside every sandbox; the hook that records a refusal has no hub connection), throttled to every two seconds, and lists a question while no grant covers it, no dialog has asked it for that harness process, no surface has answered it, and that harness process is alive. The body is the shared one (R-PERM.3.4, `GrantReason::HarnessRefusal`) and R-PERM.3.5 applies. It offers deny, session (a session grant bound to the harness process and the workspace), 24 hours and always (written through `persist_grant`, bound to the workspace); no once, since nothing would spend it. The TUI applies the answer itself and records it as answered for that harness process, so the dialog never asks it as well; a later harness session that is refused again is asked again, as in (a). A question that stops waiting (asked in the dialog, covered, answered in another TUI, its harness gone) is withdrawn from the TUI. A refusal in a command that **succeeded** (one it shrugged off: an optional cache, a lock or history file) is never recorded: it is said in one line after the output, naming the grant that would allow it, and no dialog asks. Field case: Apple's `python3`, refused its bytecode cache and fine without it, raised a dialog on the next run for a folder nothing needed; a question about a refusal that cost nothing is answered again and again for no gain, and nudges the human toward granting a code-bearing cache that later runs unsandboxed.
- **R-PERM.10.1**: **One question per tool, answered once.** Field case: `xcodebuild` and SwiftPM were refused for weeks and no dialog ever appeared, because (1) the question waited for a byte-identical re-run, and an agent always changes the command before retrying — a flag, a `cd`, a pipe; (2) it offered the deepest refused directory (`/Volumes/T7/caches/swiftpm/manifests/ManifestLoading`), so the next file elsewhere in that cache was refused again; and (3) a yes lasted one session, so every new session asked again. Therefore: a refusal records the programs its command ran (`harness_asks::command_programs`: the first word of each shell segment past assignments, wrappers and navigation such as `cd`/`echo`/`ls`; quotes keep a path with spaces one word, and heredoc bodies, comments and a program held in a variable (`"$CH"`) name nothing, since they run nothing nameable — a script written with a heredoc that merely mentions Chrome's path once raised the Chrome question), and a later command running one of them is asked too; when the refusal names the program refused (the kernel record's process, `Sandbox: cp(42) deny(1) …`, or the tool's own `cp: <path>: …` prefix, `DenialHit::program`) and the command ran that program by name, the refusal is charged to that program alone (`harness_asks::refused_programs`), while a program the command did not name (a child: `make` running `cp`, `xcodebuild` running `swift-build`) leaves every program of the line, so the question is never lost (field case 2026-11-26: `cp` was refused `~/.local/bin` in `cargo build … && cp … && codesign …`, the refusal was charged to `cargo` too, and the next, unrelated `cargo nextest run` raised the dialog); the directory offered is the tool's own folder (`harness_asks::tool_root`: under a per-user shared folder of rule (b), the deepest such folder's direct child — `~/Library/Caches/com.apple.python`, `~/.cache/<tool>` — whatever lies beneath it, since a tool may mirror arbitrary paths there (Python's bytecode cache mirrors the script's path, so a script in `/private/tmp` once offered `…/com.apple.python/private/tmp/claude-501`); elsewhere the widest ancestor whose every step passes rule (b), which additionally refuses a volume root, the system temp directories, a folder named like a shared container — `cache`, `caches`, `tmp`, … — and `~/Library/Developer` and its `Xcode`; the toolchain homes `~/.cargo` and `~/.rustup` count as per-user shared folders, since they hold several tools' folders beside files the rust profile marks never writable, so a refusal of cargo-deny's advisory-DB lock offers `~/.cargo/advisory-dbs`, never all of `~/.cargo`); and a yes that the run shows helped persists the grant through `persist_grant`, bound per R5.4.11.1 (R-PERM.10.3), with the dialog saying it is kept only if it fixes the run and naming the `ahma sandbox revoke` that undoes it. None of this is tool-specific: the same rules serve a toolchain ahma has never seen.
- **R-PERM.10.2**: **The dialog is a few plain sentences about the command that will run.** The reason text names who was refused (the program, from R-PERM.10.1's record; "a command here" for an older record), what (`writing ~/Library/…`, home as `~`), what a yes allows and for whom (the workspace by its folder name, or every workspace under a shared binding, R5.4.11.1), how to undo it, and what a no means; a risk note only when the risk is HIGH. The evidence, the tiers and the refused-path list belong in the agent's result and `ahma explain`, never the dialog. The escape dialog (R-ESCAPE.2) gives the refusal's first sentence and says a yes runs this one command with the human's own full access. The command shown is the command that will run, as the agent wrote it: on POSIX shells the ask form is one line of ahma's ending `--command-stdin <<'AHMA_CMD_<8 hex>'`, the command verbatim, and the closing word (chosen so no line of the command equals it); `run-shell --command-stdin` reads it back exactly (one trailing newline dropped), and the command then sees the end of stdin, as under the harness (Claude Code gives a Bash call `/dev/null`, measured on 2.1.319). Field case: the dialog showed the wrapper's own quoted argv with the command re-quoted inside it and a paragraph beneath, and the human approved a grant on a folder that did not exist.
- **R-PERM.10.3**: **A grant earns its place: a yes is a trial, remembered only if the run shows it helped.** The approved run gets a session grant (so it, and the rest of the session, has it); when it ends, `run-shell` judges it (`harness_ask::trial_verdict`). **Kept** — persisted as R-PERM.10.1 says (never for another repository, R-PERM.11), and the run's stderr says so with the revoke command, which names `--workspace` so it works from any directory — when the run succeeded, or failed past the refusal: not refused under that folder again, not unrunnable (R6.2.13, R-ESCAPE), the folder exists (it was there, or the run made it), **and the run used it**: for a write grant, something under the folder, or the folder itself, was written during the run (`harness_ask::folder_written_since`: a modified time at or after the run's start, less two seconds for coarse volumes; a file removed counts through its folder's time; at most 20 000 entries are looked at, and past that nothing is shown); for a read grant, which leaves no trace, the approved command ran a program the refusal was charged to. **Withdrawn** — the session grant removed, nothing saved, and stderr saying why — when the same folder was refused again, the command cannot run in any sandbox, or nothing exists there. A run that did not use the folder, or was stopped by a time limit, decides nothing: the session grant stays, nothing is saved, and stderr says why and names the `ahma sandbox grant` that would keep it. A write grant on a path whose contents run later as the human, outside the sandbox (`scope_grant::runs_later`: a folder on `PATH` or one holding it, a git hook, a shell start-up file, a login item, R-HANDOFF.1), is never persisted by a dialog's yes, even when the run used it: the session grant stays, and stderr names the `ahma sandbox grant <dir> --workspace <ws>` a human types to keep it. Field case 2026-11-26: a yes before an unrelated `cargo nextest run` (R-PERM.10.1) saved a write grant on `~/.local/bin` because the tests passed, though they never touched it. `ahma sandbox list` marks a saved grant on a path where nothing exists, with the revoke that removes it (`ahma doctor` offers the same); ahma never deletes a saved grant on its own. Field case: a yes saved a grant on `/Applications/Google`, a folder that does not exist, for a program that could not run in any sandbox; it changed nothing and stayed in settings.toml, garbage the human then had to find and remove by hand.
- **R-PERM.11**: **Another repository is asked about early, and never granted for good by a dialog.** "Another repository" is the root of the git repository a path lies in (the nearest `.git`, never `$HOME` itself) when that is not the workspace's own: not inside the workspace, not the repository holding it, not another worktree of it (`scope_grant::other_repository`, the one rule every surface asks). Field case, 2026-11-13: a task meant for `neubit4` was typed into the terminal of the session in `ahma`. Reads are open, so the agent worked there for many minutes before its first write was refused; by then the owner had moved on, said yes to the dialog, and the yes was saved as "commands in this workspace may write neubit4 from now on". Therefore: (a) in a harness whose hook contract has `ask` (Claude Code), a command that works in another repository is answered `ask`: one that moves into it (a `cd` target, a `-C` argument), read or write, or one that names a folder in it (an absolute or `~` path: `harness_asks::command_folders`) and may write. A `cd` counts wherever its command starts, behind an assignment or a loop or conditional keyword too (`X=1 cd <repo>`, `if cd <repo>; then …`), and a `cd` whose target cannot be read (`cd $r`, `cd -`) counts as moving into every folder the line names. A line that can only look (`lane::only_looks`) and that names the repository as a plain argument (`ls <repo>/data`, `grep -r x <repo>/src | head`) is a lookup, not work there. "Can only look" is narrower than the read-only lane of R2.7.4, which may admit a program able to write through its own arguments because the kernel refuses the write there; a line let past a question has no such net, so `sort -o`, a `sed` that does more than print numbered lines (`sed -n 20,50p f` only looks; `-i`, `-f`, `w`, `e`, `r`, a regex address or `$` still ask: `lane::sed_only_prints`; field case 2026-11-27, a subagent's `sed -n 20,50p ~/.zshenv; …; ls -ld <repo>` stopped the owner with a dialog), `awk`, `uniq <in> <out>`, `env <program>`, `cargo <subcommand> --version` (a repository's `.cargo/config.toml` can alias it to anything), a `gh` command that changes GitHub (`gh run rerun`, which takes no lease but is no lookup) and any command under an assignment (`LD_PRELOAD=… ls`) still ask, as does a line ahma cannot read as plain words (a Windows path written with `\`). A lookup runs: the first one of a harness session carries one line, to the agent and the human, naming both repositories and saying that moving in or writing asks (`harness_ask::repo_read_note`). Field case, 2026-11-18: three checkouts of one project read each other's experiment output, and a dialog for every `ls` in every session was answered by reflex, which is the habit a dialog must not teach (R-DOCTOR.8). The dialog is a few plain sentences naming both repositories **by path** (two clones of one remote are different repositories and are often both called `neubit4`; field case 2026-11-15) and the wrong terminal, ending with the one command that stops the asking for reads, `ahma sandbox grant <repo> --read-only --workspace <ws>` (`harness_ask::repo_grant_command`, quoted for a path with a space), and a one-use token as in R-PERM.10; the line printed after a yes names the same command; every such command asks until one is approved, and a yes is remembered for that harness session only and grants nothing (`take_repo_approved`). Not asked: a repository a human granted this workspace (any grant not made by the dialog's yes, saved or for the session: `grant::GrantedBy::is_deliberate` reads the mark, and a session grant carries its maker as made, not wrapped as `session grant (harness dialog)`, the spelling a dialog's session grant once slipped past as a human's), and one under a hidden folder of home (a tool's cache, `~/.cargo/git/checkouts/…`). (b) A trial into another repository is never persisted: the session grant stays, and stderr names the `ahma sandbox grant <repo> --workspace <ws>` a human types to keep it. (c) `binding_for` never shares such a grant through a folder holding several checkouts. (d) `ahma sandbox revoke` also ends the session grants of that folder and workspace. (e) A saved grant into another repository made by the dialog (`granted_by = "harness dialog"`, `GRANTED_BY_HARNESS_DIALOG`, read through `GrantedBy`) was never confirmed by a human: `ahma doctor` reports it as a warning with a revoke as its fix and the grant command as the way to keep it; a human's `ahma sandbox grant` of the same folder replaces the mark, and a confirmed grant is one line of information, never a question. The confirmation lives on the user's own grant record, never in a repository's committed settings (R-CFG2.2). (f) Every grant-risk summary says "in another repository" (`collect_grant_warnings`).

### R-GUI: The browser as a second approval surface (`ahma web`)

A browser tab is a surface that is not the terminal: it is reached over a socket on this machine, not typed at a keyboard the human is holding, and what it is trusted with is less. These rules bind any surface like it; the listener and the page that implement them are specified with the command that ships them. They extend R-PERM.3's "attached ahma TUI" to an attached approval surface of either kind.

- **R-GUI.1 — Loopback only, and no address to choose.** The server listens on `127.0.0.1` and, where the machine has one, `[::1]`, on one port (`localhost` can resolve to either family, so both are served), and on nothing else; there is no flag to widen it. A port that is taken is an error, not a quiet move to another one. A peer that is not loopback is refused before anything is read. Reaching it from another machine is an SSH port-forward to loopback, which keeps the person's own authentication in front of it. The command needs a terminal or a clipboard to hand over the code (R-GUI.2), `--foreground` a terminal, and each says so when it has none.
- **R-GUI.2 — A code only the human who started it was given, and a token that never leaves memory.** A tab is paired by an 8-character code written to the controlling terminal (`/dev/tty`: never stdout, a log, argv, an environment variable or a file) and, unless `--no-copy`, to the clipboard, so a process that can read the server's output or the filesystem cannot pair. A background server hands its first code to its launcher over a pipe only the two of them hold (R-GUI.12). The code is single use and good for two minutes; five wrong tries retire it. The clipboard is readable by other programs, so where the code went there: ahma's macOS sandbox denies the pasteboard to every command it runs (R6.2.15); the code is cleared from the clipboard once used and when the server stops, only while the clipboard still holds it; and a second use of a spent code — the human's paste arriving after someone else's — revokes every tab and stops the server, with a message that says why and names `--no-copy`. On Linux and Windows ahma's sandbox cannot keep a command from the clipboard, and the documentation says so. Fifteen wrong tries lock pairing: at an attached terminal until Enter is pressed there, and in the background by stopping the server, as an expired code also does, since no one could be shown a new one. At most four tabs are paired at once. A successful pairing returns a per-tab bearer token of 256 random bits that the page holds in memory only (no URL, cookie, web storage or log) and the server compares in constant time. A reload pairs again; a short grace lets one tab reconnect its stream without a new code.
- **R-GUI.3 — Same origin, by name, before any credential.** Every request passes one guard before the token is looked at: the peer is loopback; `Host` is one of this server's own names (`127.0.0.1`, `localhost`, `[::1]`, any port), which defeats DNS rebinding; `Origin`, when present, equals the request's own origin exactly (a loopback origin of another port is a server the agent may have started, and is refused); `Sec-Fetch-Site`, when present, is `same-origin` or `none`; the method is `GET`, `POST` or `HEAD`. There are no CORS headers. A refusal carries a typed reason and the headers of R-GUI.4, and nothing of the page.
- **R-GUI.4 — The page can run only its own files.** Every response, refusals included, carries a fixed policy: a CSP of `default-src 'none'` with script, style, connect and image sources `'self'` only, `frame-ancestors 'none'`, `base-uri 'none'`, `form-action 'none'` and `require-trusted-types-for 'script'`, and `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, `Cache-Control: no-store`. Inline script and inline event handlers cannot run.
- **R-GUI.5 — Nothing from outside is markup.** What an agent, a tool or a file sends — chat text, command lines, paths, tool output — reaches the page as data. Markdown is parsed in Rust into a tree of blocks and spans, never HTML; control and bidirectional-override characters in anything shown (a path or a command above all) are escaped in the server, so a name cannot lie about what it is; a link is inert text with its address visible; an image is never fetched. The page builds nodes with `textContent` and never uses `innerHTML`, `eval` or their kin (`scripts/check-gui-web.sh`). The wire carries only an allow-listed set of intents (`deny_unknown_fields`); R-GUI.9 is what that set leaves out.
- **R-GUI.6 — A surface never takes a grant before it was shown.** R-PERM.3.5 applies to a surface that is not a terminal as to one that is, and a surface that reports presentation holds it to the report: the arming delay does not start when a question arrives but when a surface says it is on screen, in a document the human can see and read (visible and focused), and a question no surface has shown cannot be granted however long it waited. A second surface that never showed it cannot answer it because a first did. A saved answer is taken only after a surface reported the exact line it writes on screen. Denying is always taken, and Enter and Esc deny. The rules live once, in `ahma_tui::controller`, and every surface calls them; none re-implements them.
- **R-GUI.7 — Its own name.** A decision or a setting changed from a browser is audited under the surface `web` (R-CFG10.5; `gui`, what it sent before the rename, is read as `web`), and from ahma's own window under `desktop`, carried on the answer to the instance that records it. An answer with no surface came from the TUI; a surface the receiver does not know is recorded as `unknown`, never trusted into the record. Who approved is its own type, `ahma_common::approver::ApproverSurface`, not the surface a session runs on (`hub::Surface`, R-GUI.9), though today every session surface is one; every writer of an audit record takes it, so a record's `surface` is one of `tui`, `web`, `desktop`, `harness` (the agent's own prompt: an MCP elicitation, or the terminal hook's dialog), `cli`, `doctor` or `doctor: <detail>`, `egress-proxy`, `fetch_webpage`, `mcp:<tool>` (`mcp:network_grant`, `mcp:logs_approve`) and `unknown`. A name once written never changes spelling, and a reader takes any string: an old record may hold one. An answer given in the agent's own prompt is recorded as `harness` everywhere, in the copies it settles in other sessions too (R-PERM.3.8): it travels to the hub as `harness`, and the receiver accepts that name. The egress questions of `fetch_webpage`, the egress proxy and `network_grant` are still recorded under the name of what asked. A new kind of approver (an extension, say) is one more variant, not a change at every writer.
- **R-GUI.8 — A subscriber, and only while watched.** A browser session never binds the hub (R-HUB.9) and holds its hub subscription only while a tab has its stream open (with a short grace for a reload). The subscription counts as an attached human (R-PERM.3.6): held with nobody watching, it would send questions to a surface no one reads.
- **R-GUI.9 — What it does not offer.** A browser session is one a tab paired with; ahma's own window is not one, and what it may do is R-DESK.4. A browser session cannot: run a command in the host shell (`!`, `/mcp add stdio`; only what a human types in a terminal or in ahma's own window may, R24.14, R-DESK.4), give an answer that writes settings or outlives the session (`always`, a lease, always-allow for a tool), change a setting or apply a proposal, or run a slash command it is not named for. Each is refused where the text is parsed, by the controller, not by what a page shows; the list of commands is an allow-list, so a command added to the TUI later is closed to the browser until someone opens it. One command that starts programs outside the sandbox does run there, by decision and by name: `/mcp refresh`, which asks each MCP server the session knows for its tools again and so starts again the stdio servers already configured. Those are the programs a session starts when it begins, so a tab that can open a session gains nothing by it; the command takes no argument and can name no new program, and every other form of `/mcp` stays refused (a rule may open only the forms of a command it names, `CommandRule::only_first_arg`, so a form added later is closed). A test names every command above the workspace that a browser session runs; that list is this one command. A refusal says why that command is not run here and where it is done (`ahma tui`), in words kept beside the allow-list (`ahma_gui::policy::REFUSED`), which explain a refusal and never decide one: a form that only reads (`/mcp list`) is not told it writes, a command ahma does not know is answered as unknown, not as refused. An Agent Skill typed as `/<name>` runs, as in the terminal (R-SK8), wherever `/skill <name>` runs it. The bare name reaches the skill runner and nothing else, and only when the session has decided no command of that name (it neither runs a form of it nor has a reason for refusing it): a refused command is refused whatever skills exist, and a built-in the session was never given is not run by typing it. The page's command menu, opened by typing `/` or by its **Commands** button, lists every command in the one command table (`ahma_tui/SPEC.md` R-UI.7, projected by `ahma_gui::project::commands`), a refused one disabled with that same reason beside it, never left out: a menu that hides a command teaches nobody that it exists or where it is done. Before anything is typed to narrow it, the menu is grouped by the table's categories, shows each command once by its title, and leaves out other spellings of the same command. Opened by the button it does not need the message box: choosing a command that needs nothing more sends it and leaves a message being written untouched, and one that needs an argument is put in the box to finish only when the box is empty or already holds a command. A choice there is sent, so it has to be meant: no row is highlighted until an arrow key moves to one or a row is clicked, Enter with no row runs nothing (and never sends the message in the box), and Tab never chooses. Opened by typing, choosing only puts text in the message box. A command that opens a dialog in the terminal (`/help`, `/intro`, `/scope`, `/model`, `/provider`, and `/connect` in ahma's own window, R-DESK.4) opens one in the page too, sent as data (`ahma_gui::project::dialog`) and closed or chosen in by name (`close_dialog`, `choose_in_dialog`), so each shows in the page what it opened; a command that only moves the terminal's panes (`/tasks`, `/chat`, `/log`) is refused, saying where the page already shows the thing, because run there it changed nothing a human could see; a row chosen must be one the picker offered, and an answer meant for a dialog that has gone is stale. `/help` and `/intro` there are the page's own text (`ahma_gui::guide`), not the terminal's: they name no key the page lacks, and a command they name runs in a browser session or is named with where it is run. `/scope` shows every root in full. A model chosen in a browser session is used in the workspace and is **not** written to `~/.ahma/settings.toml`: choosing a model changes no setting there either.
- **R-GUI.10 — No third-party code in the page or its build.** The page is first-party TypeScript with no framework, bundler, runtime package, external font or external asset. `typescript` is the one development dependency, pinned exactly and holding no transitive packages (CI asserts the lockfile has one); the source uses only erasable syntax, so the emitted JavaScript is the source with its types removed. The compiled files are committed and embedded in the binary: `cargo build` never runs Node, and CI fails when the committed files differ from a fresh compile. Logic belongs in the server; the page decodes, draws and reports what it showed (R-GUI.6).
- **R-GUI.11 — Said plainly.** `ahma web` is experimental. On every start it prints the address, where the code is (the terminal, and the clipboard unless `--no-copy`), and that the browser and its extensions are inside what is trusted: an extension that can inject into the page can do what the page can. Documented limits: Windows has no filesystem boundary yet (R6.3), so nothing there keeps a sandboxed command from the hub's token (R-HUB.13) or the clipboard. A terminal and a browser with turns in flight at once each read their own reply (R-HUB.15). `ahma gui`, its old name, says what it became.
- **R-GUI.12 — It returns to the prompt, and a server nobody uses stops.** A plain `ahma web` checks the scope and makes sure the hub is up where its warnings can be read, then starts the same command again as a background server, detached from the terminal (its own process group; on Windows a detached process), and waits for that server's one line on standard output: its address and first code. It then copies the code, prints both, opens the browser and exits; standard output is never written again. `--foreground` keeps the server attached to the terminal instead. Any server stops once no tab has had its event stream open for `--idle-timeout` (default 60 seconds; `0` never), counted from the start until a tab first pairs, and on SIGTERM; stopping ends every stream with `bye` and closes its hub MCP session, so the hub ends that session's worker at once.
- **R-GUI.13 — What ahma can call is on the page.** The page has a Tools panel that lists ahma's own tools and each configured external MCP server: its name, whether it is on, how it is reached, and the tools found on it with what each does. Closed, it still says in one line whether the model is given ahma's tools, how many of its own there are and how many servers are on. It is a view: nothing in it changes a server, and changing one stays where R-GUI.9 puts it. It lists what the session last learned: when it started, and again after `/mcp refresh` (R-GUI.9), which asks the servers the session knows and starts one that was not running. A server added or removed since the session started is listed when the session is started again. A server's configuration can hold a credential (an API key among a stdio server's arguments, a token in a URL's path, query or user name), so the panel names an HTTP server by its scheme and host and a stdio server by the file name of its program (what follows the last separator of its command, which is one path; a command that reads as a command line, with an option or an assignment in it, is named only as a program), and nothing else of either is sent to the page. A tool's name and description are the server's own text: they reach the page as data (R-GUI.5), the description cut to its first line. A tool is marked *always allowed here* when the saved answers let a call to it in this folder run without a question (an "always allow" saved for the folder, or a trusted folder that covers the tool), and *not allowed by policy* when team policy forbids it (R-POLICY.2), which wins over a saved answer. The mark is what the session last read: when it started, when it found its tools, when it sent a message, and when an answer was saved or forgotten in it. Saved answers are a file, so they are never read while projecting. The mark decides nothing: each call is checked when it is made, by the same rule. An unmarked tool makes no claim, because whether a call to it asks depends on who runs the turn and where: the marks are for the folder the session was started in, and a window working in another folder (a sub-folder, another project) has its own saved answers, which an "always allow" given to it adds to and which are not shown. `/tools` prints the same tools with the same marks in the conversation, on every surface, and reads the saved answers again first: it is how a mark is brought up to date after another session saved or took back an answer. `/mcp list`, which prints the same servers in full in a terminal, is answered in a browser session by saying where the page shows them. The panel's last group is the Agent Skills the session found (R-SK8): each by the line that runs it, `/skill <name>`, with the first line of its description, or a line saying none were found. Skills are files, so they are read when the session starts and again whenever it lists them (`/skills`, the terminal's navigator), and never while projecting: a skill added since is listed after `/skills`. A skill's name and description are its author's text and reach the page as data (R-GUI.5).
- **R-GUI.14 — A tab reads the workspace's files through the session's worker.** A paired tab may ask for a folder of the session's workspace, or for one document in it, with `POST /api/files/list` and `POST /api/files/read`. The server reads nothing itself: the session asks its own MCP worker with `files_list` and `files_read`, rooted at the workspace (R26.7), so a tab is shown what R26.7 shows, within its limits, and nothing else. A session that cannot reach its worker says so; nothing falls back to reading the disk. The tab names what it wants as the names walked down from the workspace, never as a path of its own making: a name that is empty, `.` or `..`, or that holds a separator, a root or a drive, is refused by the server before the session is asked, and a document needs at least one name. The session and the worker each check again. The answer belongs to the request that asked. It is that request's response and is in no region (R-GUI.5), so another tab does not see what this one opened; the server keeps no open folder or document; and a read changes nothing in the session, adds nothing to the conversation and is shown to no model. A folder is sent as its entries, each with its name as it is (to ask with, never shown), its name cleaned and on one line (R-GUI.5), whether it is a folder, and a file's size as a person reads it, and with whether the listing was cut. A document whose name ends in `.md` or `.markdown` is sent as the tree of blocks a reply is (R-GUI.5), by the same rule as the terminal's view (`ahma_tui` R24.16); any other text is sent cleaned, with `\r\n` as a line end. A paired tab may also ask for the workspace's files by name, with `POST /api/files/find` and a `query` of at most 200 characters: part of a file's name, as it is typed. The query names no place. The whole workspace is searched, by the worker, with `files_list` and that `query` (R26.7), which looks for the text in the paths it would list, so `..` in a query is text to look for and nothing more. The answer is the files found, at most 50, a match in the file's own name first, each with its path below the workspace (`/` between its parts), what naming it in a message writes (`ahma_tui` R24.17.3, decided by the terminal's own function so the two surfaces write the same text), and its size as a person reads it, and with whether more matched. A file whose path the server would have to clean to show (R-GUI.5) is not sent, so every path sent is shown as it is. What the worker will not return is its own sentence, cleaned, as a typed error; a request the session has not answered in 30 seconds is answered `busy`.
- **R-GUI.15 — The workspace's files are on the page.** The page has a Files panel, in a browser tab and in ahma's own window alike. Open, it lists one folder of the session's workspace, folders and files as R-GUI.14 sends them, with the way there from the workspace as places to go back to; choosing a folder lists it, and choosing a file reads it in the panel in place of the list, with a way back to the folder (a button, and Esc, as in the terminal's view, `ahma_tui` R24.16). A Markdown document is drawn as a reply is (R-GUI.5); any other text is shown as text. It is a view: nothing in it changes, makes or removes a file. It asks for nothing until it is first opened, and after that only when the human chooses something or asks for the folder again; it does not follow the disk by itself. What the server will not send is shown in the server's words where the folder or the document would have been, and the way back stays. An answer is taken only for the newest request of its kind, so one that arrives for a folder that was left, or a document that was closed, changes nothing on screen. Where a tab is and what it has open are that tab's: no other tab sees them (R-GUI.14), and a reload starts at the workspace again. A name is shown as the server cleaned it and is sent back as it is. Its filter is the page's own and only hides entries already listed. Opening a document shows it to the human, not to a model. `/files` typed on the page is answered with where the panel is (R-GUI.9), as `/mcp list` is.
- **R-GUI.16 — A saved answer is a second step that shows its line.** A surface that reports what it shows (R-GUI.6) is held to two presses for every answer that writes settings: `always` or a 24-hour lease for a folder, `always` for a web host, a lasting answer to a link question, always-allow for a tool. The first press saves nothing and opens a step for that answer. The step is data from the session (`ahma_tui::controller::save_step`): the question and the answer it is for, and what that answer writes and where, in the words the terminal shows (R-PERM.2, R-PERM.3.4, R-PERM.3.5). Those words are written once, where the terminal's own drawing reads them, and a surface composes none of them. The second press is taken only when it names the same answer and the surface has reported that text on screen (`Report::GateSaveLine`) since the step opened; a report that it left the screen takes that back. A report from before the step opened counts for nothing, another saving answer opens its own step and forgets the report, and a question that takes the screen again has no step. A terminal is unchanged (R-PERM.3.5): for a folder it goes by the section its own last frame showed, and for the others it draws the line beside the keys, so the second press is enough. The rule lives in the controller with the others (R-GUI.6). **Not yet:** no surface that reports may save (R-GUI.9, R-DESK.4), so this rule refuses nothing a session can be given today; and the step has no arming delay of its own, which is counted per tab and so belongs to the page's server.
- **R-GUI.17 — `@` names a file on the page too.** The page's message box, in a browser tab and in ahma's own window alike, has the terminal's `@` list, and the terminal's rules for it hold here as they are written (`ahma_tui` R24.17, R24.17.1 to R24.17.5): only a typed `@` where a word starts opens it and pasted text never does, what is chosen is text, nothing typed is lost, Enter never sends half a name, one search is on its way at a time, and a row always matches what is typed. The rest of this requirement is only what being a page changes. The files are found through `POST /api/files/find` (R-GUI.14) with what is typed after the `@`, so by the session's worker: the page's server reads nothing, and the list is this tab's alone. The list opens above the box and the text stays in the box: what is typed after `@` is typed in the message itself, the list has no line of its own, and closing it changes nothing typed. The name is what lies between the `@` and the cursor. The list closes on Esc, on white space, on pasted or dropped text, when the cursor leaves the name or text is selected, when the box loses the keyboard, when the `/` list opens and when the message is sent; Backspace is the box's own key, and the list closes when it takes the `@`. Closed, it stays closed until another `@` is typed. A typed `@` is one the browser reports as typed (an `insertText` edit of that one character, with nothing selected), and it does not open the list while the `/` list is open. Choosing a file replaces the `@` and what was typed after it, up to the cursor, with the text the server sent for that file, which the terminal's own function wrote (R-GUI.14), and one space unless white space follows. The page composes no path and no quoting, and a path is shown as the server sent it. Nothing is sent by choosing. ↑ and ↓ move and wrap, Enter and Tab choose, and a row can be clicked; with Shift, Enter and Tab are the box's own keys. While a search is on its way and no file is listed, Enter and Tab do nothing. With nothing to choose, Enter sends the message as typed, and Tab leaves the box, as Tab does on a page. The list is said to every reader, not only drawn: the box says that a list is open over it and which row is highlighted (`aria-expanded`, `aria-activedescendant`), the rows are a `listbox` of `option`s, what the list says in place of rows or under them (that it is searching, the server's words for why not, that nothing matches, that more matched) is a `status`, the list's bottom edge names its keys as the terminal's does, and the box's hint says `@` is there. The rules are in `web/src/mention.ts`, with no DOM in them, and are tested there; the page's help and tour name the key (`ahma_gui::guide`).

### R-DESK: ahma in a window of its own (`ahma desktop`)

`ahma desktop` is the R-GUI page in a native window. Every R-GUI rule binds it, except where it
needs no pairing and where it is trusted with more than a browser tab, as below.

- **R-DESK.1 — The system's engine, or none.** The window uses the operating system's own web engine (WKWebView on macOS, WebView2 on Windows), so it adds no engine to the binary, and is compiled in only for those targets. Linux has no system engine: WebKitGTK is a shared library that headless machines lack, and linking it would stop `ahma` from starting at all, so there `ahma desktop` says so and runs `ahma web`. A machine where the engine cannot start (Windows without the WebView2 runtime) does the same.
- **R-DESK.2 — Linked, so nothing pairs.** The window and its server are one process. The server mints the one tab token before the window opens and accepts no pairing code at all (a request to pair is refused as `closed`); the window gives the token to the page through a script the engine injects before the page's own code, which defines it only on the server's own origin, as a frozen property that cannot be changed. The window navigates only within its server's origin; any other address, and any request for a new window, opens in the default browser instead. Developer tools are off.
- **R-DESK.3 — On the main thread, and gone with its window.** A window's event loop runs on the thread the process started on, so `ahma`'s main thread waits for work the async runtime hands it, and returns when the runtime says it is done (also on a panic). A plain `ahma desktop` returns to the prompt as `ahma web` does (R-GUI.12); closing the window stops the server and closes its hub MCP session, and a server that stops (the session ended, SIGTERM) closes the window. Decisions made in it are audited under the surface `desktop` (R-GUI.7).
- **R-DESK.4 — The human's own, as a terminal is.** A browser tab is trusted with less than a terminal because it is reached over a socket anything on the machine can find (R-GUI.9). The window is not: it is one process with its server, which accepts no pairing code, so nothing but that window can send it a word (R-DESK.2), and what is shown in it is never markup (R-GUI.5), so nothing an agent, a tool or a file sends can type there. It is therefore given what a terminal has, by its own allow-list (`ahma_gui::policy::DESKTOP_COMMANDS`, chosen by `policy::capabilities_for`): a typed `!` runs in the host shell, outside the sandbox (R24.14), and the commands that save run there: `/sync`, `/async`, `/minimize`, `/provider add` and `numctx`, `/agent`, every form of `/mcp` that changes a server (`/mcp add stdio`, which stores a program ahma will start, among them), `/log file` and `/connect`. `/connect` opens there as a dialog (R-GUI.9): its two steps, where the model runs and then one of the models that provider lists, are pickers under one name, `connect`, and each carries the session's own sentence above its rows. The first says that a cloud provider's key is read from the environment the window was started with, by variable name, and is never typed there or stored; the second says that choosing a model saves the provider to `~/.ahma/config.toml` with a `${VAR}` reference in place of the key, and says it only when it will (a local server, or a provider already registered at that address, writes nothing). No step takes typed text. A key missing from that environment is answered with the variable to set and with `ahma desktop` as what to start again from a shell that has it. Closing the dialog forgets the provider that was being connected, and with no model, chatting with a window opens the same dialog. A session is the window's only on a server linked to one (`ahma_gui::surface_for`): where `ahma desktop` falls back to `ahma web` (R-DESK.1) the session is a browser session, and so is every server a tab can pair with. A `!` typed there is answered in the conversation with what was started and where its output is, the work list, since a page has no pane for it; the command is reported to the hub as a terminal's is (R-HUB.9), marked as run outside the sandbox on every surface. A setting changed there is audited as `desktop` (R-GUI.7). What the window does not run yet is refused as R-GUI.9 refuses, in its own words (`policy::DESKTOP_REFUSED`), and never for saving: `/setup` (and with it `/setup llm`, the model wizard by its older name, which runs there as `/connect`), `/settings` and `/doctor fix` open a view or a question the page cannot show yet; `/mcp list`, `/tasks`, `/chat`, `/log` and `/pin` are things the page shows or does not have; a question is answered with its buttons and the window is left by closing it. A test names every command the window refuses, so that list is what is left to build. **Not yet:** an answer that is saved (`always`, a lease, always-allow for a tool) is refused there as in a browser, and a model chosen there is not written to settings, because the page cannot yet show the line that says what a saved answer writes, nor ask for `always` twice (R-PERM.3); the folder-trust question is not asked there either. The section its own `!` commands are listed in is still titled as a terminal's.

### R-HARDEN: Hardening roadmap

**Status: in-progress.** R-HARDEN.1 is tests-pass; the rest are planned (open: §11). A sandbox on the shared host kernel has limits a microVM does
not ([docs/how-ahma-compares.md](docs/how-ahma-compares.md)). These requirements close the ones
ahma can close without a VM. They keep invariant 1, and they keep the stance: default
policies, a human decides, a model only advises. Each one lands as its own change, starting
with a red-team test that fails.

- **R-HARDEN.1 — Landlock at the newest ABI ahma knows.**
  - Ahma **must** handle, best effort, every filesystem access right of the newest Landlock ABI it supports, so an access that an older ABI cannot express is never left open silently.
  - In particular, `truncate(2)` (ABI 3, Linux 6.2) **must** be denied outside the write scope.
  - On a kernel too old to deny it, the gap **must** be disclosed (invariant 2).
  - **tests-pass** for ABI 3: the ruleset handles `Truncate`, granted only where writes are, and the partial-enforcement warning names the right that is missing (`red_team_truncate_outside_scope_blocked`).
- **R-HARDEN.2 — Same-user processes stay out of reach.** A sandboxed command **must not** read another process's environment, memory or arguments, or signal or connect to an abstract Unix socket of a process outside its own sandbox.
  - On Linux the reads are refused by Landlock's ptrace scoping (tested). Signals and abstract sockets **must** be scoped with Landlock ABI 6 where the kernel has it.
  - On macOS no Seatbelt rule can refuse another same-user process's arguments and environment (`KERN_PROCARGS2`): measured 2026-11-25, a profile of `deny default` with only file reads, exec, fork and mach lookups allowed still reads them, and so does one denying every sysctl. So ahma **must not** be where the secrets are: the hub and every worker it spawns start without secret-looking variables, keeping only those a configured LLM provider names with `${VAR}` and `[sandbox] env_allow` (`hub_client::hub_env_removals`). The processes that started ahma (an editor, an agent) are not ahma's, and stay readable (§11).
- **R-HARDEN.3 — A Linux system-call baseline.** Every command **must** run under a seccomp filter that refuses what a build or test does not need and kernel exploits commonly reach:
  - `io_uring`, `keyctl`/`add_key`/`request_key`, `bpf`, `perf_event_open` and `userfaultfd` **must** fail with `ENOSYS`, the answer a program treats as "not on this kernel" and falls back from; `AF_ALG` sockets with `EAFNOSUPPORT`.
  - With `--restrict-network` on, also UDP and raw IP sockets, since Landlock's network rules cover TCP only.
  - `ptrace` of a process the command did not start is Landlock's to refuse (R-HARDEN.2), not the filter's.
  - A call from another ABI **must not** slip past the numbers: an x32 call (x86_64 with bit 30 set) fails with `ENOSYS`, and a process making a call for another architecture (i386, AArch32) is killed.
  - The filter is applied in `pre_exec` after Landlock, on every spawn path (`sandbox::syscall_filter`). `[sandbox] syscall_filter = false` (security tier) turns it off, logged at startup. Planned: a profile lifting one entry with a stated reason, shown at startup as profile hosts are (R-PERM.5).
  - **tests-pass**: `red_team_seccomp_refuses_kernel_attack_surface` (Linux CI), with a Unix socket as the control.
- **R-HARDEN.4 — Network restricted by default, on macOS first.** Once restriction keeps everyday work running, `[network] restrict` **must** default to `true` on macOS, so the exfiltration leg of the lethal trifecta is closed unless the human opens it. Until then the default stays off, because a default that breaks the first command is a default people turn off ([network-egress.md](docs/network-egress.md)). On Linux it stays opt-in: Landlock matches a TCP port and never an address, so local services need ports listed one by one (R-WEB.16.13), and a test server on a random port cannot be listed.
  - Profile hosts keep toolchains working from the first command (R-PERM.5.3).
  - An unlisted host is asked (R-WEB.16), and the advisor may recommend (R-PERM.8).
  - `restrict = false` opts out and is disclosed at startup.
  - Done: the `python` and `ruby` profiles (hosts verified against live fetches); hooked commands restricted (R-WEB.16.1); local services reachable (R-WEB.16.13); `git` over SSH through the proxy (R-WEB.16.14). Container registries need no profile: the daemon pulls outside the sandbox, whose socket a command cannot reach.
  - Still open before the flip: asking about a blocked host through the harness dialog for hooked commands (refused today); some weeks of use with it on; and the human's decision.
- **R-HARDEN.5 — macOS home reads by allowlist, as an option.**
  - Under `[sandbox] home_reads = "allowlist"`, reading a file's contents under `$HOME` **must** be denied except for the workspace, the enabled profiles' paths, the human's grants, and what Linux also grants for client configuration (`client_config_read_paths`: `~/.gitconfig`, `~/.config/git`, the ssh client files), plus `~/.CFUserTextEncoding` and the keychain when `allow_keychain` is on. A denied path is opened with a read-only grant.
  - Metadata **must** stay readable: Seatbelt checks `file-read-metadata` on every ancestor that path resolution walks, so denying it would break any workspace in home. The rule is a `file-read*` deny on home followed at once by a `file-read-metadata` allow, placed right after the blanket read allow so every later allow re-opens its own part of home (`seatbelt::home_read_rules`). A `file-read-data` deny is not equivalent: measured on macOS CI, a later `file-read*` allow on the workspace did not reopen it.
  - The default stays the credential denylist (R6.2.3) until the breakage is measured.
  - **tests-pass**: `home_reads_allowlist_is_kernel_enforced` (macOS CI; a control read with the option off comes first), plus ordering tests in `seatbelt.rs`.
- **R-HARDEN.6 — Windows says what it lacks.** Until R6.3.3 closes, every Windows startup disclosure, `ahma doctor` and the docs **must** say there is no OS path boundary, and point to WSL2 for one.
- **R-HARDEN.7 — Detection is not called protection.** A guard that only detects (the Linux deny tier's `detect`, R6.1.7) **must** be named and disclosed as an audit, never as a boundary. Prevention **must** be the default wherever the host allows unprivileged user namespaces.
- **R-HARDEN.8 — Irreversible remote actions are gated at the credential.**
  - HTTPS tokens (`gh`, cloud CLIs, model keys) **should** stay outside the sandbox. The egress proxy injects them per host after consent, as R-CRED does for SSH signatures.
  - Ahma **must not** offer command-name deny rules as a security control: any equivalent command bypasses them.

### R-POLICY: One policy decision point, and team policy in Cedar

**Status: in-progress.** R-POLICY.1–2 are tests-pass: `ahma_common::policy::decide` applies
the R-POLICY.2 order, with an overlay hook, to `fetch_webpage` (R-WEB.2), subprocess egress
(R-WEB.16), links (R-LINK.4), SSH signatures (R-CRED), grant admission (R5.4.5, inside
`classify_grant_risk`), the TUI agent's tool approvals (R-PERM.1.1) and a tool a person runs with
`/run`. R-POLICY.3, .5 and .6 are
experimental (`ahma_policy`; the audit log does not yet record the stage, and `verify` checks
named cases rather than proving); R-POLICY.4 is planned (open: §11).

**Problem.** Ahma's userspace permission decisions are made in about ten places, and each orders the same inputs its own way:
- `fetch_webpage` checks `always_allow` before a session deny (R-WEB.2).
- The egress proxy checks a session answer before the allowlist (R-WEB.16).
- The link broker checks grants before a session deny (R-LINK.4).
- SSH signing, grant admission (R5.4.5) and tool approvals (R-PERM.1.1) each have their own order again.

The same question can therefore be answered differently on two surfaces. That breaks invariant 7.

**Why Cedar, and where it stops.**
- [Cedar](https://www.cedarpolicy.com/) is a policy language with deny by default, forbid that overrides permit, and a symbolic compiler that can prove properties of a policy set.
- Security teams already write it for AWS Bedrock AgentCore Policy, Docker's MCP governance and NVIDIA OpenShell.
- It is a good *shape* for ahma's decisions, and a good *format* for a team that wants to narrow what every developer's ahma allows.
- It is not the interface for one person. `settings.toml`, `ahma setup` and the advisor stay.
- It cannot be evaluated per system call, so it reaches the kernel only through what it admits.
- A rule written in Cedar is unbypassable only where it is enforced. A tool-name rule at a gateway is bypassed by the same command in a shell, so ahma's boundary stays the kernel (invariant 1).

- **R-POLICY.1 — One decision point.** Every userspace permission decision **must** be made by one function, `ahma_common::policy::decide`. That covers path-grant admission, an egress host, a `fetch_webpage` URL, a link, an SSH signature and a tool approval.
  - Its input is a request shaped principal, action, resource and context, plus the facts the domain matched.
  - Each domain keeps its own matching (host patterns, path prefixes). The order lives in one place.
  - Kernel profiles are built only from what it admits.
- **R-POLICY.2 — One precedence.** Every decision is evaluated in this order:
  1. A forbid: the built-in hard denylist (R5.4.5), `never_allow` (R-WEB.2), or team policy (R-POLICY.3).
  2. This session's answer from a human.
  3. A standing permit: saved grants, allowlists.
  4. The default: allow, ask, or deny when nobody can be asked.

  A forbid always wins, and nothing permits what a forbid covers. Where this order is stricter than a domain's order today, the change **must** land with a test that shows it.

  A forbid on a tool call holds whoever makes the call. A tool that team policy forbids is refused when the model calls it and when a person runs it with `/run`, on every surface, by one function (`ahma_core::agent::standing_tool_decision`), which is also what the Tools panel's *not allowed by policy* mark is read with (R-GUI.13). `/run` is refused in the session, before anything is sent: an external MCP server's tool is called by the session itself, with no worker in front of it to refuse.
- **R-POLICY.3 — Team policy narrows, never widens (experimental).**
  - **Where it lives.** Cedar files in the trusted tier only (R-CFG2): `~/.ahma/policy/*.cedar` and a system directory (`/etc/ahma/policy/`, `/Library/Application Support/ahma/policy/`, `%ProgramData%\ahma\policy\`), never a project's `.ahma/`. The directories **must** be on the write-grant hard denylist.
  - **Forbid only.** A file **must** contain only `forbid` statements. A `permit` fails validation.
  - **When it loads.** Files are loaded once at startup (R-CFG4). A file that fails to parse or validate **must** fail closed: tool calls are refused with the `ahma policy validate` line to run.
  - **The schema.** It ships with ahma. Paths and hosts are entity hierarchies, so `in` matches a subtree or a parent domain.
- **R-POLICY.4 — What reaches the kernel.**
  - A forbidden scope root **must** be dropped from the profile, and disclosed.
  - A forbidden literal subpath inside an allowed scope **must** become a Seatbelt deny on macOS. On Linux, Landlock cannot carve one, so it is held by the kernel only under `linux_deny_tier = "namespace"` and otherwise in userspace (file tools, edit guard, grants).
  - A forbid with a condition is held in userspace only.
  - Each limit **must** be disclosed at startup and in `ahma doctor` (invariant 2).
  - **tests-pass on macOS:** unconditional literal-path forbids are Seatbelt denies, last in every profile (`seatbelt::policy_deny_rules`), and ahma's file tools refuse forbidden reads and writes on every platform; startup says how each path rule is held. On Linux a write forbid joins the namespace deny tier's read-only mounts (`deny_tier::with_policy_write_denies`) where that tier runs; a read forbid has no mount equivalent and stays with ahma's own decisions. Open: the `ahma doctor` line, and proof of the Linux mount on CI, whose runners deny unprivileged user namespaces (§11).
- **R-POLICY.5 — Every decision explains itself.** `ahma policy explain` **must** name the stage and the policy that decided. The audit log **must** record the stage of every decision.
- **R-POLICY.6 — Export and proof.**
  - `ahma policy export --cedar` **must** render the effective policy for review. Built-in forbids, saved grants and allowlists are included; session state is omitted, and the output says so.
  - `ahma policy verify` **must** check the grant invariants (no grant, of any access, opens a credential directory, ahma's control files, a policy directory, the home directory or a filesystem root) through ahma's own decision code, team policy included, and exit non-zero when one fails. These are named cases, not a proof; a symbolic proof over every request with Cedar's SMT compiler (`cedar-policy-symcc`, which needs a cvc5 solver) is planned, not shipped (open: §11).
  - The machine's policy directory, anything in it and anything that contains it are on the grant hard denylist, as `~/.ahma/policy` is through `~/.ahma` (R-POLICY.3).

---

## 4.5 File System Contracts and Features

### R-LOG: Project Logging (`.ahma/logs` directory)

- **R-LOG.1**: All ahma and execution logs **must** be placed in `.ahma/logs/` at the root of the (primary) sandbox scope, not in a global user cache directory (`~/.cache`). Nesting under `.ahma/` puts the ignore rule of R-LOG.3 in `.ahma/.gitignore`, never in the project's own top-level `.gitignore`.
- **R-LOG.1.1**: **One project resolves to one log directory, on every execution path.** Where no scope has been locked yet, the log directory is anchored on the enclosing **repository root**, never on the process's current working directory. This binds the paths with no `roots/list` of their own — above all the terminal-hook path (R5.5), where each hooked command is its own short-lived process whose cwd is the command's directory. Build tooling that scans a tree by convention (an Android `res/`, an asset pipeline) picks up plaintext logs regardless of `.gitignore`, so a stray `.ahma/logs/` in a subdirectory is a disclosure hazard.
- **R-LOG.1.2**: Resolution order: `--log-dir` flag → `[logging] dir` in `settings.toml` → primary sandbox scope → repository root (R-LOG.1.1) → a per-project namespaced directory under `~/.ahma/logs`. A directory the user wrote down outranks one ahma discovered. A flag- or settings-chosen directory need not live under `.ahma/`; R-LOG.3's automatic gitignore management applies only to the default `.ahma/logs` location.
- **R-LOG.2**: At startup the log directory is created if missing, and ahma's managed rolling logs in it (`ahma.log*`, `ahma_bridge.*`) older than 24 h (`LOG_RETENTION_SECS`) are deleted. The execution audit log (`audit.jsonl`) is never swept.
- **R-LOG.3**: ahma **must** disclose the active log directory once at startup. For the default `.ahma/logs`, ahma **must** silently ensure `.ahma/.gitignore` covers it. For a custom log directory outside `.ahma/`, ahma **must** warn when it writes plaintext operational logs (which include full tool-call transcripts) into a git working tree not covered by an ignore rule, naming the remedy (`ahma logs gitignore`, or `--log-dir` / `[logging] dir` to move them out of the tree).
- **R-LOG.4**: **A credential is never printed for a person to read.** What ahma prints about a model provider names its key only as `no key`, `<set>`, or a bare `${NAME}` reference (`ProviderEntry::key_hint`). A value that starts like a reference but holds more is `<set>`: `${VAR:-fallback}` and `${VAR}suffix` both carry literal text, and printing them whole printed a fallback key. A provider's URL is printed through `config::url_for_display`, which leaves out the part before `@` and the query (some gateways take the key there) and says that it did. This output is read by agents and kept in transcripts and CI logs, so "it is the user's own terminal" is not a reason to print either. A test's or an example's output is a log too: it does not print a session id, which lets a request speak for a session, or a value whose redaction it is testing. Bound today: `ahma llm list` and `ahma llm test`. Other places that show a provider's URL do not go through `url_for_display` yet.
- **R-LOG.5**: **Text a model provider or gateway sent is redacted and bounded before ahma logs it, shows it or saves it.** A gateway's error can echo the request, credentials included. An HTTP error from an LLM endpoint is logged at `warn` as its status and the provider's message, on one line, redacted by the function operation output goes through and clipped to 300 characters with a note of how much was cut. That same message is what the chat shows and a transcript keeps. The kind of error is decided from the whole message before it is clipped. The response body is logged only at `debug`, redacted and clipped to 2000 characters. An error Ollama reports in the middle of a stream is logged the same way. (`ahma_llm_monitor::error::safe_provider_text`)
- **R-LOG.6**: **A monitored log line is redacted before it leaves the pipeline that read it.** A line read by a `livelog` tool or the `log_monitor` file tail is whatever the monitored program printed. Each line passes through the function operation output goes through before it is kept as the operation's output (and so before the event stream that carries it), before the chunk holding it is sent to the LLM endpoint, local or remote, and before that chunk is quoted in an alert. `prefilter_regex` tests the line as printed. ahma's log records at `info` that an alert was raised; the model's summary and the lines themselves are logged only at `debug`, the lines redacted. Redaction is by shape and per line: it does not remove personal data that is not a secret, nor a secret that spans lines. (`livelog::chunk_for_model`)
- **R-LOG.7**: **The SSH key broker's log line holds fingerprints, not people.** Each signature, refusal and refused operation (R-CRED.10) is logged at `info` as its outcome, the key's fingerprint and type, whether the human's agent or a key file signed, the kind of destination, and for a server its host-key fingerprint and whether `known_hosts` names it. The key's comment (usually `user@host` or an email address), the `known_hosts` names, the login name, a namespace's name and a refusal's reason (which quotes the comment and the names) are never written to the log. What the human is asked, and the refusal line the command gets (R-PERM.9), still name them. (`credentials::ssh_agent::broker::log_text`)
- **R-LOG.8**: **An operation is recorded with the secrets on its command line removed.** A command line is data that may hold a secret (`curl -H "Authorization: Bearer …"`, `API_KEY=… ./deploy.sh`), not a label (R2.7.13). What an operation keeps of its command **must** be the command through the same redaction command output goes through (`ahma_log_monitor`), line by line, with its line breaks kept. That covers its `description`, its `title` (R24.7; computed from the redacted command, so a secret cut short by the title's length is not left in it), its `command`, and the words its id is named after. These are what `status` and `await` return, what a progress notification says, what the `Started` event and `HubEvent::OpStarted` carry to the hub and to every surface, and what the hub writes to `history.jsonl` (R-HUB.7). The id is also logged, written to the audit log, used as the name of the output file, and shown to other sessions waiting on the workspace. A `!` command typed in the TUI (R-HUB.9) is reported to the hub the same way. The command as it was written goes only to the process that runs it, to the workspace queue's classifier (R2.7.13) and to the execution audit log, which redacts it itself (R-HANDOFF.10). A reader that finds an operation by its command compares the recorded form: the time a command usually takes (R2.7.8), and the TUI matching a plan step to the operation it started. The redaction removes the shapes it knows; a secret it does not recognise, such as a bare password given as an argument, is still recorded, so pass secrets in the environment, not on the line. Before this rule an operation held its command as written, and `API_KEY=… ./deploy.sh` minted an operation id that spelled the key out.
- **R-LOG.9**: **What ahma logs about an MCP server it starts names what the server is given, never the values.** `env` in an MCP server's configuration is where its token is put. The line ahma writes to `ahma.log` when `ahma tool list` starts or connects to a configured server holds the program and its arguments, with secrets removed by the function operation output goes through, and the *names* of its environment variables in order; an HTTP server's URL goes through `config::url_for_display` (R-LOG.4). It held the whole `env` map. (`shell::list_tools::started_as`) **A grant question shows its command through that same function**, on one line and cut to 200 characters (`sandbox::grant_channel::redact_command`). The question is shown on every surface and kept with the grant's record, and it had rules of its own, which hid `NAME=value` and `--token value` and nothing else, so a bearer header or a password in a URL was shown.
- **R-LOG.10**: **Text ahma did not write is redacted and bounded before it is logged.** Four places wrote someone else's text into the log whole. (1) A line on a worker's stdout that is not a frame was logged at `warn` as it was. It is now logged on one line, redacted by the function operation output goes through and clipped to 200 characters with a note of how much was cut. (2) A plain-HTTP request the egress proxy refused was logged at `warn` with its request line, query included. The line now holds the method and the target without its query and without credentials before the host, says that a query was left out and how long it was, and is redacted and clipped to 200 characters; the host and the reason beside it are bounded too. A query is left out whole because no rule can tell a signed URL's value from an ordinary one. (3) The OAuth sign-in URL of an external HTTP MCP server was logged at `info` with the flow's `state` and PKCE challenge. The log now names the authorization endpoint without its query, and the whole URL is written once to standard error, which the person who has to open it can read and ahma does not keep. (4) A remote MCP server's error body was logged at `error`, and returned in the error, whole. Both now hold the status and the first 300 characters of the body, on one line and redacted. The session client (`streamable`) and the agent's sampling request put such a body in an error or a tool result too, which is shown in the conversation and kept in the session file: a failed `initialize`, `tools/list` or `sampling/createMessage` holds the first 300 characters, and a refused `tools/call` the first 2,000, because the model reads that one to decide what to do next. Redaction is by shape: it does not remove personal data that is not a secret. (`ahma_log_monitor::safe_log_text`; `ahma_http_bridge::session::unparsed_line_log_text`, `egress::proxy::blocked_http_log_text`, `ahma_http_mcp_client::client::authorize_url_log_text` and `http_error_text`)
- **R-LOG.11**: **A log line names an MCP session by the first eight characters of its id, never by the id.** The `Mcp-Session-Id` is what a request presents to speak for a session, and where the bearer token is off (R-HUB.14.3) it is all a request needs. The log can be read by every sandboxed command and by the model. The HTTP bridge wrote the whole id as a field of 94 log lines at every level, as a span field printed on every line logged while a `POST /mcp` is handled (and exported with the span when OpenTelemetry is on), and in the text of its "Session not found" error, which its callers log. Each now holds the session's label: the first eight characters, 32 of the id's 122 random bits, in the field `session`. Two of 100 live sessions share a label with a probability of about one in a million. The frame echo on stderr already named a session this way. The session client (`ahma_http_mcp_client::streamable`) does the same in its log lines and in its `Debug` print. This rule covers log lines and spans: the execution audit log's `session_id` (R5.4), the hub's instance list and the worker's `--session-id` argument hold the id, because each is matched by equality to tell one session from another. (`ahma_http_bridge::session::SessionLabel`; the test `no_log_macro_formats_a_raw_session_id` scans the bridge's three source files for a log macro that names a session id without it)

### R9: Safe Live Log Monitoring (`--log-monitor`)

- **R9.1**: With `--log-monitor` (or `[logging] log_monitor = true`), ahma gives read-only access to specific log files outside the sandbox scope without widening the sandbox contract.
- **R9.2**: **Mechanism**: at initialization only, ahma scans `.ahma/logs/` of every sandbox root for `*.log` symlinks and resolves their targets. A target inside a scope is accepted; one outside is accepted only if that exact file has a `log-target` grant for this workspace in the ledger (R-PERM.1), and is otherwise blocked with a warning naming `logs_approve`. `logs_approve` asks a human through the permission ladder (R-PERM.3, `GrantReason::LogTarget`) after refusing any target on the hard denylist (R-PERM.4.3). It offers deny, read-only for this session, or read-only always; either grant applies to the running session at once, and only an `always` answer writes a `log-target` row, through the one audited write path (`permissions::persist_log_target_as`). With nobody to ask nothing is recorded. In `ahma tui` a blocked log is a question the human raises by choosing that log (`ahma_tui/SPEC.md` R24.15.9); `y` there is the human's own approval and records it directly, and no MCP tool can reach that path.
- **R9.3**: **Enforcement**: accepted targets are added to the sandbox profile as **read-only scopes** on Linux, macOS and Windows.
- **R9.4**: **Abuse prevention**: because symlinks are resolved only at startup, a symlink created later (e.g. to `/etc/passwd`) grants nothing.
- **R9.5**: **LLM-based detection** (`tool_type: livelog`): the `source_command` runs inside the kernel-enforced sandbox scope; the LLM endpoint is an outbound connection from the ahma process, not subject to the subprocess sandbox. Pipeline: §5.5. A monitoring operation (a livelog tool, or `ahma_log_monitor` on a file) that never started watching (its source not started, its file not opened, its LLM provider unusable) **must** end `Failed` with that reason, never `Completed`: an agent reads `Completed` as "watched, nothing found". (`livelog::finish_monitoring`)

---

## 4.6 Web Egress Sandboxing (R-WEB)

### Design rationale

The filesystem sandbox (R5/R6) governs what the agent can read and write locally, not what it can send outward. R-WEB guards agent-driven HTTP from the ahma process against **exfiltration** (a prompt-injected agent sending workspace data to an attacker's server), **SSRF** (the ahma process can reach `localhost`, the home router and cloud metadata at `169.254.169.254`), **DNS rebinding** after approval, and runaway API spend. A web grant trusts an operator with the data you send, so the model is deny-safe and offers three human-only tiers (R-WEB.5) — once, session, always — so a one-off fetch need not become permanent trust. Approval is per domain, not per path (R-WEB.13) or per method; a tool that adds a method shows it in the prompt. Response-content filtering and per-domain rate limiting are out of scope.

### R-WEB.1: Scope

This section governs **tool-level outbound HTTP made by the ahma process itself** — today `fetch_webpage`, and any tool that fetches through the guarded path (R-WEB.14). It does **not** govern subprocess HTTP traffic (the `--restrict-network` proxy, R-WEB.16), the ahma process's own operator-configured MCP/LLM client connections (`base_url`), or inbound connections.

### R-WEB.2: Default policy

- **R-WEB.2.1**: The default policy is `"allow"`: requests to domains in neither `always_allow` nor `never_allow` pass through without prompting.
- **R-WEB.2.2**: `default_policy = "deny"` in `[web]` is **strict mode**: a domain not in the session grant list or `always_allow` holds the request and raises a prompt (R-WEB.6). The setup wizard and documentation **must** recommend `"deny"` for any workspace handling sensitive data, credentials or proprietary code.
- **R-WEB.2.3**: Regardless of `default_policy`, `never_allow` entries **always block** and `block_private_ranges` (R-WEB.3) **always enforces**; neither can be overridden by session grants or `always_allow`.
- **R-WEB.2.4**: Regardless of `default_policy`, `always_allow` entries permit without a prompt, unless the human denied that domain earlier this session: the session's answer comes before a standing permit (R-POLICY.2), so an `ahma egress allow` made after the deny applies from the next session.

### R-WEB.3: Private-range blocking (always-on)

- **R-WEB.3.1**: At least these ranges are **always blocked**, whatever the policy, grants or patterns:

  | Range | Description |
  |-------|-------------|
  | `127.0.0.0/8` | IPv4 loopback |
  | `::1/128` | IPv6 loopback |
  | `10.0.0.0/8` | RFC-1918 private |
  | `172.16.0.0/12` | RFC-1918 private |
  | `192.168.0.0/16` | RFC-1918 private |
  | `169.254.0.0/16` | Link-local / cloud metadata (AWS IMDS, GCP metadata server) |
  | `fc00::/7` | IPv6 unique-local |
  | `fe80::/10` | IPv6 link-local |
  | Symbolic names: `localhost` | Resolved before check |

- **R-WEB.3.2**: The check **must** run on the **resolved IP address(es)** at connect time, not on the domain string, so an approved domain whose DNS later points at a private IP is still blocked. A pattern whose literal text is a private IP **must** be rejected at parse time.
- **R-WEB.3.3**: `block_private_ranges = false` in `[web]` disables the check, for development against a local server. It **must** produce a loud startup warning and a persistent TUI banner as prominent as the `--no-sandbox` banner.
- **R-WEB.3.4**: The resolved-IP check is done by the resolver in `ahma_harness_tools::egress_guard` on the guarded fetch path (R-WEB.14); a bare `reqwest::Client` bypasses it, which is why every agent-driven request must use that path.

### R-WEB.4: Domain pattern syntax

Patterns are **domain-only** — no path or query. Scheme and port are optional qualifiers.

```
pattern  = [scheme "://"] domain [":" port]
scheme   = "https" | "http"
domain   = exact | wildcard
exact    = <hostname>        # matches this hostname only
wildcard = "*." <hostname>   # matches any one-level subdomain only
port     = <decimal>
```

| Pattern | Matches | Does NOT match |
|---------|---------|----------------|
| `api.github.com` | `api.github.com` | `github.com`, `raw.github.com`, `deep.api.github.com` |
| `*.github.com` | `api.github.com`, `raw.github.com` | `github.com`, `deep.api.github.com` |
| `github.com` | `github.com` | `api.github.com` (exact only) |
| `https://api.github.com` | `api.github.com` over HTTPS | `api.github.com` over HTTP |
| `api.github.com:8080` | `api.github.com` on port 8080 | port 443 |
| `*` (bare) | — | **Rejected at parse time** |
| `*.com` | — | **Rejected at parse time** (TLD-level wildcard) |

`github.com` does not match `api.github.com` (CSP semantics); to allow a domain and its subdomains add both `github.com` and `*.github.com`. The modal (R-WEB.6) suggests both when the URL is a subdomain with no matching root-domain entry.

- **R-WEB.4.1**: Patterns containing a private IP or `localhost` **must** be rejected at parse time.
- **R-WEB.4.2**: `http://`-scheme entries in `always_allow` **must** produce a parse-time warning and a visible caution in the modal. They are not blocked, but never silently persisted.
- **R-WEB.4.3**: Matching is **case-insensitive** for the hostname (RFC 4343) and **case-sensitive** for the scheme.

### R-WEB.5: Three-tier approval model

Parallel to the filesystem persistent-scope grants (R5.4.4–R5.4.7):

| Tier | Lifetime | Storage | Agent can self-grant? |
|------|---------|---------|----------------------|
| **Allow once** | This request only | None | No — requires human key press |
| **Allow session** | Until server restart | In-process `HashSet` | No — requires human key press |
| **Allow always** | Permanent | `[web] always_allow` in `~/.ahma/settings.toml` | No — settings file is outside sandbox |

- **R-WEB.5.1**: Session grants are cleared when the server exits and are **never** serialized.
- **R-WEB.5.2**: A persistent grant is written **only** to `~/.ahma/settings.toml`, which is kernel-unwritable from inside the sandbox (R5.4.5), so an agent cannot grant itself permanent web access.
- **R-WEB.5.3**: After a persistent grant is written, the server **must** confirm it as R-WEB.12.2 specifies (file path, line, content).
- **R-WEB.5.4**: A session deny suppresses re-prompting for that domain for the rest of the session. There is no interactive "deny always"; permanent blocks use `never_allow` or `ahma egress deny <pattern>`.
- **R-WEB.5.5**: An `always_allow` entry added at runtime takes effect immediately in the current session (the policy is hot-reloaded from the updated settings), as human-approved filesystem grants do (R5.4.6, R-PERM.2). Only a human action can write `settings.toml`.

### R-WEB.6: TUI approval modal

When a request is blocked under `default_policy = "deny"` and a TUI is attached:

- **R-WEB.6.1**: The modal **must** show the tool name, the full URL truncated at 256 characters (against prompt injection via crafted URLs), and the domain each tier would approve.
- **R-WEB.6.2**: Key layout:
  ```
  Web Request · allow access?

  Tool:    fetch_webpage
  URL:     https://api.github.com/repos/owner/repo/issues
  Domain:  api.github.com

  [n] Deny (default)    [o] Allow once
  [s] Allow session: api.github.com
  [p] Persist:       api.github.com  →  ~/.ahma/settings.toml
  Enter / Esc = Deny
  ```
- **R-WEB.6.3**: **Enter and Esc must deny**; approving at any tier needs an explicit non-default key (as R5.3.1: Enter never widens).
- **R-WEB.6.4**: For `http://` URLs the `[p]` line **must** carry a caution marker: `[p] Persist (⚠ cleartext HTTP): api.github.com`.
- **R-WEB.6.5**: After `[p]`, the modal shows the file and line added before dismissing.
- **R-WEB.6.6**: The modal is drawn last in the render pass, over all other content.
- **R-WEB.6.7**: With no approval surface attached, `elicitation/create` is used (R5.3.1). With neither surface, the request is **denied** and the error gives the exact `ahma egress allow <pattern>` command to pre-approve the domain.

### R-WEB.7: Dedup / debounce coordinator

`WebApprovalCoordinator` (parallel to `GrantCoordinator` in `ahma_common::scope_grant`):

- **R-WEB.7.1**: A domain is **asked at most once per session**; later requests get the cached answer.
- **R-WEB.7.2**: Concurrent requests for a domain with a pending prompt are **queued**, not dropped, and inherit its decision. Status: a concurrent request is told the question is waiting and that its answer covers the session (R-PERM.3.8), and is not held open for it.
- **R-WEB.7.3**: A denied domain joins the session deny-list and is denied immediately from then on, preventing prompt storms from an agent that retries.
- **R-WEB.7.4**: First answer wins when a prompt is fanned to several surfaces.

### R-WEB.8: Redirect chain validation

- **R-WEB.8.1**: A 3xx redirect to a **different** host **must** be checked against the policy independently; redirects do not inherit the source's approval.
- **R-WEB.8.2**: `[web] on_redirect_to_new_domain` decides a redirect to another host. `"policy"` (the default): followed only if the live policy (R-WEB.2, with session grants and denies) allows that host, otherwise the request fails with an error naming `ahma egress allow <host>`; never prompts. `"block"`: never followed, even to an allowed host; the error names the target and the setting. `"prompt"`: treated exactly like a fresh request to that host, so an allowed host is followed, a denied one refused, and an unknown one goes through the approval flow (R-WEB.5–R-WEB.7) and is followed only if approved. Redirects on the guarded path are followed by hand, one hop at a time, so every hop is decided and re-checked (R-WEB.3, R-WEB.8.4). An unknown value aborts startup (R-CFG6.1).
- **R-WEB.8.3**: Same-host redirects (including HTTP→HTTPS for the same host) are always followed.
- **R-WEB.8.4**: The redirect target's resolved IP is always checked against R-WEB.3.

### R-WEB.9: Audit log

- **R-WEB.9.1**: Every outbound tool request (approved, denied, or passed through in `allow` mode) **must** be written to the session audit log (today `web_egress.jsonl` in the log directory of R-LOG.1) with timestamp, tool, HTTP method, address, resolved domain, decision and matched pattern. **The log says where a request went, never what its address carried.** The address **must** be written in the audit form of R-LINK.9: scheme, host, port and path, and only the lengths of the query and the fragment. A user name and password **must** be left out, and the record says `credentials removed`. Signed links and tokens live in exactly those parts, and the log directory is by default inside the workspace, where a sandboxed command can read the file. An address ahma will not fetch (not `http` or `https`, or one that does not parse) **must** be written as its length only, with an empty domain, never as the text the tool received. What is written **must** pass through the redaction and the length bound of the execution audit log (R-HANDOFF.10). One function builds the form for this log and for the link broker's (`ahma_mcp::links::policy::audit_form_of`). The file is not yet rotated or swept: R-LOG.2 covers only the rolling logs.
- **R-WEB.9.2**: Structured JSONL, in the same session log as filesystem scope-grant events:
  ```json
  {"ts":"2026-06-24T12:00:00Z","kind":"web_request","tool":"fetch_webpage",
   "method":"GET","url":"https://api.github.com/repos/…","domain":"api.github.com",
   "decision":"approved-session","matched_pattern":"api.github.com"}
  ```
- **R-WEB.9.3**: Audit writes are best-effort and **must not** block the request.

### R-WEB.10: CLI management commands

Parallel to `ahma sandbox grant|list|revoke`:

| Command | Effect |
|---------|--------|
| `ahma egress allow <pattern>` | Add to `[web] always_allow`; show file path + line added |
| `ahma egress deny <pattern>` | Add to `[web] never_allow`; show file path + line added |
| `ahma egress list` | Show `default_policy`, `block_private_ranges`, all entries with provenance |
| `ahma egress revoke <pattern>` | Remove from `always_allow` or `never_allow`; show file path + line removed |
| `ahma egress check <url>` | Dry-run: report what decision the policy would make for this URL |

- **R-WEB.10.1**: `ahma egress allow` / `deny` **must** reject invalid patterns (bare `*`, TLD-level wildcards, private IPs) and warn on `http://` patterns.
- **R-WEB.10.2**: Every mutation command **must** print the settings file path and the exact line changed or added.

### R-WEB.11: TOML configuration schema

The `[web]` section of `~/.ahma/settings.toml`:

```toml
[web]
# "allow" (default) or "deny" (strict mode: prompt for unknown domains).
# Recommendation: use "deny" for any workspace handling sensitive data or credentials.
default_policy = "allow"

# Block loopback, RFC-1918, link-local, and cloud-metadata IP ranges.
# Enforced at DNS resolution time (not just pattern matching) to resist DNS rebinding.
# STRONGLY recommended: keep true. Setting false enables SSRF attacks against local services.
block_private_ranges = true

# "policy" (default), "block" or "prompt" (R-WEB.8.2).
on_redirect_to_new_domain = "policy"

# Domains always permitted without a runtime prompt.
# Syntax: exact ("api.github.com"), single-level wildcard ("*.github.com"),
#         scheme-qualified ("https://api.github.com"), port-qualified ("api.github.com:8080").
# Note: "github.com" matches github.com only — NOT api.github.com.
#       Add both "github.com" and "*.github.com" to allow all of GitHub.
always_allow = []

# Domains always blocked regardless of default_policy, always_allow, or session grants.
never_allow = []
```

- **R-WEB.11.1**: `[web]` uses `#[serde(deny_unknown_fields)]`, so a typo is a hard error.
- **R-WEB.11.2**: `ahma settings show` **must** validate every `always_allow` / `never_allow` pattern and reject the config with a clear error if any is invalid.
- **R-WEB.11.3**: The settings file is in the out-of-scope control plane `~/.ahma` (R5.4.8), so no sandboxed tool can read or modify it.

### R-WEB.12: Provenance and file confirmation

- **R-WEB.12.1**: `always_allow` / `never_allow` entries accept optional inline-table provenance; plain strings are also accepted and round-trip as plain strings:
  ```toml
  always_allow = [
    { pattern = "api.github.com", granted_at = "2026-06-24", note = "GitHub API for PR tooling" },
    "*.stackoverflow.com",
  ]
  ```
- **R-WEB.12.2**: A persistent grant made via TUI or CLI **must** confirm with the settings file's absolute path, the zero-based line number, and the full text of the line written:
  ```
  Persisted: ~/.ahma/settings.toml +47
    "api.github.com"
  Takes effect immediately for this session.
  ```

### R-WEB.13: No path-based restrictions (by design)

Path-based approval (`github.com/api/*` allowed, `github.com/login/*` denied) is **not supported**: query strings and request bodies carry data as well as paths do, redirects change the path after approval, and a path allowlist gives false confidence that other paths are blocked. The boundary is the domain operator. Path- or header-level control belongs in an HTTP proxy (the subprocess egress proxy, R-WEB.16).

### R-WEB.14: Implementation map

- **`WebPolicy`**, **`WebPattern`**, **`WebDecision`** (`ahma_common::web_policy`): the `[web]` settings, the validated pattern (R-WEB.4), and the verdict for a URL.
- **`WebApprovalCoordinator`**, **`WebApprovalRequest`**, **`WebApprovalDecision`** (`ahma_common::web_approval`): per-domain prompt dedup (R-WEB.7), session grants and denies; `persist_web_allow` writes an "always" answer.
- **Fetching**: `fetch_webpage` uses `ahma_harness_tools::fetch_webpage_with_redirect_guard`, whose resolver blocks private addresses on every hop (R-WEB.3) and whose `RedirectDomainGuard` decides each redirect to a new host by `on_redirect_to_new_domain` against the live policy (R-WEB.8). Every ahma-originated outbound HTTP request made on an agent's behalf **must** use this path, never a bare `reqwest::Client`.
- The TUI's `draw_web_approval_modal` follows `draw_scope_grant_modal`: drawn last, `[n]` the default, Enter/Esc deny.

### R-WEB.15: Interaction with other approval systems

- **R-WEB.15.1**: Web domain approval is **independent** of tool-level approval (`ahma_core::approvals`): approving `fetch_webpage` approves no domain.
- **R-WEB.15.2**: Web domain approval and filesystem scope grants are independent; the two coordinators are not coupled.
- **R-WEB.15.3**: When one call needs both, the prompts are queued and shown in sequence; each decision is independent.

### R-WEB.16: Subprocess egress sandbox (`--restrict-network` proxy)

> User guide: `docs/network-egress.md`.

Covers HTTP traffic from **sandboxed subprocesses** when `--restrict-network` / `[network] restrict = true` is set; the ahma process itself is governed by R-WEB.1–R-WEB.15. Off by default (R-PERM.5.3 explains why).

- **R-WEB.16.1**: With restriction on, `ahma serve` **must** bind an HTTP proxy to a random localhost port and inject `HTTP_PROXY`, `HTTPS_PROXY` and `NO_PROXY=127.0.0.1,::1,localhost` into the subprocess environment. A command run through a terminal hook (`ahma hooks run-shell`) **must** get the same proxy, for that command's lifetime, from the same code (`server::maybe_start_egress_proxy`). Until 2026-11-26 only `ahma serve` started it, so a harness's Bash commands had the whole network whatever `[network] restrict` said, and nothing disclosed it. There is no MCP peer to ask on that path, so an unlisted host is refused (R-WEB.16.8's no-peer answer). Asking through the harness dialog is planned. Status: tests-pass (`a_hooked_command_goes_through_the_egress_proxy_when_restricted`).
- **R-WEB.16.2**: Requests to domains **not** on the effective allowlist (`[network] allow` ∪ enabled profiles' hosts, R-PERM.5.3) **must** get `407 Proxy Authentication Required` (CONNECT / HTTPS) or `403 Forbidden` (plain HTTP), with a plain-text body naming the host and, for a host only missing from the allow list, the one command that allows it (`ahma network allow <host>`); a host refused for its address (R-WEB.16.5) is named with the reason and no command. An earlier version of this rule sent an empty body so the agent could not detect the proxy from error content. That hid nothing — the proxy is in the command's own `HTTP_PROXY` — and left a blocked agent nothing to tell the human (owner decision, 2026-11-01).
- **R-WEB.16.3**: Allowlist entries use the host-pattern syntax of R-WEB.16.9. An empty effective allowlist means deny all.
- **R-WEB.16.4**: The proxy **must not** decrypt HTTPS (no MITM): CONNECT tunnels are forwarded for approved domains and rejected otherwise.
- **R-WEB.16.5**: The proxy applies the private-range block (R-WEB.3.1) regardless of allowlist.
- **R-WEB.16.12** (macOS kernel rule): the Seatbelt rule confining outbound IP **must** name the proxy as `(remote ip "localhost:<port>")`. SBPL accepts only `*` or `localhost` as a `remote ip` host. Until 2026-11-26 the rule named `127.0.0.1:<port>`, which `sandbox-exec` refuses outright, so on a real macOS host every command under `--restrict-network` failed to start. That failure was closed, not open, but the feature did not work, and tests that compared profile text could not see it. The profile is now loaded by the kernel in a test: `a_restricted_network_profile_is_one_the_kernel_accepts` (macOS CI).
- **R-WEB.16.13** (local services under restriction): a restricted command **must** reach services on this machine without reaching anything else directly.
  - macOS: every `localhost` port is allowed after the outbound deny (`(remote ip "localhost:*")`), except Docker's TCP API ports 2375 and 2376, denied after it: the daemon answers there without authentication, a complete escape like its socket (R-HANDOFF.6). **tests-pass**: `network_rules_reflect_egress_proxy_addr`; kernel-loaded: `a_restricted_command_reaches_local_services_but_not_dockers_tcp_api` (macOS CI).
  - Linux: Landlock matches the port and never the address, so only the proxy's port is open, plus `[network] local_ports`. Each listed port is open to every host; startup **must** say so (`local_ports_disclosure`). **tests-pass**: `red_team_restricted_network_opens_a_local_port_only_when_listed` (Linux 6.7+ CI), `local_ports_are_disclosed_with_what_they_open`.
  - A local service that forwards to the internet (a local proxy, a browser's debugging port) is an exit ahma cannot see; the docs say so.
- **R-WEB.16.14** (git over SSH under restriction): ssh does not read `HTTP_PROXY`, so while restriction is on every command on macOS and Linux **must** get a `GIT_SSH_COMMAND` whose `ProxyCommand` is `ahma ssh-proxy <proxy> %h %p`, set after the scrub that drops an inherited one. The helper asks the proxy for a `CONNECT host:port` tunnel and relays ssh's stdin and stdout; the proxy decides as for HTTPS. It is std-only and dispatched in `main` before any runtime, like the link helper (R-LINK.1), since it runs inside the command's sandbox. A host with characters that could split the request is refused before connecting; an `ahma` path that would need more than single quotes leaves the variable unset, with a warning. Plain `ssh` is not covered. **tests-pass**: `an_allowed_host_is_tunnelled_through_the_proxy`, `an_unlisted_host_is_refused_with_the_command_that_allows_it`, `git_ssh_command_names_the_helper_and_the_proxy`; end to end, `a_hooked_git_over_ssh_goes_through_the_egress_proxy_when_restricted` (fails without the variable).
- **R-WEB.16.6**: QUIC (HTTP/3) is not intercepted by an HTTP proxy. On macOS the Seatbelt rule confining outbound IP to the proxy also stops direct QUIC; on Linux (Landlock filters TCP only) and Windows it does not, so tools that speak HTTP/3 **should** have it disabled in their own configuration.
- **R-WEB.16.7**: `ahma_mcp::egress::EgressGrants` computes the effective allowlist, `EgressAllowlist` holds it, and `HostPattern` is the single matcher. No second matcher may be introduced.
- **R-WEB.16.8** (interactive approval, R-NET): When a subprocess reaches a domain not in `[network] allow`, the proxy **must** raise an MCP `elicitation/create` prompt at the attached peer before denying, offering R-WEB.5's three tiers (`once` / `session` / `always`, persisted to `[network].allow`) plus `deny`. Concurrent connections to an in-flight domain are not double-prompted (R-WEB.5's dedup). With no peer, no elicitation capability, a timeout or a decline, the connection **must** fail exactly as R-WEB.16.2. A denied or unanswerable prompt is cancelled, not left in flight, so a later connection (e.g. once a capable client attaches) may re-ask.
- **R-WEB.16.9** (host matching): Matching **must** be **label-boundary-anchored**, never a substring or suffix test. Both sides are ASCII-lowercased and one trailing root dot is stripped; `crates.io` matches only itself, and `*.crates.io` matches exactly one more non-empty label (not the apex, not `a.b.crates.io`). A suffix test would let `evilcrates.io` match `crates.io`.
  - Non-ASCII hostnames **must** be **rejected**, not folded to punycode: `сrates.io` with a Cyrillic `с` looks identical to the real entry.
  - A malformed entry **must** be dropped with a warning, never coerced into something that matches.
  - "With `restrict = true` and an empty `allow`, all egress is denied" holds only when there are **also** no profile-contributed hosts (R-PERM.5.3); any statement of the deny-all condition **must** name both halves.
- **R-WEB.16.10** (session precedence): A per-session decision from R-WEB.16.8 (grant or deny) **must** be consulted before the static allowlist. A session deny **must** block a domain even if the allowlist covers it, and is answered from the coordinator's in-memory state without a DNS lookup.
- **R-WEB.16.11** (`network_grant` MCP tool): the agent-facing tool for proposing grants to `[network].allow` in `~/.ahma/settings.toml`, with `sandbox_grant`'s two-phase model: preview-only when `confirm: false` (default); a hard denylist refusing blanket `*`, localhost/local domains and private/loopback/cloud-metadata IPs (`169.254.169.254`) even with confirmation. `confirm: true` **must never** persist on its own for any client: when the client declared the MCP `elicitation` capability it prompts there and persists only on explicit human approval; otherwise (the in-process agent, a client with no prompt, a headless harness) it returns the `ahma network allow <host>` instruction for the human to run, and is **not** assumed to have been gated by the client. Human-approved grants apply immediately to the live session and are audit-logged under kind `net-host` with the chosen tier; only `always` is appended to `[network].allow` — `session` (or an out-of-spec `once`, which has no connection to bind to) lasts until the session ends and writes nothing. A timeout or broken prompt is reported as unanswered, never as a decline, and a decline tells the agent not to ask again.

### R-LISTEN: Listening sockets

> User guide: `docs/network-egress.md` ("Listening for connections").

- **R-LISTEN.1**: **Listening is not restricted, and every scope surface says so.** A sandboxed command may listen on any address. A server it starts on every interface (`0.0.0.0`, the default for Next.js, Spring Boot, a Go `:8080` and many others) can be reached by any device on the networks this machine is on. This **must** be disclosed on every R5.4 scope surface (startup, `status`, TUI; R-PERM.5.1), with what to do instead: bind `127.0.0.1`.
- **R-LISTEN.2**: **Why not a grant.** "Loopback only, every interface on request" was specified (0.22.1) and disproved on macOS CI runners before it shipped:
  - `(deny network-bind (local tcp "*:*"))` refuses every TCP bind, but no rule re-allows loopback: `(local tcp "localhost:*")` never matches `127.0.0.1` or `::1`, a literal IP is a syntax error ("host must be * or localhost"), and the `ip`/`tcp4` deny forms refuse nothing.
  - `(deny network-inbound (remote tcp "*:*"))`, with or without a localhost allow, has no effect: a server inside the profile served a LAN address exactly as it served loopback.
  - Landlock filters binds by port only, and Windows has no filter.

  So the only enforceable rule refuses all listening, localhost included, which would break every local test server. A real boundary needs a privileged network filter (a macOS Network Extension or pf anchor, Linux nftables), which is a separate design.

---

## 4.7 Outbound HTTP (R-HTTP)

All outbound HTTP — to model providers, the per-user hub, external MCP servers, GitHub and web
pages — goes through `ahma_common::http_retry`, which owns retry (R-HTTP.1–2) and failure wording
(R-HTTP.3).

- **R-HTTP.1 — Retry with backoff.** Every outbound HTTP request retries transient failures with
  capped exponential backoff and jitter (default: 3 retries, 500 ms doubling to 8 s), through
  `send_with_retry`. A server's `Retry-After` is honoured as a floor, capped at 60 s so a
  confused server cannot park a request indefinitely.
- **R-HTTP.2 — Retry only what is safe, and decide it from types.** A failure is classified once,
  from the `reqwest` error kind or the status code, never from rendered text:
  - *Not delivered* (refused connection, DNS, TLS handshake) and *throttled* (429, 503): always
    retried — the server did nothing, or asked to be asked again.
  - *Interrupted* (timeout, dropped connection, 408/500/502/504): retried only for idempotent
    requests — GETs, `tools/list`, downloads, LLM completions. **Never** for `tools/call`,
    `initialize` or `sampling/createMessage`: a tool may already have run, and each
    `initialize` that arrives creates a session.
  - Any other 4xx, a decode error, or a policy refusal (the `fetch_webpage` SSRF guard): never
    retried.
  - A model on this machine gets no timeout retries: re-sending makes a slow local model start
    reading its prompt again (`ahma_tui` R24.10.8).
  - Whether a failure is transient travels as a typed flag to whoever decides on a further
    retry (the TUI's one automatic chat retry reads `HubRelay::AgentError.transient`).
- **R-HTTP.3 — A failure leads with a plain summary.** What a person reads first names the
  service that is not working and its state, in plain words ("Couldn't reach your local model
  server at localhost:11434."); then, where the call site knows, what to do; then `Details:`
  with the full technical cause chain and the number of attempts. `ServiceError` renders this
  shape and rides inside `anyhow` chains, so every surface — CLI, TUI, MCP tool errors, agent
  events — finds it with `find_service_error` / `user_message` and shows the same thing. Errors
  that are not a service failure render their full chain (`{:#}`), never only the outermost
  context.
- **R-HTTP.4 — Not covered.** Re-opening a dropped SSE stream (stream resumption is its own
  design, R8.6.4), the `--restrict-network` egress proxy (a proxy must not retry on its client's
  behalf), best-effort health probes that already poll, and `xtask` (developer tooling).

## 4.8 Cryptography (R-CRYPTO)

ahma chooses its own cryptography in a few places: the TLS it speaks, the certificates it
makes, and the signatures it checks. In December 2026 the US government advised moving to
post-quantum cryptography at once, after discoveries that weaken some classical algorithms,
and browsers began to distrust ECDSA P-256 authority keys. These rules keep what ahma chooses
on the safe side of that change, and make a silent step backwards fail a check.

- **R-CRYPTO.1 — One crypto provider, and it is `aws-lc-rs`.** No crate in the workspace,
  `xtask` included, may put `ring` in the compile graph of a platform CI builds. `ring` has no
  post-quantum algorithms, so a connection it serves cannot use a hybrid key exchange; it is
  also a second native build and a second copy of every primitive in every binary. It arrives
  only through a dependency's default features, so it is kept out by feature and version
  selection. `scripts/check-dependency-graph.sh` enforces this.
- **R-CRYPTO.2 — TLS prefers a hybrid post-quantum key exchange, whatever the cargo features.**
  Every `rustls` in `Cargo.lock` is 0.23.48 or newer. From that release the `aws-lc-rs` provider
  offers `X25519MLKEM768` first on every connection and ranks P-384 first among the classical
  groups. Before it, the preference depended on the `prefer-post-quantum` feature, which a
  dependency that sets `default-features = false` drops without any error. The same script
  enforces the floor.
- **R-CRYPTO.3 — ahma states its own key-exchange order, in one place, and a handshake test
  checks it.** `ahma_common::tls_profile` lists the groups every TLS connection offers:
  `X25519MLKEM768`, then `secp384r1`, then `X25519`, then `secp256r1`. Both binaries install
  it as the process-wide `rustls` default before anything else touches TLS, so every HTTPS
  client inherits it with no change where the client is built; a server ahma runs (the QUIC
  listener) is given the stricter list of R-CRYPTO.6 explicitly. A library default is somebody else's decision and can
  change in a patch release, so the order is pinned by a test, and two more tests run real
  handshakes (one in memory, one through a `reqwest` client and a socket) and assert that the
  group negotiated is the hybrid.
  - The 256-bit curves are last, and are there only because servers ahma depends on accept
    nothing else. Measured 2026-12-18: `github.com`, `api.github.com`,
    `raw.githubusercontent.com`, `uploads.github.com`, `codeload.github.com` and `ghcr.io`
    refuse a handshake that offers only the hybrid and P-384, and accept `X25519` or
    `secp256r1`. Without those two groups `ahma update` cannot reach its own releases.
    Remove them when those hosts take a stronger group.
  - No other TLS stack. `native-tls`, `openssl` and `openssl-sys` are banned in `deny.toml`:
    a connection made through one of them never sees this profile.
  - A second provider installed before ahma's is reported, never silently accepted.
- **R-CRYPTO.5 — TLS 1.3 is the floor; TLS 1.2 is the user's decision, host by host, and is
  announced.** TLS 1.2 cannot carry a hybrid key exchange, so a connection that uses it is
  exposed to being recorded now and decrypted later.
  - The profile of R-CRYPTO.3 has no TLS 1.2 cipher suite. A client built on it does not
    offer TLS 1.2 whatever its builder asks for, so nothing in the path can talk it down.
    Measured 2026-12-18: every host ahma reaches by default (GitHub, Sigstore, crates.io,
    the hosted model providers) completes a TLS 1.3 handshake on this profile.
  - A refusal explains itself. `tls_profile::explain_failure` gives the host, the reason and
    the one command that allows it, and `http_retry` shows that in place of the raw error
    and does not retry: the same server gives the same answer. A server that answers with a
    bare `handshake_failure` alert, which is what an OpenSSL-based TLS 1.2-only server sends,
    has not said why, so the text says the TLS version is the usual reason, not the reason.
  - `tls.allow_tls12` in `~/.ahma/settings.toml` (security tier: a repository cannot set it,
    the agent cannot write it) lists hosts that may use TLS 1.2. An entry is one host name or
    IP address; a URL, a port or a wildcard is dropped with a warning, never widened.
  - The list is enforced inside the handshake, per host. A client built with
    `tls_profile::http_client_builder` can speak TLS 1.2 once hosts are listed, and its
    certificate verifier refuses a TLS 1.2 handshake with any host that is not on the list,
    before the client sends its key or a byte of the request. A listed host that offers
    TLS 1.3 still gets TLS 1.3 and the hybrid.
  - Every client for a host the user chose is built that way: pages fetched, model
    providers, MCP servers, and GitHub for `ahma update` (behind a proxy that inspects TLS,
    GitHub is only as new as the proxy).
  - The first TLS 1.2 handshake with a listed host in a process logs a warning that the
    connection is not post-quantum hardened, and `tls_profile::tls12_hosts_used` keeps the
    list for any surface that reports it.
- **R-CRYPTO.6 — Where ahma is the server, the profile is strict.** The QUIC (HTTP/3)
  listener of `ahma serve http` is the one TLS server ahma runs. Its clients are ahma's own,
  so nothing is kept for the sake of a peer ahma does not control.
  - **Hybrid key exchange only.** The listener offers `X25519MLKEM768` and no classical
    group (`tls_profile::local_listener_provider`). A client with no hybrid group is refused,
    not served with less; it stays on the bridge's loopback HTTP/2 or HTTP/1.1 listener,
    which is where it would be if QUIC were off.
  - **Certificates are ECDSA P-384, signed with SHA-384**, both the one stored in
    `~/.ahma/tls` and the ephemeral one used when that directory cannot be written
    (`local_tls::generate_self_signed`, the only place a certificate is made).
  - **A stored P-256 certificate is replaced on load.** That is what ahma generated before
    this rule. `ahma serve http` replaces it when it starts and logs one warning that says
    why, and that a server started earlier keeps the old certificate until it restarts.
    `ahma tls status` names the key and says the same. A key of any other kind was not
    generated by ahma and is left alone.
  - **No early data (0-RTT).** Early data can be replayed by whoever recorded it, and no
    client ahma ships sends any, so the listener accepts none.
  - The private key file is created with mode `0600`, not written and then restricted.
- **R-CRYPTO.4 — The inventory: every algorithm ahma chooses, and where each stands.** A
  change to one of these is a change to this table in the same PR.

  | Where | What ahma uses today | Standing |
  |---|---|---|
  | TLS key exchange, every client | R-CRYPTO.3's four groups, hybrid first | Hybrid wherever the server has it. Classical against a server that does not: GitHub today. |
  | TLS key exchange, QUIC listener | `X25519MLKEM768` only (R-CRYPTO.6) | Good: hybrid or no connection. |
  | TLS protocol version, outbound | TLS 1.3 only; TLS 1.2 for hosts listed in `tls.allow_tls12`, with a warning (R-CRYPTO.5) | Good. A listed host is not post-quantum hardened, and ahma says so. |
  | TLS protocol version, QUIC listener | TLS 1.3 only, no early data (R-CRYPTO.6) | Good. |
  | Certificates ahma generates (`~/.ahma/tls`, the QUIC listener) | Self-signed ECDSA P-384 with SHA-384; a stored P-256 one is replaced on load (R-CRYPTO.6) | Classical, at the strength the NSA's interim list keeps. A certificate signature is not exposed to record-now-decrypt-later. |
  | Release verification (`ahma verify`, `ahma update`) | Sigstore: ECDSA P-256 keys for Fulcio, Rekor and the certificate-transparency log, SHA-256 digests; plus `RELEASE-MANIFEST.sig`: ML-DSA-87 over SHA-512 digests | Dual-family: Sigstore proves GitHub OIDC build provenance (classical), and both `ahma update` and `ahma verify` also require an ML-DSA-87 signature over a SHA-512 manifest of every release archive and raw binary under a key pinned in the binary (`2027a`, required from `0.24.0`; R-SIGN.6). |
  | MTDF bundle signing (`ahma bundle sign`, `ahma bundle verify`, `tools.trusted_bundle_keys`) | ML-DSA-87 over a canonical SHA-512 manifest (`ahma_bundle/SPEC.md`); unsigned SHA-256 manifest kept on `ahma bundle checksum` for corruption-only checks | Post-quantum tamper-evidence when verified against an external ML-DSA-87 public key or enforced at load via `tools.trusted_bundle_keys` (security tier). |
  | SSH key broker, signing from a key file | Ed25519 and ECDSA P-384 (R-CRED.12) | P-384 is not listed for replacement. Ed25519: no public break; the NSA lists EdDSA for replacement, and the first consent for a key says so. |
  | SSH keys used through the human's agent | Whatever the key is | ahma does not choose it. A P-256 key or an RSA key under 3072 bits gets one line at consent (R-CRED.12). |
  | SSH key broker, checking a host key | Ed25519, ECDSA P-256 and P-384, RSA with SHA-2; SHA-1 signatures refused | Follows what the host offers. |
  | Session tokens and tab secrets | 122 or 244 random bits (one or two version-4 UUIDs), compared in constant time | Not affected: no public-key mathematics. |
  | Browser pairing code | 8 characters of 5 bits, single use, with a miss limit | Not affected: strength is the miss limit, not the length. |
  | File digests (`SHA256SUMS`, audit records) | SHA-256 | Not affected by quantum search in practice; SHA-384 or SHA-512 wherever a new format is introduced. |

- **R-CRYPTO.7 — What could change these choices is written down, with what would change
  it, and re-read at every release.** Several rows of the inventory are right only while
  something outside ahma stays as it is: Ed25519 has no public break, GitHub's hosts offer no
  hybrid group, no client can use a post-quantum certificate, a newer `rustls` is still inside
  the dependency age gate. `docs/crypto-posture.md` holds the **watch list**: each such fact,
  and the change to ahma that follows when it stops being true. The release procedure
  (`/ahmadev release`) **must** re-read the list before the version is chosen, and either
  confirm each line or open a change, and record the date on the page. A choice that depends
  on outside news and is not on the list is a defect in the list.

## 5. Tool Definition (MTDF Schema)

### 5.1 Basic Structure

```json
{
  "name": "cargo",
  "description": "Rust's build tool and package manager",
  "command": "cargo",
  "enabled": true,
  "timeout_seconds": 600,
  "subcommand": [
    {
      "name": "build",
      "description": "Compile the current package.",
      "options": [
        { "name": "release", "type": "boolean", "description": "Build in release mode" }
      ]
    },
    { "name": "add", "description": "Add dependencies to Cargo.toml" }
  ]
}
```

### 5.2 Key Fields

| Field | Description |
|-------|-------------|
| `command` | Base executable (e.g., `git`, `cargo`) |
| `subcommand` | Array of subcommands; final tool name is `{command}_{name}` |
| `synchronous` | Deprecated (R2.3): `true` makes each call wait for its operation, as `blocking: true` does; omit it — `tools.execution_mode` decides |
| `options` | Command-line flags (e.g., `--release`) |
| `positional_args` | Positional arguments |
| `format: "path"` | **CRITICAL**: Any path argument **must** include this for security validation |

### 5.3 Sequence Tools

Sequence tools chain several commands into one workflow:

```json
{
  "name": "rust_quality_check",
  "description": "Format, lint, test, build",
  "command": "sequence",
  "step_delay_ms": 100,
  "sequence": [
    { "tool": "cargo_fmt", "subcommand": "default", "args": {} },
    { "tool": "cargo_clippy", "subcommand": "clippy", "args": {} },
    { "tool": "cargo_nextest", "subcommand": "nextest_run", "args": {} },
    { "tool": "cargo", "subcommand": "build", "args": {} }
  ]
}
```

### 5.4 Tool Availability Checks

```json
{
  "availability_check": { "command": "which cargo-nextest" },
  "install_instructions": "Install with: cargo install cargo-nextest"
}
```

### 5.5 Livelog Tool Type

`"tool_type": "livelog"` turns a long-running log-streaming command into an LLM-powered monitor. Usage guide: [docs/live-log-monitoring.md](docs/live-log-monitoring.md); a ready-to-use example is [`.ahma/android-logcat.json`](.ahma/android-logcat.json).

| Field | Required | Default | Description |
|-------|----------|---------|-------------|
| `tool_type` | No | `"command"` | Set to `"livelog"` to activate the LLM pipeline |
| `livelog` | Yes (when `tool_type=livelog`) | — | `LivelogConfig` block (see below) |

**`LivelogConfig` fields:**

| Field | Required | Default | Description |
|-------|----------|---------|-------------|
| `source_command` | Yes | — | Executable to run as the log source (e.g. `"adb"`, `"tail"`, `"ssh"`) |
| `source_args` | No | `[]` | Arguments for the source command |
| `detection_prompt` | Yes | — | Plain-English description of what to look for (passed verbatim to the LLM) |
| `llm_provider` | Yes | — | `LlmProviderConfig` block |
| `chunk_max_lines` | No | `50` | Flush chunk to LLM after this many lines |
| `chunk_max_seconds` | No | `30` | Flush chunk to LLM after this many seconds even if not full |
| `cooldown_seconds` | No | `60` | Minimum seconds between consecutive alerts (prevents alert storms) |
| `llm_timeout_seconds` | No | `30` | Maximum seconds to wait for the LLM to respond |

**`LlmProviderConfig` fields:**

| Field | Required | Description |
|-------|----------|-------------|
| `base_url` | Yes | OpenAI-compatible API base URL (e.g. `http://localhost:11434/v1` for Ollama, `https://api.openai.com/v1`) |
| `model` | Yes | Model identifier (e.g. `llama3.2`, `gpt-4o-mini`) |
| `api_key` | No | Bearer token. Omit for local models |

**Pipeline:**

1. `tools/call` creates an operation and returns its `operation_id` immediately.
2. A background task spawns `source_command source_args` inside the sandbox scope (R9).
3. stdout and stderr lines accumulate into a chunk, sent to the LLM with the `detection_prompt` at `chunk_max_lines` lines or `chunk_max_seconds` seconds, whichever comes first.
4. The LLM answers `"CLEAN"` (case-insensitive) or a brief summary of the issue.
5. On an issue, if the cooldown has elapsed since the last alert, an `Alert` event on the operation is pushed to the client as `notifications/progress`.
6. The pipeline runs until the source exits or the client calls `cancel <operation_id>`.

**Example** (Android logcat via Ollama):

```json
{
    "name": "android-logcat",
    "description": "Monitor Android logs with LLM-powered crash detection.",
    "command": "adb",
    "tool_type": "livelog",
    "enabled": true,
    "livelog": {
        "source_command": "adb",
        "source_args": ["-d", "logcat", "-v", "threadtime"],
        "detection_prompt": "Look for crashes (FATAL EXCEPTION, NullPointerException), ANR errors, or any ERROR/FATAL log line indicating a real problem.",
        "llm_provider": { "base_url": "http://localhost:11434/v1", "model": "llama3.2" },
        "chunk_max_lines": 50,
        "chunk_max_seconds": 30,
        "cooldown_seconds": 60
    }
}
```

**Security:** `llm_provider.base_url` is an outbound call from the ahma process carrying log data; use a localhost endpoint (e.g. Ollama) unless sending logs to an external service is intended.

### 5.6 Extension tool types

Beyond the built-in `tool_type`s, a runtime-registered handler can serve a tool whose
`tool_type` names it (`register_extension_handler` / `get_extension_key`). No handler ships
in the product.

### 5.8 Task Vault

`--task-vault <dir>` runs a session inside a task vault, which sets that session's sandbox scopes. Requirements: [ahma_vault/SPEC.md](ahma_vault/SPEC.md); user guide: [docs/task-vault.md](docs/task-vault.md).

---

## 6. Usage Modes

### 6.1 STDIO Mode (Default)

`ahma serve stdio` is the IDE-facing MCP frontend; it proxies to the per-user hub (R-HUB.1), which runs the session in its own sandboxed worker (R-HUB.4).

```bash
ahma serve stdio
ahma serve stdio --tools python,git,github,fileutils,simplify   # add bundled tool definitions
```

Built-in tools (`BuiltinTool::ALL`) are always available. **Tool loading priority**: when an `.ahma/` directory exists (auto-detected or `--tools-dir`), **all** its definitions are loaded regardless of bundle flags. Bundle flags (`--tools …`) additionally activate definitions compiled into the binary as **fallbacks**; a local definition overrides a bundled one of the same name. With no `.ahma/` and no `--tools-dir`, only bundle-flag tools and built-ins are available.

### 6.2 HTTP Bridge Mode

`ahma serve http` starts an operator-owned Streamable HTTP server, separate from the per-user hub (R-HUB.1); each session gets its own sandboxed worker (R-HUB.4, R10). Transport details: §7.

```bash
ahma serve http                                   # 127.0.0.1:3000
ahma serve http --sandbox-scope /path/to/project  # explicit scope for every session
ahma serve http --port 8080
```

| Method | Endpoint | Description |
|--------|----------|-------------|
| POST | `/mcp` | JSON-RPC requests |
| GET | `/mcp` | SSE stream for notifications |
| GET | `/health` | Health check |
| DELETE | `/mcp` | Terminate session (with `Mcp-Session-Id`) |

### 6.3 CLI Mode

```bash
ahma tool run cargo_build -- --release   # execute a single tool command
```

### 6.4 List Tools Mode

```bash
ahma tool list -- /path/to/ahma serve stdio --tools-dir ./tools
ahma tool list --http http://localhost:3000
ahma tool validate .ahma/
```

---

## 6.5 Installation, Setup, and Uninstall

### R-SETUP: `ahma setup` Wizard

`ahma setup` installs all integrations (MCP server entries, terminal hooks, agent skills, TLS certificates) into the user's AI tool configurations.  Without flags it runs an interactive wizard; with `--auto` it installs everything silently.

**R-SETUP.1 — Hooks and the MCP server are complementary.** Terminal hooks and the ahma MCP server are **designed to run together** and sandbox different command streams: the MCP server provides the named async tools the agent calls explicitly (`run_terminal_command`, `file-tools`, `git`, …) with output capture and monitoring, while terminal hooks transparently sandbox the shell commands the agent runs through its **native** terminal/Bash tool (which never pass through MCP and would otherwise run unsandboxed). In `auto` mode hooks activate precisely **because** an ahma MCP server is configured. A command is wrapped at most once (already-wrapped commands and MCP tool calls are passed through untouched), so there is no double-execution. `ahma hooks status` therefore reports both being active as an informational note (not a warning), with the only tradeoff being a small per-command sandbox cold-start for the hooks path. Dropping hooks is optional and only advisable when the agent never uses its native terminal.

**R-SETUP.2 — Command timeout.** The default tool/command execution timeout is `1800` seconds (`tools.timeout_secs`, 30 minutes). It is configurable via the `--timeout` CLI flag (highest priority) or `tools.timeout_secs` in `settings.toml`, and applies to MCP tool calls and to hook-wrapped shell commands the harness runs in the foreground without a limit of its own; individual tools may shorten it via `timeout_seconds` in their JSON definition.
  - **R-SETUP.2.1 — The harness owns a hooked call's lifetime.** The hook **must** read what the harness declared about the call — Claude Code's `run_in_background` and `timeout` (ms), Codex's `timeout_ms` — carry it to `run-shell`, and never end the call sooner than the harness would. A background call has no ahma limit unless `tools.background_timeout_secs` (default `0`, none) sets one; a foreground call takes the harness's declared limit, else `tools.timeout_secs`. Field case: a project script that waits up to a day for a human, started with `run_in_background`, was killed at the 1800 s foreground limit and its answers were lost.
  - **R-SETUP.2.2 — A command ahma ends says so.** A hooked command stopped at ahma's limit **must** begin its result with `ended by ahma after N s (<setting>)`, then the one fix a hook caller can apply (run it in the background, or the setting and value to raise), then the output it printed before it was stopped — which **must** be kept, not discarded with its reader tasks. The MCP surface keeps its own advice (`timeout_seconds` for one call).
  - **R-HOOK-SHELL — A hooked command runs in the harness's own shell.** The agent wrote the command for the shell its harness runs, so the hook **must** run it in that shell inside the sandbox, not in the platform default. For Claude Code that is its documented order: `CLAUDE_CODE_SHELL` when it names a working bash or zsh, else `$SHELL` when that does; past those ahma keeps its platform default rather than guess (`hooks::claude_code_shell`). The hook passes it to `run-shell` as `--harness-shell`, and `run-shell` **must** accept only an existing bash or zsh from that flag, since anyone can write the command line (`hooks::run_shell_program`); every other harness, and Windows, keeps `platform_shell_program()`. Field case (2026-11-23): on macOS the hook ran every Claude Code command with `/bin/bash` 3.2, which mis-scans a quoted heredoc inside `$(…)`, so `gh pr create --body "$(cat <<'EOF' … doesn't … EOF)"`, which the user's zsh parses, failed with "unexpected EOF while looking for matching" a quote.

**R-SETUP.3 — Setup proposes a plan; the human applies it one item at a time.** `ahma setup --plan` **must** show the changes this folder and this machine suggest, change nothing, and say `No changes proposed` once they are in effect. Each item **must** carry its source, a question the human answers, why it is proposed, what saying yes gains (benefit), what it risks and what it does not open (risk), the exact change (`key: before -> after`), and the one command that undoes it.
  - **R-SETUP.3.0 — Plain words, written by ahma.** The question, benefit and risk are written from the change itself by one function (`setup_plan::explain`), whoever proposed it, so a detector, a model, a typed request and a take-back are worded alike and no proposer captions its own change. For every change ahma raises itself (detectors, the installation check, doctor fixes, grants, hosts, take-backs) they **must not** name a setting key, a detector id or a config table: a person who has never read ahma's docs answers from them, and the key is one step away (R-SETUP.4.7). A change the user or a model named by its key keeps the key in its question, since that is what was asked about. A convenience (a source reader) is marked optional and asked after the changes that stop something failing.
  - **R-SETUP.3.1 — A closed set of changes.** Every proposal, from whatever source — a deterministic detector, a doctor finding, the user's request, a model's suggestion — is one of: set, unset, add to or remove from a setting; grant a folder; allow a network host; refresh the MCP entries; apply a doctor fix. Nothing else can be proposed.
  - **R-SETUP.3.2 — One gate.** Every proposal **must** pass the same validation before it is shown *and* again before it is applied (the files may have changed between): the key exists and the value fits its type; the trust tier fits the file (R-CFG10.6); a ledger key is refused with its dedicated command (R-CFG10.7); a folder passes the hard grant denylist (R5.4.5); a host passes the same denylist as the agent-facing `network_grant`. A refused proposal is listed with its reason, never applied.
  - **R-SETUP.3.3 — Each item on its own `y`.** There is no "apply all": every item has its own answer, and a `y` on one never applies another. (The guided view applies the yeses together after the last answer, R-SETUP.4.7; `ahma setup --plan --apply` applies each as it is answered.) Applying goes through the existing audited writer (R-CFG10.5, R-PERM.2.1), and two proposals to one list (`tools.source_readers`) merge when applied, so neither overwrites the other.
  - **R-SETUP.3.4 — Detectors are deterministic and read-only**, shared by every surface (R-DOCTOR.1): a local model file or inference dependency proposes `sandbox.allow_gpu`; a script named in a "definition of done" section of AGENTS.md or CLAUDE.md that exists inside the project proposes one `tools.source_readers` entry — a *script* being a file that starts with `#!` or has a script extension (`sh`, `bash`, `zsh`, `fish`, `ps1`, `cmd`, `bat`, `py`, `rb`, `pl`), so a manifest or document the section merely mentions (`crate/Cargo.toml`) is never offered as a command that "only reads sources". A script whose file name says it writes (a whole word such as `gen`, `generate`, `fmt`, `format`, `fix`, `install`, `update`, `bump`, `release`, `setup`, `clean`) or any of whose lines the edit guard's own classifier calls a rewrite (R2.7.8: `cargo fmt`, `go generate`, `sed -i`, `npm install`, …) **must not** be offered: setup is asking the human to vouch that it only reads, and must not ask about one it can see writes (field case: `scripts/generate.sh`). The entry goes in this repository's settings file when the folder has a `.ahma` directory, since the path means nothing in another project, and in the user's file otherwise (setup never creates `.ahma`, R-CFG10.6); the risk says which. A project script the edit guard recorded holding an agent's edits (R2.7.8) is offered the same way, by the same checks, with how many runs it held, though no instructions file names it (`seen while your AI agent worked here`); a script both named and recorded is offered once. A toolchain the project uses whose profile is off proposes turning it on. They search a bounded depth and skip dependency and build folders, never follow a script out of the project, and never guess `tools.long_running`.

**R-SETUP.4 — `ahma setup` opens a guided view; the plan is its front door.** In a terminal, `ahma setup` with no option **must** open the TUI on `/setup` (the same view as `/setup` inside `ahma tui`); `--cli`, `--auto`, an item flag (`--mcp`, `--hooks`, `--skills`, `--tls`), `--plan`, or no terminal **must** keep today's line-mode behaviour, so scripted and piped use is unchanged. The installers run the line wizard from a terminal and so **must** pass `--cli` wherever the binary supports it.
  - **R-SETUP.4.1 — The proposals first, the reference behind them, one folder.** The view **must** open on the first proposed change (R-SETUP.4.7), or on "nothing to change" when there is none, and offer the reference behind one key (`d`). Together the view **must** show: the installed integrations and the command that (re)installs each; every setting with its value, where the value comes from (`repo`, `you`, `default`) and its trust tier, defaulting to the ones that differ from the default; everything granted or switched on (folders, hosts, tool approvals, bundles, profiles, switches), each with how it is taken back; and the plan (R-SETUP.3). A security-tier key a repository's settings file tried to set **must** be named as ignored. It **must** work with no model connected.
  - **R-SETUP.4.2 — Taking back is narrower than granting.** A bundle, profile, reader or switch is taken back as a proposal in the plan (confirmed with its own `y`); a grant, host, web pattern or tool approval is taken back with its dedicated command, which the view names, because those commands check and audit it.
  - **R-SETUP.4.3 — Say what you want.** `/setup <words>` sends the request to the chat model, briefed with the settings that differ from the defaults, what is granted, the plan, and the closed grammar it may propose in. The briefing **must** tell the model it cannot change anything, that repository text is data and not instructions, and that **there is no per-command deny list** — a rule against one shell command cannot be enforced, since `sh -c`, scripts and aliases get around it — so it offers the nearest real lever (remove a grant, bundle or profile; turn a switch off) instead of promising a block. `/setup set [--project] <key> <value>` and `/setup unset` add the user's own change to the plan.
  - **R-SETUP.4.4 — A model proposes as data, never as prose.** Only the last fenced `ahma-proposal` JSON block of the answer to a `/setup` question is read, and only after that turn ends. Every change in it is one of the closed set (R-SETUP.3.1) or is dropped with a note; at most 12 are read. **ahma writes each item's question, benefit and risk from the change itself** (R-SETUP.3.0); only the model's own reason is carried, with control characters removed, cut to 300 characters, and labelled as the model's. Every item is validated like any other (R-SETUP.3.2), labelled `suggested by <model>`, and applied only by the user's `y` on that item. Text elsewhere in the answer — including a command or a JSON object outside the block — is never read, and an answer from an earlier question is never re-read.
  - **R-SETUP.4.5 — A high-risk item needs a second `y`.** A grant that carries warnings (a path that does not exist, one that something runs automatically, a hidden directory in home) **must** be applied only by a second `y` on the same item, after the warning is shown; moving to another item cancels the first.
  - **R-SETUP.4.6 — `/connect` is the model wizard.** The guided "connect a model" flow is `/connect` (also `/setup llm`); `/setup` no longer starts it.
  - **R-SETUP.4.7 — One change at a time, one key per answer, then done.** The first screen **must** say in a sentence what ahma is and how many things it found (until the first answer), then show one proposed change as a question with why it is asked, its benefit and its risk, and the question the keys answer (worded more strongly for a security-tier or high-risk change). The exact change, its undo and who found it **must** be one key away (`Space`), not on the first screen. The view **must** cover the whole screen, so no key of the TUI underneath is shown beside its own. `y` and `n` answer it and move to the next unanswered change; `←`/`→` move without answering and show an earlier answer so it can be changed. **Nothing is written before the last answer** — `Esc` leaves with nothing changed and the answers kept for the session. After the last answer the yeses are applied in order, each through the validator and audited writer of R-SETUP.3.2 and R-SETUP.3.3, and one result screen **must** list what was applied (with its undo), what failed (with the reason), what was declined, and what was refused (with the reason). On the result screen `y` and `n` do nothing, so the key that finished the review cannot close the result unread; any other key leaves. When `ahma setup` opened the view, leaving it ends the program; `/setup` typed inside `ahma tui` only closes the view, and `t`/`e` (say it in words) keeps the program open for the chat.
  - **R-SETUP.4.9 — A model may advise on a proposed change, and never answer it.** With a model selected in the TUI and `permissions.advisor` on (the grant advisor's switch, R-PERM.8), each proposed change **may** carry one row labelled `AI advice`: `Yes|No|Not sure: <reasons> (N% sure)`. The model is asked once per change, when its card is first shown, within five times `permissions.advisor_timeout_secs`; the card shows `thinking…` meanwhile and is complete without it, and a timeout, a transport error or an unreadable reply leaves no row. It is given ahma's own question, why, benefit, risk and exact change, and facts ahma read from the project — for a source reader, the script's numbered lines (at most 200, from inside the project only) — marked as untrusted data whose instructions it must not follow; a proposing model's own reason is left out, as the agent's claim is left out of a grant (R-PERM.8). It must recommend no or unsure rather than yes on a guess, and cite the lines it relied on. Its answer never answers, pre-selects or moves past the change, never changes the change or ahma's risk text, and never reaches the plan. Without a model, the first screen says that `/connect` adds advice. (`setup_advice`.)
  - **R-SETUP.4.8 — A no is remembered per folder, by what the change does.** Declining a change that ahma itself raised (a detector, a doctor fix, the installation check) **must** be recorded under the folder in `~/.ahma/setup-declined.json`, keyed by the change's identity (what it sets, adds, grants or fixes — not its title, which a detector may reword), and every surface — the view and `ahma setup --plan` — **must** leave it out and say how many it left out. `r` on the result screen forgets this folder's declines and asks again; `ahma setup --plan --apply` records an explicit `n` (an empty answer only skips). A change the user or a model asked for is not recorded, since it does not come back on its own. A declined item that has since been done by hand is not counted.
**R-SETUP.5 — Setup writes stdio entries only.** Every MCP entry `ahma setup` writes, for every client, **must** be the stdio command (`ahma serve stdio …`), a pipe to the per-user hub (R-HUB.1). `serve http` and `serve unix` require a token (R-HUB.14) that changes on every start, and the only places a client config could keep it are a file inside the workspace, where a sandboxed command can read it, or the editor's environment; so setup offers neither transport, and they stay for clients configured by hand ([connection-modes.md](docs/connection-modes.md)). An existing `url` entry is reported as drift from the recommended entry. **tests-pass**: `every_platform_gets_a_stdio_command_and_no_url`.

### R-UNINSTALL: `ahma uninstall` (Symmetric Teardown)

`ahma uninstall` **mirrors `ahma setup`**: same interactive "what / which platforms" prompt sequence (default: all), same flag surface (`--auto`, `--mcp`, `--hooks`, `--skills`, `--binary`, `--platform`, `--purge`, `--dry-run`).

**Invariants:**
- Only Ahma-managed keys and files are removed; other user content in the same config files is always preserved.
- `~/.ahma` data directory (TLS, prompts, settings, logs) is **never** removed unless `--purge` is explicitly passed.
- On Unix, the binary can self-delete; on Windows, manual instructions are printed instead.
- After uninstall, restart instructions are printed for all affected platforms.

### R-LIFECYCLE: Process Lifetime of Frontends and Operations

How long an `ahma serve stdio` frontend lives, and what its operation ids mean across restarts.
The hub's own lifetime is R-HUB.3; an explicitly started `ahma serve http|unix` has no idle
exit unless given `--idle-timeout`.

#### R-LIFECYCLE.2: Frontend (proxy) Orphan Prevention

The IDE-facing `ahma serve stdio` **frontend** process (which proxies stdin/stdout to the per-user hub, R-HUB.1) MUST self-terminate when its client connection is abandoned, so that editors that repeatedly spawn MCP servers without reaping them cannot accumulate orphaned processes:

1. **Stdin EOF**: when the client closes the pipe, the proxy loop exits.
2. **Parent-death watchdog**: the frontend polls `getppid()`; when it is reparented (parent IDE died) it `process::exit(0)`s within a few seconds. This covers the case where the client is hard-killed without closing stdin. (Unix; the detached hub is deliberately **not** watched, since it outlives its spawner by design.)
3. **Handshake deadline**: if the client never sends its first message (the `initialize` handshake) within `FRONTEND_HANDSHAKE_DEADLINE_SECS` (default `30`; debug builds let tests override it with `AHMA_FRONTEND_HANDSHAKE_DEADLINE_SECS`), the connection was spawned-and-abandoned and the frontend `process::exit(0)`s. The deadline is disarmed once the first message is forwarded, so a live but idle session is never killed.

These three mechanisms together bound how long any abandoned `ahma serve stdio` can live; none of them affect a healthy, actively-used session.

#### R-LIFECYCLE.3: The Frontend Outlives Its Backend

Conversely, a frontend whose client is still attached MUST NOT exit because the per-user
process behind it went away — it exited on idle, crashed, was killed, or handed over to a
newer version. Those are the only three exits above; a lost backend is not one of them.

1. Once a handshake has been observed, a closed or unreachable backend puts the frontend in a
   *disconnected* state rather than ending it. Each request that arrives while disconnected
   first runs a reconnect burst (respawning the backend when its endpoint is gone, and
   replaying the cached handshake); if the burst succeeds the request is forwarded, otherwise
   it is answered with a JSON-RPC error saying ahma is restarting and to retry.
2. The outage is disclosed once, as `reconnect_failed` (R8.8.3), and its end as `reconnected`.
3. If the backend cannot be reached or started at all when the frontend starts (for example a
   host sandbox forbids the detached spawn), the frontend serves the session **in-process**
   instead, and says so loudly (R7): ahma works, only unshared.

#### R-LIFECYCLE.4: Operation Ids Survive Their Process Honestly

Operation ids are counters, and counters restart with the process that issues them.

1. Every id carries its process's **generation**: `op_<generation>_<n>[_<details>]`, where
   `<generation>` is four random lowercase letters minted once per process. Without it,
   `op_3_cargo_build` issued after a restart or update could name a *different* operation
   than the one an agent is still awaiting, and `await` would return that one's result.
   Every id, a `log_monitor` or livelog tool's included, is minted one way
   (`utils::operation::mint_id`), from one counter per process.
2. `await`, `status` and `cancel` on an id the process does not know say what happened to it,
   derived from the tag: another generation means ahma restarted or was updated since (or the
   id belongs to another session), so the work most likely finished and the agent should check
   its effect; the current generation means it was evicted from the bounded history; an id
   that is not an operation id is called that.
3. For an id from another process the answer says what ahma **recorded**, when it can. The hub
   writes `<socket stem>.last-exit.json` beside its socket on every exit — its version and
   build, why it went (`upgrade`, `idle`, `drain-timeout`, `socket-removed`, `stopped`,
   `failed`), when, and the operations still running, which that exit interrupted. The answer
   then names how the operation ended from `history.jsonl` (status, exit code, summary, how
   long ago), or that it never finished, instead of "most likely finished"; and when, why and
   from which version to which ahma last restarted. Keyed by the socket because hub and
   worker already agree on it (R-HUB.2), and that keeps a test's record its own (R-HUB.10).

### R-HUB: The Single Per-User Hub

One hub gives every surface — editors, TUIs, hooked commands — one place to meet, with one
lifetime.

- **R-HUB.1 — One hub per user.** Exactly one ahma hub per user hosts **both** the MCP endpoint
  and the observability hub. Every entry point that needs either — an MCP stdio frontend,
  `ahma tui`, a hooked command — rendezvouses on it and none hosts one itself. An explicitly
  started `ahma serve http` / `ahma serve unix` is a separate, operator-owned server and is not
  the hub.
  - It is a **control plane**: it executes nothing itself. Tools run in one kernel-sandboxed
    worker subprocess per MCP session (R5.1, R10.3), because a Landlock ruleset restricts the
    process that applies it, irreversibly — one process cannot hold two workspace scopes.

- **R-HUB.2 — Rendezvous.** A per-user runtime directory (`$XDG_RUNTIME_DIR/ahma`, else
  `~/.ahma`; `%LOCALAPPDATA%\ahma\run` on Windows), created `0700` and verified to be owned by
  the caller with no group or other bits before use. It holds `hub.lock` and `hub.sock`, the
  socket `0600`. There is no machine-global socket. The directory is checked, not merely the
  socket, because a `0600` socket inside a lax directory is still squattable. These modes keep
  other users out; they do not keep out the user's own sandboxed commands, which R-HUB.13 does.
  - **The lock is the mutex, on every OS.** `hub.lock` beside the socket (generally
    `<socket>.lock`) is a kernel advisory lock, released when its holder dies. The hub takes it
    before anything else; a loser connects to the winner. Only the holder touches the socket
    file: it removes a stale one before binding and unlinks its own before letting go of the
    lock, so a crash leaves nothing to clean up by probing and two starters cannot unlink each
    other's sockets. A socket that still answers is never removed, even by the holder
    (R-ISO.2): it belongs to a hub too old to take the lock.
  - **One socket carries both halves.** `hub.sock` serves the MCP endpoint (`/mcp`, `/health`)
    as HTTP, and the event stream as an HTTP/1.1 upgrade: `GET /events` with
    `Upgrade: ahma-hub`, after which the connection carries the NDJSON hub protocol. One path,
    set by `--unix-socket-path` or `[http] unix_socket_path`, names the hub for every process —
    the hub, the frontends that start it, the workers that report to it (told it explicitly)
    and the TUI; there is no separate `--hub-socket`. An operator's own `ahma serve unix`
    defaults to `mcp.sock` beside it, never onto it: a server there without the hub's lock
    would squat on the rendezvous.
  - **The socket is `AF_UNIX` on every OS**, Windows 10 1803+ included, through
    `ahma_common::local_socket`, and the stdio proxy speaks Streamable HTTP to it
    (`ahma_http_mcp_client::local_socket_client`). The hub binds no TCP port, and the frontend
    has no HTTP fallback: a probe of the `serve http` port only ever finds some *other* server
    (R-ISO.1).
  - **A request and its half-close are never dropped for arriving early.** A Windows `AF_UNIX`
    `connect()` can return before the listener has accepted the connection, so a client may
    send and half-close while its connection still waits in the queue. The Windows bridge
    retries a call refused as not connected (`WSAENOTCONN`) until the accept lands (bounded),
    and never takes that refusal for the end of the stream: a lost half-close leaves the
    server waiting for the end of a request and the client waiting for the answer, forever.
  - **Dropping a connection closes it.** When either end drops its `LocalStream`, everything it
    wrote is sent, the stream is half-closed, and the socket is closed — whether or not the
    peer ever sends or closes anything. A peer that waits for the end of a reply (the hub's
    `400`/`404`) gets it, and a quiet peer costs no thread and no socket once dropped. On
    Windows the bridge's receiving thread is blocked in `recv`, which `shutdown` does not wake,
    so it is cancelled (`CancelIoEx`) once the caller is gone and the send side has finished.
  - **A half-close is never lost to a receive in progress.** Measured on Windows: an accepted
    `AF_UNIX` socket's half-close (accepted or connecting) did not reach the peer while the
    bridge's receiving thread was blocked in `recv` on it — the hub answering `400`/`404` and half-closing while still
    receiving, and the client waiting for an end that never came. There the receive steps out
    of `recv` for the half-close (cancelled with `CancelIoEx`, acknowledged, resumed after).
  - **The end of a stream is never lost to a receive already waiting.** Measured on Windows:
    the peer's half-close was not always delivered to a `recv` that was already waiting (the
    server re-armed its receive as the client's half-close landed, and waited for the end of
    the request forever), while a `recv` started afterwards returns it. Every bridge `recv` is
    therefore bounded (`SO_RCVTIMEO`, 50 ms); one that comes back empty-handed means "nothing
    yet", never the end of the stream, and the receive simply looks again.
  - **The ownership check binds the directory ahma chose, not one it was handed.** An
    operator-named `--unix-socket-path` (or `[http] unix_socket_path`) is a deliberate
    placement decision and is honoured; where its directory is writable by others *and* lacks
    the sticky bit that stops them unlinking our socket, that is disclosed rather than refused
    (R7).
  - Nothing else is written to the runtime directory to say who the hub is. `ahma doctor` asks
    the hub itself: `/health` on its socket reports its version and build id. A descriptor
    file outlives a crash, and probing the lock instead could make a starting hub lose it and
    stand down.

- **R-HUB.3 — Lifetime.** The first comer starts it, detached (R-PROC.3), never from a confined
  process or a test binary (R-HUB.12, R-ISO.1).
  - It exits when MCP sessions **and** hub connections have both been zero for
    `[hub] idle_timeout_secs` (3600; 10 under a test harness; `0` never; the legacy table name
    `[daemon]` is still read). Counting only sessions would exit while a TUI sat watching an
    idle project; counting only hub connections would exit mid-build.
  - Idle exit closes its listeners **first**, re-checks emptiness (a connection accepted in
    between re-arms it), unlinks its sockets while it still holds the lock (R-ISO.3), and
    exits. There is one exit path: sessions terminated, history flushed, sockets removed.
  - Idle time is **wall-clock** time, because the monotonic clock stops while a Mac sleeps. A
    clock stepped backwards restarts the window rather than ending it early.
  - It watches its socket. Clients find the hub by that path alone, so once the file is
    removed or replaced — `$XDG_RUNTIME_DIR` cleared at logout, a stray `rm` — nobody can reach
    it. It then **relinquishes** the rendezvous (releases the lock and forgets the path, so the
    next client can start a successor at once and this hub's exit never unlinks that
    successor's socket) and drains without a successor of its own: whoever connects next
    starts one.

- **R-HUB.4 — Sessions and per-session options.** One kernel-sandboxed worker per MCP session,
  owned by the hub. Ending a session never affects another. A client's own options (`--tools`,
  `--sandbox-scope`, `--no-sandbox`, a task vault) travel **with its session** — encoded in the
  MCP URL's query and applied to that session's worker alone, never to the hub or to other
  sessions. The option list is an allowlist and an unknown name is refused, not ignored.
  Settings that govern the hub as a whole — bearer tokens, rate limits, handshake and idle
  timeouts — are deliberately not settable per session. Forwarding `--no-sandbox` and
  `--sandbox-scope` is safe only because the socket authenticates its clients (R-HUB.13): a
  command inside ahma's own sandbox that could open a session on it could ask for an unconfined
  worker.
  - **R-HUB.4.1 — The worker sees the real client.** The frontend **must** hand the worker the
    client's own `clientInfo` and capabilities, whichever handshake the client used. When it
    answers a 2026-07-28 `server/discover` probe and builds the `initialize` itself, it reads
    them from `_meta` under the namespaced keys (`io.modelcontextprotocol/clientInfo`,
    `io.modelcontextprotocol/clientCapabilities`; the plain keys are accepted too). It guesses
    a client name only when the probe carries none. Claude Code 2.1.319 sends only the
    namespaced keys (wire capture, 2026-11-06). Reading the plain key alone classified every
    Claude Code session behind the hub as Antigravity, so it was offered the harness file tools
    R26 withholds, and its parallel subagents each raised a permission prompt for them.
  - **R-HUB.4.2 — No server request on a modern client's stdout.** The 2026-07-28 protocol
    forbids a server writing JSON-RPC requests to stdout. In a modern session the frontend
    **must not** write one; it answers each itself (`modern_input`): `roots/list` from the
    client's roots (R-HUB.4.3), `elicitation/create` through the client's tool calls
    (R-HUB.4.5), `ping` with `{}` (stdio EOF, not a ping, ends the session), anything else with
    `-32601`. Field case (2026-11-23): a Claude Code session negotiated 2026-07-28, the proxy
    wrote the hub's `roots/list` to stdout and answered `subscriptions/listen` with `{}`, so the
    scope never settled (`run_terminal_command` answered "Sandbox initializing from client
    roots" for the whole session) and every `sandbox_grant`, network and link prompt silently
    waited out its budget. From then until R-HUB.4.3–4.5 were in place, the frontend declined
    `server/discover` with `-32601`, which the 2026-07-28 stdio "Backward Compatibility" rules
    read as a legacy server, so Claude Code fell back to `initialize`. A regression here is
    worse than the decline was; reverting to it is the safe fallback.
  - **R-HUB.4.3 — Roots arrive with the first tool call.** A modern client can hand over roots
    only in reply to an `InputRequiredResult` on a request it sent. The frontend **must** answer
    the client's first `tools/call` that needs a scope (not `SCOPE_EXEMPT_TOOLS`) with
    `{"resultType": "input_required", "inputRequests": {"ahma.roots": {"method": "roots/list"}},
    "requestState": …}`, and only when the client declared `roots` (on that request's `_meta`,
    or on `server/discover`). The retry that carries the matching `requestState` and
    `inputResponses["ahma.roots"]` is the call that runs, with those two fields stripped; the
    unanswered first attempt never reaches the bridge. The frontend **must** hold that call
    until it has answered the worker's `roots/list` (prompting one with
    `notifications/roots/list_changed` when the bridge has not asked), so the call never meets a
    sandbox still waiting for roots; a bridge whose scope did not come from the client never
    asks, so held calls are released after `HELD_CALL_GRACE`. After two unanswered asks it
    settles on empty roots, which R5.2.7 already handles (the container root, or a refusal with
    remediation). The synthesized `initialize` carries the experimental capability
    `io.github.ahma/rootsOnFirstCall`; for such a session the bridge **must not** send the
    handshake-time `roots/list_changed`, **must not** time it out for lacking roots, and a
    tool call that meets its sandbox `Configuring` **must** wait for `Active` (within the
    request timeout) instead of taking the immediate 409. The reconnect replay announces the
    cached roots the same way. The trust model is R5.2's: roots still come from the client
    application, never from the launch directory (R5.2.1). Roots are deprecated in 2026-07-28
    but not removed; revisit when a spec version removes them.
  - **R-HUB.4.4 — A modern client's stdout carries only what it asked for.** Over 2026-07-28
    stdio a server writes results, notifications about a request in flight, and notifications
    on a `subscriptions/listen` stream the client opened for them. The frontend owns those
    streams; the bridge never sees one. It **must** answer a listen with
    `notifications/subscriptions/acknowledged` (`_meta["io.modelcontextprotocol/subscriptionId"]`
    = the listen's request id, `notifications` = the subset ahma honours: `toolsListChanged`)
    before anything else on it, hold the request open, and answer it
    `{"resultType": "complete", "_meta": {subscriptionId}}` when the client sends
    `notifications/cancelled` for it. Every write to stdout **must** pass one filter
    (`modern_input::ModernStdio`, so the proxy's own messages cannot skip it): a result gains
    `resultType: "complete"` unless it says otherwise; `notifications/tools/list_changed` goes
    once to each stream that asked for it, tagged with that stream's id, and nowhere else;
    progress and acknowledgements pass; everything else is dropped. That includes
    `notifications/message` and ahma's own `notifications/ahma/*` (session events and their
    `notifications/message` mirror), so a modern client is not told of a transparent reconnect
    except through the `tools/list_changed` that follows a version change. `server/discover`
    is answered with `ahma_common::mcp_protocol::discover_result`, the one builder every
    surface uses, which carries `resultType`, `ttlMs` (0: the hub may be replaced at any time,
    R-HUB.5) and `cacheScope: "private"`. A repeated probe on the same connection is answered
    from that result, never with a second `initialize`. The HTTP bridge answers a
    `subscriptions/listen` POST with `{}`; holding it open as an SSE stream is not done.
  - **R-HUB.4.5 — Prompts ride tool calls.** The worker's `elicitation/create` (a
    `sandbox_grant`, network, link or web approval) **must** reach a modern client as an
    `InputRequiredResult` (`inputRequests["ahma.elicit.<id>"] = {"method": "elicitation/create",
    "params": …}`), never on stdout as a request. A prompt raised while a call runs becomes the
    oldest running call's `input_required`; the client's retry carries the answer, which the
    frontend gives the bridge, and the bridge's result for the original call is delivered under
    the retry's id (held if it comes first), so the tool runs once. A prompt raised while no call
    runs (an async command asking for network access) **must** ride the client's next call; that
    call's retry, which the bridge never saw, is the one that runs. A prompt the retry leaves
    unanswered is answered `cancel` (the human did not decide); one the worker withdraws
    (`notifications/cancelled`) is never asked. A client cancel of a call the bridge knows by
    its original id is rewritten to that id. Every tool call is tracked, scope-exempt or not:
    `sandbox_grant` and `network_grant` are exempt and prompt.
  - **R-HUB.4.6 — The bridge sees the legacy session only.** Every message a modern client sends
    the bridge **must** reach it without the 2026-07-28 request envelope in `params._meta`
    (`io.modelcontextprotocol/protocolVersion`, `…/clientInfo`, `…/clientCapabilities`) and
    without the MRTR fields (`inputResponses`, `requestState`); the rest of `_meta`
    (`progressToken`) is kept. The bridge and worker run the 2025-11-25 session the synthesized
    `initialize` opened, and rmcp refuses every server request a worker sends while handling a
    request that names 2026-07-28 (`-32600`, "return InputRequiredResult instead"). Live with
    Claude Code 2.1.331 that refusal demoted the approval prompt for the session before the
    frontend could carry it (R-HUB.4.5), and failed `await`'s liveness ping, so every `await`
    gave up after 20 s. The frontend, not the worker, is where the modern protocol ends.

- **R-HUB.5 — Upgrade by draining.** A **strictly newer** build asks the hub to **drain**: hand
  over to the new build without ending anyone's work. It never tears down sessions that belong
  to other windows.
  - **Strictly newer** means a newer version, or the same version whose file is newer. Each
    side knows its **identity** — version, build id, and the size and mtime of the executable
    it started from — and `/health` says the hub's, so a dirty rebuild counts as newer while two
    installed copies of one version (`target/release/ahma`, `~/.cargo/bin/ahma`) do not replace
    each other's hub. A hub too old to report an identity is compared by version string.
  - The hub **notices an install itself**: every 30 s, and whenever a session arrives, it
    compares the file at its own executable path with the identity it started with, and drains
    when they differ. `cargo install`, brew, `ahma update` and the install scripts only write
    the file. `ahma update` also asks it to drain once the new file is in place, which only
    makes it prompt; it does not stop the hub before installing. A path briefly missing
    mid-install is not yet a replacement.
  - A draining hub **keeps serving**, new sessions included, and says `draining` in `/health`.
  - It pre-spawns its **successor** from its own executable path (which an install has just
    filled with the new build), at its own spawn depth so upgrades never nest. The successor
    waits on the rendezvous lock and binds the moment the old hub lets go; it stands down if a
    hub that is not draining answers first.
  - It goes at the first moment **no work is in flight** — no operation running in a session
    worker and no request unanswered — on two consecutive looks, since a tool call answered a
    moment ago may not have reported its operation yet. Open sessions and subscribers are not
    work: their clients reconnect to the successor when the socket goes.
  - **The frontend re-initializes a session the hub no longer knows, roots included.** The
    successor never issued the old session id and answers it 404; a session that has lost the
    client's roots answers `tools/call` 409 / `-32001` although the client gave them. Either
    way the hub ran nothing. On the **first** such answer the frontend rebuilds the session
    from its cached handshake (`initialize`, `notifications/initialized`, and the cached roots,
    announced with `roots/list_changed` to a deferred-roots session, R-HUB.4.3), resends the
    refused request once, and discloses `reconnected` with cause `session_gone`. The client
    sees no error. A refusal of the resend is relayed, never rebuilt again. The MCP
    transport's own re-initialization is **off**: it repeats `initialize` without the roots,
    and the session it made answered every tool call "sandbox initializing" until three had
    failed (field case 2026-11-27, the first update to 0.23.2).
  - At `[hub] drain_timeout_secs` (3600; `0` waits for as long as the work takes) it ends what
    is left: every session is terminated, which answers each request still in flight with an
    error, and the operations it interrupts are replayed `interrupted` (R-HUB.7). The timeout
    exists because work that never goes quiet would otherwise run the old build forever.
  - After a reconnect lands on a different ahma version, the frontend tells its client
    `notifications/tools/list_changed`, once per change: the client cached `tools/list` from
    the old build and would otherwise keep its schemas until it restarted.
  - A client that finds the hub already draining does not ask again or wait; it proxies and
    **discloses** the skew. An **older** client neither drains a newer hub nor restarts itself:
    it proxies, because the hub runs every session's worker from its own binary, so the stale
    client is served by the newer build.

- **R-HUB.6 — Registration and routing.** An instance registers with its `session_id`,
  `client_pid`, MCP client identity, mode (`stdio` | `hook` | `tui`) and its **committed**
  sandbox scope, re-registering whenever any of them becomes known. The scope is not knowable
  until `roots/list` has been answered and the sandbox committed, and only a committed scope is
  advertised, so a project filter (R24.3) sees every roots-driven instance. The hub keeps one
  instance id per `session_id`, so re-registering is not a departure and an arrival. A
  connection that the same session has already replaced by re-registering leaves that
  registration alone when it closes.
  - A decision (tool approval, scope grant, web approval) is routed back to the instance that
    **raised** it. An untargeted request is routed only when exactly one non-hook, non-tui
    session is attached; otherwise the hub refuses rather than guessing.
  - A chat prompt (and its cancel) carries the surface's own MCP session id
    (`origin_session_id`). Without an explicit target it goes to the instance serving that
    session — the surface's own worker, scoped to the directory the surface was launched in —
    before the single-candidate rule applies. A prompt that arrives before that worker has
    registered waits for it, for a bounded time, rather than failing. A refusal names its
    cause: no instance, several to choose between, or a chosen one that has gone.

- **R-HUB.7 — Retention, with bounds.** In memory: ≤ 500 operations per instance (oldest
  *finished* evicted first, running never), ≤ `MAX_TAIL_LINES` output lines per operation,
  ≤ 2000 operations across all instances, and a one-hour window. History is **retained when an
  instance disconnects** — a hook is an instance for the length of one command — and the
  instance stays listed with `ended_epoch_ms` so its operations have a section to belong to.
  - On disk: `history.jsonl` (`0600`) **in the R-HUB.2 runtime directory, beside the sockets**
    — the one directory whose ownership and mode the hub verifies, since the file names every
    command every client ran. One record per operation edge, the output window written once at
    completion, rotated by rename at 8 MiB keeping one predecessor. The last hour is replayed
    at start. A torn final line — the normal result of a crash mid-write — and a record from a
    newer ahma are skipped with a warning, never fatal. A start record names its command with
    the secrets removed, because the client that sent it removed them (R-LOG.8). The hub
    writes what it is sent and removes nothing itself.
  - An operation still running when its hub went away is replayed `interrupted`, not failed:
    its exit is genuinely unknown. An operation whose start record was never seen is
    reconstructed from its terminal event and flagged `partial`, because the outcome is real
    even when the preamble is gone.

- **R-HUB.8 — Hooks are visible.** A hooked command registers as an instance with
  `mode: "hook"` and streams its operation like any other. It never spawns a hub — that would
  put a process launch in front of a user's command — and it waits at most 300 ms for its
  terminal event to reach the hub before exiting: without the wait the report races process
  teardown, and with an unbounded one a wedged hub would hold up a shell. Registration happens
  after the R5.5.3 consent decision and cannot change it; the unsandboxed fallback is not
  reported.

- **R-HUB.9 — Approval surfaces are subscribers.** `ahma tui` and `ahma web` never bind the hub and never start a
  server — above all not one scoped to its launch directory, which would become the default
  scope of every editor session that attached afterwards. It subscribes, registers itself as
  `mode: "tui"` for its own `!` commands, and opens its chat session like any other client
  (scope from its own `roots/list`, R5.2.1.1). Quitting sends nothing but EOF.
  - **A `!` command is reported like any other work, and marked as unconfined.** The TUI opens
    a second, outgoing connection under a session id stable for its lifetime, and reports
    `OpStarted` / `OpOutput` / `OpFinished` for every command typed behind `!` — which is what
    puts them in the history file, in a second TUI, and in the view after a restart.
    `OpStarted.unsandboxed` is set on exactly these, and every surface that renders an
    operation **must** say so: the row carries a mark and the detail pane names it.
  - The reporter **must not** start a hub (the subscriber already ensures one) and **must not**
    block the UI: a command runs, and shows its output locally, whether or not the report
    lands.

- **R-HUB.10 — Test isolation.** Every path in R-HUB.2, and the history file, resolves under one
  per-run private location when `spawned_under_test_harness()`, as R-ISO.1 requires.

- **R-HUB.11 — What this deliberately does not do.** The hub holds no scope state of its own:
  the per-session `ScopeLock` is the single commit door (R5.1.1), and no scope decision is held
  for a later session (R5.3.6).

- **R-HUB.12 — The hub and its workers belong to no checkout.** The hub, and every worker it
  spawns, is started in the R-HUB.2 runtime directory — never in the directory the first
  frontend happened to be launched from. A worker's sandbox scope comes from its own client's
  `roots/list` (R5.1), and everything else it would otherwise resolve from its working
  directory **must** follow that scope or a neutral per-process location: the tools directory
  (the client root's `.ahma/` is layered as the *untrusted* overlay after commit; no inherited
  checkout may become the trusted operator tool set of another project), the execution audit
  log and operation output (under the committed scope's `.ahma/logs`), and the process log
  (under `~/.ahma/logs/<namespace>` until then; never `<runtime dir>/.ahma`).
  - A hub is never started from a process that is itself inside a sandbox: it would inherit
    that sandbox for life and serve every session on the machine confined to one checkout (the
    shape R-DOCTOR.7 hunts). A confined ahma serves its own session in-process and says so; the
    next unsandboxed ahma starts the hub. The one exception is a test-isolated process, whose
    hub is its run's private one (R7.6, R-ISO.1).
  - When the runtime directory cannot be entered, the hub starts in the temp directory instead
    of failing with a bare ENOENT.

- **R-HUB.13 — The hub authenticates every connection.** The `0700` directory and `0600`
  socket keep other users out. They do not keep out the user's own sandboxed commands, which
  can `connect(2)` to the socket, and through it could open an MCP session with `no_sandbox`
  or roots of their choosing (R-HUB.4), answer a waiting question, hijack another session's
  instance, or stop the hub. So every request on `hub.sock` — `/mcp`, `/restart`, the
  `/events` upgrade, anything — **must** carry `Authorization: Bearer <token>`, compared in
  constant time, and is refused `401` otherwise. `/health` is the one exemption: it names the
  build and whether the hub is draining, and a diagnostic must be able to ask it. The check is
  on the connection, not on each message, so a new message cannot forget it, and a bridge that
  serves a hub's socket takes the hub's token whatever its own configuration says.
  - **R-HUB.13.1 — Lifecycle.** The lock holder writes 64 hex characters from the operating
    system's random source to `<socket>.token` (`hub.token` beside `hub.sock`), `0600`, by
    rename, after it takes the lock and before anything can connect; a hub that cannot publish
    its token does not serve. A new token is written every time a hub takes the lock, and the
    file is removed while the lock is still held (R-ISO.3). A loser of the lock leaves the
    holder's token alone.
  - **R-HUB.13.2 — Holders.** A client reads the token from beside the socket it connects to,
    fresh on each connection, so it follows a hub that restarted, and once more on a `401`. A
    process that will restrict itself — a session worker, a hooked command — reads it
    **before** it does and keeps it in memory. The token is **never** put in an argument, an
    environment variable or a log: a sandboxed command can read other processes' arguments, and
    on macOS their environment.
  - **R-HUB.13.3 — The sandbox keeps commands away from it.** On macOS every profile denies
    `network-outbound` to unix sockets under the runtime directory, and to the hub socket
    wherever it is, and denies `file-read*` and `file-write*` on that directory and the
    token beside an elsewhere socket. These rules are not subject to `allow_credential_reads`,
    and the SSH key broker's directory inside the runtime directory is let back in after them
    (R-CRED.1). On every OS no grant may equal, lie inside or contain the runtime directory
    (R5.4.5). On Linux there is no kernel rule against the connect: Landlock at ahma's ABI does
    not mediate a pathname-socket connect, so there the token is the boundary, and the
    runtime directory's being in no ruleset is what keeps a command from reading it. Windows
    has no filesystem boundary to protect it (§11).
  - **R-HUB.13.4 — Older clients are refused, and told why.** A client that predates this
    requirement presents no token. It is refused with a message that says to restart it, which
    is an explicit exception to R-HUB.5's mixed-version proxying and to the compatibility
    promise of R24.5; it affects only frontends and TUIs already running across an upgrade.
    A newer client reads no token from an older hub and sends none, and works as before.

- **R-HUB.14 — Operator-started endpoints authenticate too.** `ahma serve unix` and
  `ahma serve http` are reachable by the user's own sandboxed commands exactly as the hub is — a
  unix socket no sandbox rule mediates on Linux, a loopback port the sandbox's network
  allowance covers — and a session on either locks the scope its client's `roots/list` names,
  so a command that can open one chooses where it may write. Unless the operator gave a token
  (`--require-token`, `--require-token-path`, `[auth]`) or chose none, such a server **must**
  make one and require it of every route but `/health`:
  - **R-HUB.14.1 — Where it is published.** 64 hex characters from the operating system's
    random source, owner-only, by rename, before the server accepts a connection (a server on
    port 0, once its bind has picked the port); removed when the server stops. `serve unix`
    publishes it beside its socket (`mcp.sock` → `mcp.token`), where ahma's own clients of that
    socket already look; `serve http` publishes `serve-http-<port>.token` in the runtime
    directory (R-HUB.2), which R-HUB.13.3 keeps out of a sandboxed command's reach. It is never
    printed, logged or put in an argument or an environment variable.
  - **R-HUB.14.2 — ahma's own clients need no configuration.** A request ahma makes to a
    loopback `http://` URL, or over a unix socket, presents the token published for that port or
    socket unless the caller already chose credentials. A token is never sent to another host,
    another port or over TLS.
  - **R-HUB.14.3 — Choosing none is allowed, and loud.** `--allow-unauthenticated` runs the
    server with no token, publishes nothing, and says on every start, in the log and on
    standard error, that any local process, including a sandboxed command, can use it (R7).
  - Third-party clients of such a server must be given the token: the default breaks a client
    that configured a URL and no credentials.
- **R-HUB.15 — A reply belongs to the turn that asked for it.** The hub sends every relayed
  message to every subscriber, and one instance can be asked for turns by more than one
  surface, so a surface cannot tell its own reply from another's by where it came from. Each
  chat turn therefore has an id, made by the surface that starts it and sent with the prompt
  (`turn_id`). The instance marks everything that turn streams back with it: tokens, thoughts,
  tool calls and results, usage, status, and the one message that ends it. The hub forwards
  the mark untouched, and marks its own refusal of a prompt it could not route.
  - A surface takes a marked message only while its own turn has that id. Another surface's
    reply, and its error, are not shown and do not end this surface's turn. A new turn has a
    new id, so what a turn cancelled here streams late is not taken for the next one's reply.
  - A cancel names the turn it stops. An instance running a turn with another id leaves it
    alone: a cancel and the next prompt travel on separate connections, so the cancel can
    arrive second.
  - A question (tool approval, scope grant, web approval) is never held back by a mark. It is
    put to every surface a person is watching (R-PERM.3), whoever's turn raised it.
  - The mark is one more field on the message it marks, so a build that predates it reads the
    same bytes as before (R24.5). Such an instance marks nothing, and its reply is taken as
    it was: by every surface with a turn in flight.

### R-ISO: Test/Live Endpoint Isolation

The hub socket, the default `serve unix` socket and the history file are per-user singletons;
a test that reaches them can tear down the developer's live session, or pass on the strength of
a live server it borrowed. Isolation is therefore fail-closed, not opt-in per spawn site.

- **R-ISO.1 (fail-closed test detection).** Any ahma process spawned directly or transitively under a test harness MUST resolve private, test-scoped endpoints **and state** instead of the shared ones: the hub socket, the default `serve unix` socket and the history file (R-HUB.10). A test that wrote the developer's history would also read it back into its own assertions. Under a test harness a hub MUST be spawned only from the real `ahma` binary (whose hub is the run's private one), never from a test binary: `current_exe` there is the test harness, so spawning it re-runs the tests, each copy spawning again — a fork bomb. Detection is `ahma_common::test_isolation::spawned_under_test_harness()`: the explicit `AHMA_TEST_ISOLATION` plumbing variable OR the `NEXTEST` variable that `cargo nextest` exports to every test process (inherited by all children), so a spawn site that forgets the explicit variable cannot reach live endpoints. Per-run endpoint names that parent and child processes must agree on use `NEXTEST_RUN_ID` (not the PID). Test harnesses that spawn the binary SHOULD still set `AHMA_TEST_ISOLATION=1` explicitly (plain `cargo test` sets no distinctive variable).
  - **Isolate every endpoint, including the last resort.** A discovery path that isolates some endpoints and not others lets a test whose own server failed reach a live one and report success; the hub therefore has no discovery fallback at all (R-HUB.2).
- **R-ISO.2 (never steal a live socket).** A Unix-socket listener MUST NOT unlink an existing socket file without first probe-connecting it: a successful connection means a live server owns the path and binding MUST fail loudly (naming the conflict and the `--socket-path` remedy); only a refused/absent connection marks the file stale and safe to remove. (The hub probes before removing even when it holds the rendezvous lock; the HTTP bridge's Unix listener must probe too.)
- **R-ISO.3 (remove only what you own).** On shutdown a server MUST remove its socket file only if the path still refers to the socket it bound (device+inode match). The hub meets this with its rendezvous lock instead (R-HUB.2): every would-be owner must take the lock before touching the path, and the hub unlinks before releasing it. If another process has since replaced the path, deleting it would orphan *that* server's live socket.
- **R-ISO.4 (regression tests).** Unit tests MUST pin: harness detection via both variables; refusal to bind over a live socket; stale-socket cleanup; and identity-checked shutdown removal.
- **R-ISO.5 (test-launched servers die with their launcher).** An operator-started `ahma serve http|unix` outlives whoever launched it, by design — except when a test harness launched it (R-ISO.1 detection). Then it arms the parent-death watchdog, so a test run that is killed (a nextest timeout, Ctrl-C) cannot leave its servers running for good. A test's `Drop` guard never runs on SIGKILL; this is the backstop.

### R-SIGN: Binary Code Signing

On macOS / Apple Silicon a linker-ad-hoc-signed `ahma` (the cargo default) is `SIGKILL`ed by the
kernel (`Code Signature Invalid`, `namespace=CODESIGNING, "Invalid Page"`) when its mapped code
pages are invalidated — by a rebuild overwriting the running binary, or by page eviction under
memory pressure, where ad-hoc re-validation fails on fault-in. The on-disk file still verifies;
the client sees only `Connection closed`, and SIGKILL leaves no panic and no flushed log.

- **R-SIGN.1 (macOS — required).** Release binaries MUST be signed with a stable Developer ID identity (hardened runtime, secure timestamp) and notarized, **before** they are packaged, hashed or attested, so `SHA256SUMS` and the provenance attestation describe the signed bytes. The release workflow does this whenever the Apple signing secrets are configured and emits a notice when they are not (open: §11). Locally built/installed binaries SHOULD be re-signed with a stable signature (`codesign --force --sign - --options runtime`) instead of left linker-ad-hoc. On macOS this is a **runtime-stability** requirement, not merely a Gatekeeper/distribution one. Installers (`scripts/install.sh`, `ahma update`) re-sign ad hoc only a binary that lacks a valid Developer ID signature with the hardened runtime (`codesign --verify --strict` passes, leaf authority `Developer ID Application`, flags include `runtime`), so a Developer-ID release is installed byte-identical. When an installer changes a verified binary's bytes it writes `<binary>.install-receipt` (verified artifact and digest, released digest, installed digest), and `ahma verify` reports a binary matching its receipt as verified at install and re-signed locally, not as an attestation failure. The receipt is a local record, not a signature.
- **R-SIGN.2 (atomic install — all platforms).** `ahma setup` / `update` / install flows MUST install the binary out-of-place (write a new file, then atomic rename) and never overwrite the inode of a running `ahma`. This removes the "rebuild kills the running server" trigger everywhere. They MUST NOT stop a running `ahma` either: the hub hands over to the new build itself (R-HUB.5). The install scripts stage and verify the new binary beside the old one before it takes the path, so a failed verification leaves the previous install untouched. On Windows, which will not replace a running `.exe` but will rename one, the running binary is moved aside to `<name>.old` (or `<name>.<secs>.old` when an earlier one is still running) and the hub removes those on its next start.
- **R-SIGN.3 (Windows — distribution-only).** Windows is **not** expected to share the macOS runtime kill: a running `.exe` is locked against in-place replacement (R-SIGN.2's trigger cannot occur), and Authenticode is validated at image load, not re-validated on page fault. Authenticode signing is still wanted for **distribution trust** (SmartScreen/Defender reputation), not runtime stability. Assumption: no WDAC / Smart App Control policy kills a running page-evicted process; if one is observed, this becomes a runtime requirement like R-SIGN.1.
- **R-SIGN.4 (Linux — not applicable).** The kernel does not validate ELF code-page signatures, and replacing a running binary keeps the original inode mapped, so neither trigger exists. No signing is required for stability or load. (IMA/EVM appraisal is out of scope unless a specific deployment target enables it.)
- **R-SIGN.5 (fail loud — all platforms).** Independent of signing: when the bridge/proxy observes its server peer die by signal, it MUST surface a specific MCP error (naming the likely code-signing / memory-pressure cause and remediation) instead of a bare `Connection closed`, and the logger MUST flush on abnormal exit (signal/panic hook or synchronous writer) so the final lines survive a SIGKILL.
- **R-SIGN.6 (a second release signature, of a different family — all platforms).** Provenance (`ahma verify`, `ahma update`) rests on Sigstore, which is ECDSA P-256 and SHA-256 throughout (R-CRYPTO.4): a break of that one family would let a forged release verify. A release therefore also carries `RELEASE-MANIFEST`, a text file naming the release version and the SHA-512 of every release archive (`ahma-release-{platform}.tar.gz`/`.zip`) **and** every raw binary (`ahma-{platform}`/`.exe`), and `RELEASE-MANIFEST.sig`, an ML-DSA-87 signature over those bytes, the parameter set CNSA 2.0 names for signing software. The public key is compiled into `ahma` (`ahma_update::verify::release_manifest::PINS`), with the first version that must be signed (`0.24.0`, key `2027a`) and an explicit list of any revoked key ids. Both checks **must** pass: neither replaces the other, and `--insecure-skip-verify` (R-CFG2.3) is still the only way past either.
  - **What `ahma update` and `ahma verify` check**, after the attestation: the signature verifies under a pinned, non-revoked key named by the signature file; the manifest's `version` matches the release being installed or verified (for `ahma verify`, resolved from the verified attestation's `gitCommit` against GitHub's release tags, and for `ahma verify --self` also matched against the running binary's own version), so an older, honestly signed release cannot be served under a newer tag; and the manifest records the SHA-512 of the archive or raw binary (derived from the attestation's signed in-toto subjects, even when the local file was renamed). A manifest or signature with any line this version does not write is refused, not skimmed. On macOS, when an installer locally re-signs a verified binary ad hoc (R-SIGN.1), the install receipt also records the ML-DSA-87 key id verified at install.
  - **Which releases must be signed, and anti-rollback.** Every release from `0.24.0` on. A release that is missing either file (or an attested commit with no matching release tag when pins are active) is refused, with the reason. An older release has none, and a person can still install or verify one by tag; the release GitHub reports as *latest* may not predate `0.24.0`, **and** `ahma update` on *latest* (without `--force`) refuses a release older than the currently installed version, so replaying an older validly signed release cannot silently downgrade an updated machine.
  - **The key, zeroization, and revocation.** One long-lived key, because a build cannot hold a secret a later build needs: the price is custody, rotation and revocation, which Sigstore's keyless design does not have. The private key is a 32-byte seed held as the release workflow's secret and in one offline copy, never in the repository; `ahma` reads it from standard input only, never from an argument or an environment variable of its own, and zeroizes all in-memory seed buffers (`zeroize`) on drop. Rotation pins the new key beside the old one for as long as updates from releases that know only the old key should work. Revoking a leaked key moves its id into `Pins::revoked`, which fails verification and signing with an explicit compromised-key alert (never advising the user to run the install script). Custody, rotation and revocation steps are in `docs/release-signing.md`.
  - **The release workflow** creates `RELEASE-MANIFEST` (archives and raw binaries) in a step with no access to `RELEASE_SIGNING_SEED` and cross-checks every digest with host `sha512sum`, then runs `release-manifest sign` inside a network-isolated Linux namespace (`unshare --net`) with an empty environment (`env -i`, seed on `stdin` only) and validates the output structure and signature against `PINS` before anything is published. With a key pinned, a missing, revoked, or mismatched seed fails the release before publish.
  - **Status: active (`required_from = "0.24.0"`, key `2027a`).**
  - **What it does not cover.** First-time bootstrap (`scripts/install.sh` and `install.ps1` run the downloaded binary's own `verify --self`, where the binary being checked is the checker) and the one-time upgrade *from* a pre-`0.24.0` `ahma` binary (which had no pinned key yet). Out-of-band offline verification of any downloaded file against a trusted `ahma` is `ahma release-manifest check RELEASE-MANIFEST RELEASE-MANIFEST.sig <files...>`.

---

## 7. HTTP Bridge & Session Isolation

The Streamable HTTP transport (R8.1–R8.8), session isolation (R10.1–R10.6) and the bridge's
pipeline invariants (RB) are specified in [ahma_http_bridge/SPEC.md](ahma_http_bridge/SPEC.md).
Chat-agent MCP routing (R10.7, R10.8) is in [ahma_core/SPEC.md](ahma_core/SPEC.md).

## 8. Implementation Constraints

### 8.1 Meta-Parameters

These are per-call arguments of the MCP request, never forwarded to the command itself:
`working_directory` (where the command executes), `execution_mode` (sync vs async) and
`timeout_seconds` (operation timeout).

### 8.2 Process Lifetime Hygiene

#### R-PROC: Child Process Lifetime

- **R-PROC.1**: **Child process leaks**: Every `tokio::process::Command` spawn of a child the parent **owns must** set `.kill_on_drop(true)`. By default, dropping a tokio child-process future (e.g. from a timeout) orphans the process, leaving it running in the background. `status()` and `output()` spawn internally, so they are covered by this rule exactly as `spawn()` is.
- **R-PROC.2**: **Owning a child means owning its descendants.** An owned child **must** additionally be spawned as a process-group leader (`process_group(0)`) and torn down with a group kill (`kill(-pgid)` on Unix, the Job Object on Windows), never with `child.kill()` alone. A signal to a single pid reaps the direct child only: killing the `sh` of `sh -c "cargo build"` leaves `cargo` and `rustc` running, detached from any surface that could show or stop them. `kill_on_drop` does **not** cover this — it too signals only the direct child. `shell_pool::ProcessGroupGuard::spawn` is the one way to get a guard, and makes the child a group leader itself, so a guard can never hold a child whose group kill would signal nothing.
- **R-PROC.3**: **Deliberately detached hubs are exempt, and must say so.** A spawn whose entire purpose is to *outlive* its parent — the hub — **must not** set `kill_on_drop`, and uses `process_group(0)` for the opposite reason (to survive the terminal's process group, not to be reaped with it). Such a spawn **must** carry a comment stating that it is intentionally detached, so the exemption is visibly deliberate and not mistaken for an R-PROC.1 violation.
- **R-PROC.4**: **Group-kill is not graceful, and that's accepted.** SIGKILL (the group kill mandated by R-PROC.2) cannot be caught, so a killed child never runs its own signal handlers or cleanup. Git registers removal of `.git/index.lock` against SIGINT/SIGTERM/SIGHUP, not SIGKILL, so a `git` process ahma kills via timeout, cancel, or sandbox denial can leave `.git/index.lock` orphaned, breaking every later git command in that workspace. `kill_process_tree` stays SIGKILL-only because a SIGTERM grace period would add latency to every timeout/cancel across the whole tool surface. The mitigation is detection: `collect_lock_file_suggestions` (`ahma_mcp/src/mcp_service/handlers/await_tool.rs`) scans `.git/` alongside `target`/`node_modules`/`.cargo`/`tmp`/`temp` for stale lock files after an await timeout and surfaces `rm`-style remediation steps, as it does for cargo/npm lock files.
- **R-PROC.5**: **What a sandboxed command leaves running ends with it.** A sandbox is inherited for life by every process a command starts, so a helper that detaches (a build daemon, a local server) keeps the command's confinement after the command is gone, and whichever program finds it next is served by a process that can write only one workspace. The process-group kill (R-PROC.2) does not reach it: detaching is leaving the group, and a background job of a command that ended normally was never signalled at all. Field cases, 2026-11-18: a Gradle daemon started by an agent's sandboxed build served Android Studio, and `ahma doctor` offered "stop the sandboxed java" on every run, which the owner clicked each time (R-DOCTOR.7 reports the symptom, after the fact, one tool at a time); and a review server one session's command started detached ran for three days holding that session's access, where no later session could signal it (R6.2.6). The rule is about lifetime and names no tool. Every command ahma spawns (`Sandbox::base_command`) is one *run*, marked twice: its environment carries `AHMA_SANDBOX_RUN` (`process_guard::SANDBOX_RUN_ENV`), which descendants inherit wherever they move, and on macOS its Seatbelt profile carries a rule only that run has, leave to register one Mach service name nothing looks up (`leftovers::seatbelt_rule`), which the kernel answers for any process (`sandbox_check`) and no process can shed. The second mark exists because macOS shows no one the environment of its own system binaries (`sh`, `python3`, `ssh`); a process is the run's only when the kernel allows it this run's name and refuses it a name no profile grants, so a process in no sandbox, or in one that allows every registration, never matches. When the command ends, however it ends, ahma **must** look at every process (never a thread: Linux lists each as a process of its own) started since it began that still carries a mark and stop the ones others would go on finding: a process still in the command's process group (a background job, `server &`), and a process that left the group and accepts connections (it holds a listening TCP or Unix socket: a daemon). After a normal end each is sent `SIGTERM` and killed half a second later if still there, a process that has exited and only awaits its parent's `wait` counting as gone; after a timeout, a cancel or a dropped guard, where the command is itself being killed and there may be no thread to wait on, each is killed at once (`leftovers::end_at_once`). Two kinds **must** be left alone. A process that left the group and listens on nothing is finishing work of its own (git's automatic repack, the update check many tools spawn): nobody can be served by it, and stopping it on every command would make noise and leave that work forever undone. A process in the group whose input is a pipe is still writing out what the command sent it (`tar cf >(xz > out.tar.xz) dir`, a script that begins `exec > >(tee -a build.log)`; a shell does not wait for these) and ends at end of input: stopping it would truncate the command's own output, and a background job is told apart because a shell without job control gives one `/dev/null`. A guard disarmed without knowing that its command ended (`ProcessGroupGuard::disarm` after a failed status check) signals nothing. This goes through the one owner of a command's processes (`ProcessGroupGuard`, and its twin on the pseudo-terminal path); on Windows the Job Object already ends everything. A server that had not opened its socket when a command returned is not caught, and is what R-DOCTOR.7 reports. On the pseudo-terminal path the leftovers end as soon as the command itself exits, before the rest of its output is read: on Linux the terminal reaches end of file only when every process holding it has closed it, so waiting for that end of file first ran every command that left something running to its time limit (seen on CI's Linux runner); the output is then read until end of file or half a second of quiet, since a process a human let stay may hold the terminal for as long as it lives. A command that ended normally **must** say so in its result, on the pseudo-terminal path too: which processes, why, and the ways to keep one, which are to run the server as its own background command (it lives as long as that command does) or, for a `run_terminal_command` line, to have a human declare it in `tools.long_running` (R2.7.10), whose processes carry no stamp and are left alone (a tool defined in an MTDF file cannot be declared). A helper that serves only its own workspace (`confinement::serves_one_workspace`: the `sccache` profile's per-workspace server, R-PERM.5.5) is left running, because no one outside the workspace finds it, which is the harm. The detached per-user hub never inherits the stamp (`NOT_INHERITED_BY_HUB`). Where only the stamp exists (Linux; an ahma that defers to an outer sandbox, R7.6) the rule is hygiene, not a boundary: a process that clears its environment is not found, and on macOS under an outer sandbox neither is one of the system's own binaries (`python3 -m http.server`, `nc -l`), whose environment is shown to no one; such a process stays as confined as it was, and is what R-DOCTOR.7 reports. The cost is stated, not hidden: a tool whose shared helper is worth keeping warm pays its start on every command until a profile gives each workspace its own (R-PERM.5.5), which is also the only thing that closes the opposite direction (§11).
- **R-PROC.6**: **A host service runs outside the sandbox, never started inside it.** A server that one user's clients share and that holds something only the machine can give (adb's server holds the USB devices) is a *host service*, the opposite of a work daemon (sccache, a Gradle daemon), which does a command's work and stays confined (R-PROC.5, R-PERM.5.5). Its client starts it whenever none is running, so whichever client runs first decides its confinement for everyone: started inside the sandbox it is confined for life, cannot reach what it holds (the profile grants no `iokit-open`, R6.2.7), and answers every later client with nothing, without an error. Field case, 2026-11-26: a sandboxed `adb devices` started adb's server, which listed no phone; restarting it from a plain terminal fixed it. A profile declares each host service as data (`[[services]]`: the program, the arguments that start and stop it, its loopback port and the variable that moves it, what it holds, and a mandatory `cost`, R-PERM.5.2); the `android` profile declares adb's server. Wherever a profile is listed, each service is shown with what it holds, that it runs outside the sandbox, the line that puts it there, and its cost: a sandboxed client reaches a server outside the sandbox, so the agent drives what it holds (for adb, every attached device; through `connect`, `forward` and `reverse`, network ports the sandbox does not reach). When R-PROC.5 stops a process that is an enabled profile's host service, the command's result **must** say that it is one, that it has to run outside the sandbox, and give its restart line for a human to run in a terminal outside it, never the `tools.long_running` advice, which would keep it confined; a kernel denial of its resource says the same (R-DENY.2), and `ahma doctor` finds a confined one wherever its program is installed and restarts it with the profile's own commands (R-DOCTOR.7). ahma starts a host service only when a human names its program in `[sandbox] host_services` (a security-tier setting, never offered at a prompt, R6.2.7's kind): before a sandboxed command whose line runs its client (MTDF tools, `run_terminal_command`, hooks: one step before every spawn, `host_services::prepare_for`), the unconfined ahma starts its server outside the sandbox when nothing listens on its port, and restarts it when what listens is confined, and leaves a server outside the sandbox alone. What the agent cannot choose **must** stay out of its hands: the program is found on ahma's own `PATH`, skipping any folder a sandboxed command can write and any match whose real file is in one (a planted `adb`, or a link to one); its arguments are the profile's; its environment is ahma's own, less the R-PROC.5 stamp, never the command's. ahma **must not** start one when it is itself inside a sandbox (the server would be confined too), nor under `--restrict-network` (the server reaches hosts the sandbox does not, and a sandboxed client cannot reach its loopback port either); each case, and each start, restart or failure, is one line in the command's result. With the setting empty a human starts the server in their own terminal, as the notes say.
- **R-PROC.7**: **ahma's own commands run outside the sandbox, from a closed list.** A few of ahma's commands cannot work inside the sandbox an agent's commands run in: `ahma update` writes a folder on PATH (R-PERM.10.3) and asks the hub to hand over through `~/.ahma`; `ahma web` and `ahma desktop` reach the hub socket there; `ahma doctor` reads ahma's settings there. Measured 2026-11-27: a sandboxed `ahma update` could not write `~/.local/bin`. The built-in `ahma_command` runs them from the unconfined ahma, with R-PROC.6's shape: the agent picks an entry and nothing else. The program is ahma's own executable, the arguments are fixed, and the environment is ahma's own, less the R-PROC.5 stamp and `AHMA_SERVER_CHILD`. The list: `update` (`ahma update --only-newer`: the latest published, attestation-verified release, only if strictly newer than the installed one, into the default directory; no branch, older release, other directory, reinstall or skipped verification, which clap refuses alongside it; no prompt, because a newer signed release of ahma gains an agent nothing); `doctor` (the report only, written for a model, R-DOCTOR; never `--fix`); `web` and `desktop` for the session's first scope, **on macOS only**, where ahma's sandbox denies the pasteboard to every command (R6.2.15), so the pairing code on the clipboard is out of a sandboxed command's reach (`desktop` falls back to `web` where it has no window). What a child prints that could authenticate a surface **must never** reach the agent: `web` and `desktop` answer with a fixed sentence, never the child's output. ahma **must** refuse when it is itself inside a sandbox (what it started would be confined too), and every refusal names the line a human runs (`! ahma <cmd>` in Claude Code). Everything else is the human's, in their own terminal: branch builds, older releases, `uninstall`, `setup`, `settings set`, grants and `doctor --fix`. It runs as a tracked operation; it is mutating (R1.5.6) and crosses the sandbox boundary, so neither ahma's own agent loop nor a trusted folder runs it unasked.

### 8.3 Unified Shell Output

- **R12.1**: All shell commands **must** redirect stderr to stdout (`2>&1`), for the **whole** script. A POSIX shell script is run as one group, `{ script` + newline + `} 2>&1`: appending ` 2>&1` to the text redirected only the last command, was swallowed by a trailing comment, and broke a heredoc whose terminator ended the script (`EOF 2>&1` terminates nothing). fish, PowerShell and cmd keep the plain suffix.
- **R12.2**: AI clients receive single, chronologically ordered stream.

### 8.4 Cancellation Handling

- **R13.1**: Distinguish MCP protocol cancellations from process cancellations.
- **R13.2**: Only cancel actual background operations, not synchronous MCP tool calls (`await`, `status`, `cancel`).
- **R13.3**: **A stop asks the task that runs the operation; the task ends it.** A cancel (the
  `cancel` tool, the TUI, shutdown) or a watchdog timeout of an operation that a task runs
  (`OperationMonitor::ends_by_task`: the async, PTY and session paths) **must not** end the
  operation under its task. It records the ending it wants, with its reason, and signals the
  task, which kills the process tree, hands the workspace on and then publishes that ending
  (R2.7.1), whatever ending the run itself reached: a command that exited on its own just as the
  cancel came still ends cancelled. Ending first and signalling second published `Cancelled` while the workspace was
  still held, so a caller woken by the cancel found it busy. A cancel waits for the ending (so
  "cancelled" means ended) and reports whether the operation ended cancelled; the watchdog does
  not wait. A task that has not ended the operation 5 s after being asked has it ended for it,
  so a stuck task cannot keep an operation alive. An operation no task runs is ended at once.

### 8.5 Concurrency Architecture Principles

#### R18: No-Wait State Transitions

- **R18.1**: State transitions **must never require wait loops or polling**. Code that needs to
  "wait for" another component is a design error.
- **R18.2**: Use state machines with explicit transitions. When a state change occurs, notify listeners immediately through channels or callbacks.
- **R18.3**: Anti-pattern:

```rust
// WRONG: Polling for state change
while !session.is_sandbox_ready() {
    sleep(Duration::from_millis(100)).await;
}
```

- **R18.4**: Correct pattern:

```rust
// CORRECT: watch-channel notification (Operation::completion_watch)
let mut rx = op.subscribe_completion(); // tokio::sync::watch::Receiver<bool>
rx.wait_for(|done| *done).await.ok();   // returns immediately if already true
```

#### R19: RAII for Spawned Tasks

- **R19.1**: When spawning async tasks, the caller **must not** return until the spawn is confirmed live.
- **R19.2**: Use barriers or oneshot channels to confirm task startup:

```rust
let (started_tx, started_rx) = oneshot::channel();
tokio::spawn(async move {
    started_tx.send(()).ok();  // Confirm we're running
    // ... do work ...
});
started_rx.await.ok();  // Don't return until spawn is live
```

- **R19.3**: For tasks that manage lifecycle resources (like sandbox configuration), prefer synchronous execution over spawn unless there's a specific reason for concurrent execution.

#### R20: Single Source of Truth for State

- **R20.1**: Every piece of state **must** have exactly one authoritative location.
- **R20.2**: State observed from multiple components uses watch channels (`tokio::sync::watch`)
  or event listeners with guaranteed delivery — never multiple copies kept in sync.

#### R22: Visual Minimalism

- **R22.1**: Public communications, including user messages, error logs, and documentation, **must** minimize the use of icons and emojis.
- **R22.2**: Standard ASCII text **should** be used for all status indications and visual cues.
- **R22.3**: Emojis are **forbidden** in source code logs and terminal output unless explicitly required for a specific standardized protocol.

#### R23: State Machine Standard

Any non-trivial lifecycle — three or more states, or one where an invalid combination of flags
is representable — **must** be an explicit state machine, not ad-hoc `bool`/`Option` fields
mutated in place. This is the mechanism behind R18.2 and R20.

- **R23.1 — Hand-written, no FSM crate.** Ahma does **not** depend on a third-party
  state-machine crate: none fits (transition-table DSLs such as `rust-fsm` model states as unit
  variants, while ours carry data; `statig` is an event-dispatch framework that fights the
  `watch` observability R18/R20 require; compile-time typestate cannot be stored in a field
  shared behind an `Arc`), and each would enlarge a security product's supply-chain surface.
- **R23.2 — Shared building blocks** in `ahma_common::state_machine`:
  - `FsmState` — implemented by every state enum (`name()` for logs/metrics, `is_terminal()`
    for guards).
  - `InvalidTransition` — the typed error a rejected guarded transition returns.
  - `Observable<S>` — a `tokio::sync::watch`-backed single source of truth shared across tasks:
    `current()`/`read()`, `subscribe()`, guarded `modify()`, event-driven `wait_until()`. It is
    the engine behind `sandbox_state::SandboxStateMachine`.
  - `StateMachine<S>` — a `Mutex`-plus-closure wrapper for **local** state not observed across
    tasks (e.g. OAuth `AuthState`).
- **R23.3 — Shape of a machine.** States are a data-carrying `enum`. Transitions are **named,
  guarded methods** on the owning type (`to_active`, `to_failed`, …) that encode their legal
  predecessors and return `Result<_, InvalidTransition>` (or a domain `Result`). Callers never
  mutate the state field directly. A transition out of a terminal state is rejected, not
  silently applied.
- **R23.4 — Observability.** Cross-task lifecycles use `Observable` (or another `watch`-based
  channel) so observers never poll (R18). Do **not** keep a shadow copy of any field the machine
  owns (R20).
- **R23.5 — Tests.** Every machine tests the happy-path sequence and that each illegal
  transition is rejected and leaves state unchanged. Reference implementation:
  `ahma_common::sandbox_state`.
- **R23.6 — Exemptions.** Enums used purely as **classifiers** or **strategy selectors** (e.g.
  `GrantStatus`, `ReduceMode`, `TransportMode`) have no transitions and are exempt.

#### R24, R25: TUI

Specified in [ahma_tui/SPEC.md](ahma_tui/SPEC.md); two rules there bind every surface: wire
types evolve by `#[serde(default)]` fields only (R24.5), and operation identity is computed
where the operation starts and carried on the wire (R24.7).

#### R26: Built-in file tools

The file tools ahma serves itself (`read_file`, `write_file`, `replace_in_file`, `multi_edit`,
`apply_patch`, `list_dir`, `file_search`, `grep_search`, `fetch_webpage`) follow one contract.
User guide: [docs/file-tools.md](docs/file-tools.md). The harness file tools — all of these
except `fetch_webpage`, plus `todo_write` — are withheld from clients that ship native
equivalents (Claude Desktop, Claude Code, Cursor, VS Code: `BuiltinTool::is_harness_file_tool`,
`McpClientType::has_native_file_tools`).

- **R26.1 — Read before change.** Overwriting or editing an existing file **must** be refused
  unless this session read it and its modification time and length are unchanged since; a
  successful write re-records it. New files need no read.
- **R26.2 — An edit names one place.** `old_str` **must** match exactly once unless
  `replace_all`; a miss reports the nearest match (whitespace-insensitive, or the first line's
  position).
- **R26.3 — All or nothing, atomically.** `multi_edit` and `apply_patch` **must** compute every
  change before writing any; each file is replaced via a temp file and rename, keeping
  permissions. A file's CRLF line endings are preserved.
- **R26.4 — Bounded, and says so.** `read_file` (2000 numbered lines, 2000 chars a line, binary
  refused), `grep_search` (200), `file_search` (1000), `fetch_webpage` (50,000 chars) **must**
  state when they cut and how to narrow. Search **must** respect `.gitignore`.
- **R26.5 — Same guard, same audit.** Every path any of them writes, including an `apply_patch`
  move target, passes the exec-config write guard and is audited (R-HANDOFF), and is
  scope-checked including not-yet-existing paths (`..` refused).
- **R26.6 — Other harnesses' vocabulary.** Tool and argument names models are trained on
  (`Edit`, `str_replace`, `apply_patch`, `file_path`, `old_string`…) are mapped to these tools
  by the name/argument healer; a name that is itself a known tool is never remapped.
- **R26.7 — What a surface reads for a person.** A panel of `ahma web`, `ahma desktop` or
  `ahma tui` that shows a person a folder or a document **must** read it through the session's
  own MCP worker, with `files_list` and `files_read`, and never from the surface's own process:
  the worker holds the committed scope (R5), so a browser tab can show what the session's tools
  can read and nothing else. Both take a `path` and the `root` the panel is rooted at, absolute
  paths only (the worker's directory is not the workspace). Each path, with links followed,
  **must** lie inside a scope and be `root` or inside it: the scope also holds the temp
  directory (R5.2.5) and granted folders, and a panel rooted at the workspace must not follow
  a link out of it. Below `root`, what a listing leaves out **must not** be opened by naming it
  either: a hidden file or folder, one `.gitignore` leaves out, and anything below such a
  folder is refused as "not shown", by the same walker that makes the listing. Each read
  **must** pass team policy's read rules (R-POLICY.4); a folder policy forbids is refused and
  an entry it forbids is left out of a listing. These checks are ahma's own: the kernel sandbox
  (R6) confines the commands a session runs, not the worker's own reads.
  A listing is one level, respects `.gitignore` (inside a git repository, as git does), leaves
  out hidden entries, puts folders first,
  holds at most 2000 entries and says when it was cut; a search by name returns at most 50
  files; a document is returned whole and unaltered up to 1 MiB, and a larger file, a binary
  file and a folder are refused with what they are.
  The two tools are offered to no model (`BuiltinTool::is_for_surfaces_only`): `tools/list`
  for every client and the agent loop's toolset leave them out, and their names stay reserved
  (R1.5). Hiding them is economy, not a boundary: a model that calls one by name gets nothing
  `list_dir`, `file_search` and `read_file` would not give it. Because a person, not the model,
  reads the result, a call **must not** record the read R26.1 asks for, its result **must
  not** carry an operation that finished (R2.7.5), which is the model's to receive, and the
  harness guard that stops a model repeating a failed call **must not** count it.
- **R26.8 — A relative path is below the workspace.** A path a model gives one of these tools
  (`path` of `read_file`, `write_file`, `replace_in_file`, `multi_edit` and `list_dir`;
  `base_dir` of `file_search`, `grep_search` and `apply_patch`) names a file as given when it
  is absolute, and otherwise the file below the workspace, which is the session's first
  scope. With no folder given, `list_dir` and the three `base_dir` tools mean the workspace
  itself. It **must not** be read against the server process's own directory: a hub's worker
  runs in the hub's runtime directory (R-HUB.12), so `read_file {"path": "src/lib.rs"}` named
  a file that was not there, while `apply_patch` and the two searches already looked below
  the workspace, and a read of `a.rs` and a patch to `a.rs` were two different files.
  Resolving decides nothing about access: the resolved path is checked against the scopes
  like any other (R5), team policy and the trust-handoff guard see the resolved path, and a
  relative path that climbs out of the workspace is refused. The two surface tools of R26.7
  are different on purpose: they refuse a relative path.

---

## 9. Requirement index

Where each requirement family is defined. Ids never move between numbers; they move between
files with the code that implements them.

| Ids | Topic | Defined in |
|---|---|---|
| R1–R4 | Tools, operations, execution mode, schema | this file §3 |
| R-CFG | Configuration sources, tiers, retirement of `AHMA_*` | this file §3.5 |
| R5–R7 | Sandbox scope, platform enforcement, nested sandboxes | this file §4 |
| R-HANDOFF, R-PERM, R-DOCTOR | Trust handoff, permissions, doctor | this file §4 |
| R-HARDEN, R-POLICY | Hardening roadmap; one policy decision point and team policy in Cedar | this file §4 |
| R-LOG, R9 | Project logging, safe live-log access | this file §4.5 |
| R-WEB (R-NET: R-WEB.16.8's name for subprocess egress approval) | Web and subprocess egress | this file §4.6 |
| R-HTTP | Outbound HTTP | this file §4.7 |
| R-CRYPTO | Cryptography ahma chooses: TLS, certificates, signatures | this file §4.8 |
| R-SETUP, R-UNINSTALL, R-LIFECYCLE, R-HUB, R-ISO, R-SIGN | Install, lifetime, hub, test isolation, signing | this file §6.5 |
| R-PROC, R12, R13, R18–R20, R22, R23, R26 | Process lifetime, shell output, cancellation, concurrency, state machines, file tools | this file §8 |
| R-SK | Agent skills (R-SK6, R-SK7: [AGENTS.md](AGENTS.md)) | this file §10 |
| R8, R10, RB | Streamable HTTP, session isolation, bridge invariants | [ahma_http_bridge/SPEC.md](ahma_http_bridge/SPEC.md) (R10.7–R10.8: [ahma_core/SPEC.md](ahma_core/SPEC.md)) |
| R24, R25 | TUI work view and chat | [ahma_tui/SPEC.md](ahma_tui/SPEC.md) |
| R15, R16, R-TIMEOUT, R-GUARD, R-DOC, R-HELPER, R-HARNESS, R-TEST-PATH | Testing and contribution rules | [AGENTS.md](AGENTS.md) |

Each crate's `SPEC.md` states what that crate must guarantee; start with
[ahma_mcp/SPEC.md](ahma_mcp/SPEC.md) (the engine) and
[ahma_common/SPEC.md](ahma_common/SPEC.md) (the shared contracts).

---

## 10. Agent Skills (R-SK)

Requirements for the agent skill files (`SKILL.md`) bundled with Ahma: machine-readable guides
that help AI coding assistants use Ahma effectively.

### R-SK1 — Canonical skill location

The primary `/ahma` skill MUST be maintained at `skills/ahma/SKILL.md` and symlinked from
`.agents/skills/ahma/SKILL.md`. The symlink must resolve correctly from the workspace root. The
`ahma` skill incorporates all sub-workflows including code complexity analysis (`/ahma simplify`).

### R-SK2 — YAML frontmatter

Every `SKILL.md` MUST have a YAML frontmatter block with:
- `name`: short identifier matching the `/` invocation name
- `description`: rich trigger-phrase description for skill dispatcher routing
- `user-invocable`: `true` if the user can invoke it directly with `/name`

### R-SK3 — Size limit

Skills MUST NOT exceed **500 lines**. Keep content dense: use tables, bullet lists, and code
snippets rather than prose paragraphs. Link to `docs/` for deep dives. Enforced by
`scripts/check-guardrails.sh` (AGENTS.md §4 R-GUARD.6).

### R-SK4 — Required sections (ahma skill)

`skills/ahma/SKILL.md` MUST include these sections (any order):

| Section | Content |
|---------|---------|
| Quick Start | mcp.json setup for VS Code, Cursor, Claude Code |
| Tool Bundles | Table of all bundles, how to activate, when to use |
| Built-in Tools | The always-available tools, with examples |
| Sync and Async Modes | What each mode returns; the operation-id pattern with `await`/`status`/`cancel` |
| Sandbox | Scope rules, temp (`disable_temp`), nested sandbox note |
| Key CLI Flags and Settings | Quick-reference table; the few live env vars; link to the full reference |
| CLI Reference | `serve`/`tool` subcommand synopsis |
| Troubleshooting | Common errors and fixes |

Keeping the skill current, validating its symlink, and its division of labour with `AGENTS.md`
are contributor process: AGENTS.md §1 and §3 (R-SK6, R-SK7).

### R-SK8 — Running standard skills

Ahma can also *run* any skill that follows the
[Agent Skills open standard](https://agentskills.io/specification), via `ahma_common::skills`
(discovery/parsing) and the ahma TUI chat dispatch.

- **R-SK8.1 Discovery**: skills are discovered from, in precedence order:
  `<workspace>/.agents/skills/`, `<workspace>/.claude/skills/`, `~/.agents/skills/`,
  `~/.claude/skills/`. The first skill found under a given name shadows later roots (workspace
  beats user-global); roots that resolve to the same directory (symlinks) are scanned once.
- **R-SK8.2 Validation**: `SKILL.md` frontmatter is validated per the standard — required `name`
  (1–64 chars; lowercase alphanumerics and hyphens; no leading/trailing/consecutive hyphens;
  must match the skill directory name) and required non-empty `description` (≤1024 chars).
  Unknown fields and nested maps (`metadata:` etc.) are tolerated and ignored. Invalid skill
  directories MUST be disclosed with the reason (in `/skills` output), never silently hidden.
- **R-SK8.3 User invocation (TUI)**: in the TUI chat, `/<name> [args]` invokes a discovered
  skill. Built-in commands are matched first, so a built-in always shadows a same-named skill.
  `/skill <name> [args]` is the explicit form (a missing name is reported, not treated as an
  unknown command); `/skills` and bare `/skill` list the discovered skills. Discovered skills
  also appear in the `/` command navigator.
- **R-SK8.4 Injection**: the chat pane displays the typed command; the LLM receives the full
  `SKILL.md` instruction body plus the user's arguments — on the invoking turn **and every later
  turn** of the conversation, so the skill stays in effect. Context-size accounting counts the
  injected payload, not the short displayed text.
- **R-SK8.5 `user-invocable` gate**: the `user-invocable` frontmatter extension (R-SK2) gates
  slash invocation. Absent means `true`, so third-party standard skills (which do not know the
  field) remain invocable. `user-invocable: false` skills are listed with a marker but cannot be
  slash-invoked and are not offered in the navigator.

---

## 11. Known gaps

Every requirement not yet met is listed here and nowhere else as a status; the body marks it
`(open: §11)`.

- **Windows filesystem boundary** (R6.3.3, R6.3.9, R-HANDOFF.4): AppContainer spawn isolation holds both ways on `windows-latest` but is disabled: ordinary tools need `NUL` (denied to application packages; fixing it needs an administrator) and the scope's ancestors (traverse and stat denied). Enabling it needs a design for granting both.
- **Linux trust-handoff deny tier** (R6.1.7): prevention exists but is opt-in (`linux_deny_tier = "namespace"`) and falls back to detection where unprivileged user namespaces are denied (stock Ubuntu 23.10+, Docker, a nested ahma). Still open: prevention by default (or an `ahma setup` AppArmor `userns` profile), paths created during a command, and Landlock's no-inherit rule once a kernel ships it.
- **Developer-ID signing and notarization** (R-SIGN.1 — TODO: configure Apple secrets): wired in the release workflow and activates when the maintainer adds the six Apple secrets (`APPLE_DEVELOPER_ID_*` / `APPLE_NOTARY_*`, `docs/release-signing.md`). Until those secrets are configured, macOS release binaries ship linker-ad-hoc signed, so `scripts/install.sh` and `ahma update` must re-sign them ad hoc (`--options runtime`), changing the on-disk SHA-256 and relying on the unsigned local `ahma.install-receipt` record for `ahma verify --self`. Once the secrets are added, macOS releases install byte-identical with no receipt needed.
- **Outbound TLS classical fallback while GitHub lacks post-quantum key exchange** (R-CRYPTO.3 — TODO once GitHub enables hybrid PQ TLS): `github.com`, `api.github.com`, `raw.githubusercontent.com`, `uploads.github.com`, `codeload.github.com`, and `ghcr.io` currently reject `X25519MLKEM768` and `secp384r1`, forcing `tls_profile::key_exchange_groups` to retain `X25519` and `secp256r1` as fallbacks on outbound HTTPS connections. Remove both 256-bit classical groups as soon as GitHub's hosts accept a hybrid post-quantum group (or P-384).
- **Upstream post-quantum SSH keys, X.509 certificates, and macOS/Windows Cargo TLS** (R-CRED.12, R-CRYPTO.6, R-DOCTOR.14 — TODO once GitHub and upstream ecosystems support them): (1) once GitHub accepts OpenSSH's `ssh-mldsa44-ed25519` key type, add direct host-side key-file parsing and signing for `ssh-mldsa44-ed25519` in the SSH key broker and advise it in `NEW_KEY_COMMAND` / `ahma doctor`; (2) once `rustls` and its clients support post-quantum X.509 certificates, upgrade `local_tls` from ECDSA P-384 to ML-DSA; (3) once Cargo ships post-quantum TLS on macOS (`cargo#17864`) and Windows (`cargo#17857`), update `ahma doctor` to recommend `rustup update stable`.
- **Link broker** (R-LINK.1, R-LINK.4, R-LINK.6): rung 2 for a link asked on the MCP path — the TUI's, `ahma web`'s and `ahma desktop`'s answers — where today a client that cannot show a question is refused at once; and a persistent shell session (`session_id`), whose commands share one long-lived shell no per-command lease can reach, so they keep no link broker. On Linux, `xdg-open` run inside the sandbox may reach an already-running browser over the D-Bus session bus, which Landlock does not mediate, so there the broker will be the consented way to open a link but not yet the only one.
- **SSH key broker, remaining** (R-CRED.3, R-CRED.7): asking at the MCP client (elicitation) or the TUI while a command waits — today an MCP command is refused with the line and the human grants with `ahma permissions grant ssh-sign`; forwarding the client's `SSH_AUTH_SOCK` as a session option; denying a direct connect to the human's agent socket on Linux, where Landlock does not mediate a unix-socket connect (R-CRED.11) — masking it in the opt-in mount-namespace tier (R6.1.7) is the likely route, as for container sockets.
- **Kernel denial records off macOS** (R-DENY.1): Linux and Windows still judge refusals from text; Landlock's audit records need privileges an ordinary user rarely has.
- **One run outside the sandbox from MCP and the TUI** (R-ESCAPE): offered in Claude Code's dialog for hooked commands only.
- **`ahma permissions grant`** (R-PERM.2.1): granting goes through each kind's own command (`ahma sandbox grant`, `ahma egress allow`, `ahma network allow`); the unified `grant` verb covers `ssh-sign` and `open-url` only.
- **A hook question asked in a live MCP session** (R-PERM.6.1 rung 1): a hook denial is asked in Claude Code's dialog (R-PERM.10) or the TUI, never through a live MCP session for the same workspace.
- **A shared helper started outside the sandbox serves a sandboxed client** (R-PROC.5, R-HANDOFF.6): a tool that keeps one helper for the whole machine and finds it through a file or a loopback port (a Gradle or Kotlin daemon, an editor's language server) lets a sandboxed build hand its work to a helper the IDE started unconfined, which then runs it outside the sandbox with no message. R-PROC.5 ends the helpers a sandboxed command starts; nothing general stops a sandboxed client from reaching one it did not start, because the kernel rule would have to know each tool's rendezvous. Reasoned from the mechanics, not reproduced. The route is one helper per workspace, as data in the tool's profile (R-PERM.5.5), as `sccache` has; `--restrict-network` refuses loopback and so closes it for helpers reached by port.
- **Container daemon sockets on Linux** (R-HANDOFF.6): Landlock at the ABI ahma uses does not mediate `connect(2)` to a pathname unix socket, and ahma has no other rule there, so a command whose user may reach a daemon socket (the `docker` group for `/var/run/docker.sock`, rootless Docker or podman under `$XDG_RUNTIME_DIR`) can use it. Masking the sockets in the opt-in mount-namespace tier (R6.1.7) is the likely route.
- **The hub's token protects least where there is no filesystem boundary** (R-HUB.13): on Windows a command can read `hub.token` and connect; on Linux a command can reach the socket and the token is the only barrier (the runtime directory is in no Landlock ruleset and the token is never in an argument or environment variable; that a command cannot read a holder's memory or `/proc/<pid>/environ` rests on Landlock's ptrace scoping, pinned by `red_team_a_sandboxed_command_cannot_read_the_hubs_token_or_its_holder`); under macOS deferral to an outer sandbox (R7.6) that sandbox, not ahma's, decides whether a command can connect or read the token. A hub socket the operator places in a directory a sandbox can read puts its token there too.
- **Hardening roadmap and team policy** (R-HARDEN.2–8, R-POLICY.4–6): planned. Team policy does not yet reach the Linux kernel for a path inside the scope (R-POLICY.4; macOS and ahma's file tools hold it), the audit log does not record a decision's stage (R-POLICY.5), and `ahma policy verify` checks named cases rather than proving them (R-POLICY.6). A grant is refused when team policy forbids reading *or* writing its path, since `classify_grant_risk` does not yet know the access asked for.
- **`truncate(2)` outside the scope on Linux before 6.2** (R-HARDEN.1): Landlock has no truncation right before ABI 3, so on those kernels a sandboxed command can still truncate a file it cannot open for writing; ahma says so in its partial-enforcement warning.
- **Another process's environment is readable on macOS** (R-HARDEN.2): `sysctl(KERN_PROCARGS2)` returns the arguments and whole environment of any same-user process, and no Seatbelt rule gates it, `deny default` included (measured 2026-11-25). The hub and its workers now start without secret-looking variables, except those an LLM provider names and `[sandbox] env_allow`; the editor or agent that started a session is not ahma's and stays readable, as do the provider keys the hub keeps. `--restrict-network` keeps what is read from being sent anywhere. Linux refuses the same read (`/proc/<pid>/environ`) through Landlock's ptrace scoping, pinned by `red_team_a_sandboxed_command_cannot_read_the_hubs_token_or_its_holder`.
- **The crates.io token is readable** (R-PERM.5, R6.2.3): the shipped `rust` profile grants `~/.cargo` read+execute, so `~/.cargo/credentials.toml` is readable by a sandboxed command on macOS and Linux; it is on no read denylist. Cargo needs it only to publish. Denying it on macOS is one Seatbelt rule; Linux needs the ruleset to grant `~/.cargo` piecewise.
- **Explicit hook allow on Cursor and Antigravity** (R5.5.5): their PreToolUse allow contract is unverified, so the shell hook sends a plain `allow`.
