# Execution audit log

ahma writes an append-only record of every command it runs, and of every write it
makes that hands execution to something outside the sandbox.

```text
<project log dir>/audit.jsonl
```

That is the sibling of `operations/`, so the audit log inherits the same
per-project isolation and the same one-time "ahma is writing logs here"
disclosure. `ahma serve` prints the directory on startup; `--log-dir` and the
`log_dir` setting move both together.

## Why it exists

Per-operation output already lands in `<project log dir>/operations/<id>.log`.
Output is not provenance. It tells you what a command printed — not that the
command happened, when, in which directory, what it actually was after argument
construction, or what it wrote that a trusted component will execute later.

## Format

One JSON object per line, `type`-tagged, with an RFC 3339 `timestamp` (UTC,
written `+00:00`). It is the same envelope and the same field names the
task-vault audit log uses, so a single
reader parses both. A call both logs record carries the same `operation_id` in
each, so they join on it.

### `tool_call`

Written **before** the process is spawned. A crash, a kill, a hang, or a machine
losing power still leaves this record — a `tool_call` with no matching
`tool_complete` is evidence, not a gap.

```json
{
  "timestamp": "2026-08-07T18:22:41.113+00:00",
  "type": "tool_call",
  "operation_id": "op_41_cargo",
  "tool_name": "run_terminal_command",
  "args_summary": "{\"command\":\"cargo nextest run\"}",
  "working_dir": "/Users/me/github/project",
  "command": "/bin/zsh -c cargo nextest run",
  "session_id": "03a8d1a1-14ac-4cc2-b9b0-37524b550659",
  "client": "claude-code",
  "scopes": ["/Users/me/github/project"],
  "lane": "exclusive",
  "queue_reason": "it has a heredoc (`<<`), which ahma cannot read",
  "workspace": "/Users/me/github/project",
  "effect": "reads_sources"
}
```

`command` is the command **as it will actually run** — after subcommand aliasing,
argument construction, and shell selection — not the request that produced it.
`session_id`, `client` and `scopes` say which agent session asked and what its
sandbox allowed at the time, so a human reading one checkout's log can tell three
agents sharing it apart (SPEC R5.4). They are absent when the session has not
committed a scope yet.

`lane`, `queue_reason`, `workspace` and `effect` say how the call was let into its
workspace ([workspace-queue.md](workspace-queue.md), SPEC R2.7): its lane
(`exclusive`, `read_only` or `service`), why an exclusive command takes its turn at
all, the workspace it is ordered in, and what it does to sources (`unknown`,
`reads_sources`, `rewrites_sources`; exclusive only). `queue_reason` is absent when
there is nothing to explain (a tool that declared itself exclusive, a PTY or session
command), and `effect` when the queue is off.

### `hook_decision`

Written by `ahma hooks exec` for **every** native shell command a harness hands it
(Claude Code's Bash, Cursor's terminal, …), whatever it decided: `rewrite` (the
command runs in ahma's sandbox), `unchanged` (hooks inactive, or the command was
already wrapped), `deny_pending_consent`, `allow_unsandboxed` (the user's
session consent, SPEC R5.5.3), `ask_grant`, `refuse_unrunnable` (a `sudo` command a harness
that cannot ask is told to hand to the human, SPEC R-ESCAPE.4), or
`unsandboxed-once-approved` (a command the human approved running once outside the sandbox,
SPEC R-ESCAPE.3; a `sudo` appears with the `-A` that asks for its password in a dialog). A pass-through used to leave no trace, which is how
a session that ran unsandboxed for days could not be reconstructed afterwards.

```json
{
  "timestamp": "2026-10-02T06:10:21.062+00:00",
  "type": "hook_decision",
  "decision": "rewrite",
  "cwd": "/Users/me/github/project",
  "command": "git clone … ../alt4/project",
  "session_id": "8c82f690-dec1-4232-bfdb-7d10a2ce6903",
  "platform": "claude"
}
```

### `tool_complete`

Written on every terminal path: exit, failure, timeout, cancellation.

```json
{
  "timestamp": "2026-08-07T18:23:09.884+00:00",
  "type": "tool_complete",
  "operation_id": "op_41_cargo",
  "success": false,
  "duration_ms": 28771,
  "exit_code": 101,
  "outcome": "failed",
  "queue_wait_ms": 41210,
  "holder_op": "op_40_cargo",
  "holder_title": "cargo fmt --all && cargo clippy --all-targets"
}
```

`outcome` is one of `completed`, `failed`, `timed_out`, `cancelled`, and is always the
state the operation itself ended in: a command that gave up waiting for its
`tools.mutex_groups` gate ended `Failed`, so it is `failed` here. `exit_code` is absent
when the process was killed rather than allowed to exit.

`queue_wait_ms` is how long the command waited for its workspace (SPEC R2.7.1): `0`
when its turn came at once, absent when it took no place in line (a read-only or
service command, or `tools.workspace_queue = false`). It is part of `duration_ms`,
which runs from the call's arrival, so the command itself ran for the difference.
`holder_op` and `holder_title` name the operation holding the workspace when it
first had to wait. A command that was never run because its turn did not come in
time (`Not run: …`) or was cancelled while queued still records its wait, since it is
the costliest kind.

### `edit_refused`

An edit refused because a command that may rewrite sources held its workspace (SPEC
R2.7.8), by ahma's own file tools or a harness's edit guard. The holder is absent
when its record could not be read.

```json
{
  "timestamp": "2026-11-29T10:02:11.402+00:00",
  "type": "edit_refused",
  "path": "/Users/me/github/project/src/lib.rs",
  "holder_op": "op_40_cargo",
  "holder_title": "cargo fmt --all"
}
```

### `trust_handoff_disclosure`

The highest-value entry in the log. ahma's `Disclose` tier (SPEC R-HANDOFF) lets
the agent write files users genuinely ask it to edit — `.vscode/tasks.json`,
`.git/config`, harness configuration — and warns in the tool result. That warning
is transient, and the whole shape of a trust-handoff attack is that execution
happens *later*, when nobody is looking at the transcript any more. This is the
durable half.

```json
{
  "timestamp": "2026-08-07T18:25:02.401+00:00",
  "type": "trust_handoff_disclosure",
  "path": ".vscode/tasks.json",
  "trigger": "VS Code runs `folderOpen` tasks automatically when the folder is opened",
  "tool_name": "write_file"
}
```

Recorded only after the bytes reach disk. A refused (`DenyWrite`) or failed write
produces no entry — the log must never report a handoff that did not happen.

### `handoff_write`

A write ahma would have refused and could not stop. On Linux and Windows the
kernel does not hold the deny-write tier — every resolved `<git dir>/hooks` and
the project's `.ahma/` — so a shell command can write there (SPEC R6.1.7,
R-HANDOFF.4). ahma inventories those paths before each command and compares
after it; every entry that changed is one record, alongside the
`TRUST-HANDOFF WRITE` line at the top of the tool result. See
[security-sandbox.md](security-sandbox.md#detected-not-prevented-linux-and-windows).

```json
{
  "timestamp": "2026-10-03T09:14:52.310+00:00",
  "type": "handoff_write",
  "operation_id": "op_52_bash",
  "path": "/home/me/project/.git/hooks/pre-commit",
  "change": "created",
  "trigger": "git runs files in .git/hooks outside any sandbox; review before your next git command",
  "tool_name": "bash"
}
```

`change` is one of `created`, `modified`, `removed`, `made_executable`. The
record says the entry changed while the command ran, not that the command
changed it: your editor, or another agent, may have written it in that window.
Not written on macOS, where the kernel refuses the write itself.

### `sandbox_denial`

The durable copy of the structured `sandbox_denial` payload (SPEC R5.4.7): a
working directory rejected up front, or an out-of-scope path the kernel refused
at runtime.

```json
{
  "timestamp": "2026-08-07T18:26:11.007+00:00",
  "type": "sandbox_denial",
  "operation_id": "op_44_sh",
  "path": "/etc/hosts",
  "access": "read+write",
  "tool_name": "run_terminal_command"
}
```

### `link_opened` / `link_refused`

The link broker opened, or did not open, a web link a command asked for
([open-links.md](open-links.md), SPEC R-LINK.9). `url` holds the scheme, host, port and path,
and only the lengths of the query and fragment. `link_refused` adds `why` (not a web link,
over the per-command cap, no grant, opener failed); `url` is absent when the argument was not
a web link.

## Redaction

Argument summaries, command strings, and paths pass through the same secret
redaction operation output already goes through before it is spilled — the same
rules, the same `[REDACTED]` marker. An audit log that captures secrets is a
liability, not a control.

Values are flattened to one line and length-bounded before they are written, so a
multi-line argument cannot smuggle a secret past a line-oriented rule or break
the one-line-per-event invariant.

## Retention

The audit log is **not** swept by log retention. `cleanup_old_logs` prunes
managed rolling logs (`ahma.log*`, `ahma_bridge.*`) after 24 hours and a
background sweep prunes `operations/*.log` on the same window; neither matches
`audit.jsonl`. A trail that silently deletes its own oldest entries is not an
audit trail.

The consequence is that the file grows for as long as the project is worked on.
Entries are small (a few hundred bytes; hard-capped well under 4 KiB) and there
are two per command plus one per disclosed or detected write, so a heavy day of
ten thousand commands costs single-digit megabytes. If you want a retention
policy, apply your own — deliberately, and ideally by archiving rather than
deleting.

## Failure behaviour

An audit write can never fail a command. If the log cannot be written the error
is reported at `warn` with the path and execution continues. It is never silent:
an audit trail that stops without saying so is worse than one that was never
there, because it is still believed.

## Configuration

None, by design: an audit log you can switch off is off where it matters. The location
follows `--log-dir` / `log_dir`.

## Related

- [security-sandbox.md](security-sandbox.md) — the sandbox this log records the
  decisions of, including the trust-handoff tiers.
- [permissions.md](permissions.md) — how a denial becomes a question, and how a
  grant is made.
- [task-vault.md](task-vault.md) — the task-vault audit log, which uses the same
  event envelope and field names for `tool_call` / `tool_complete`.
