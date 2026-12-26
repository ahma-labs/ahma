# ahma_log_monitor Crate Specification

* **Status**: Approved
* **License**: MIT OR Apache-2.0
* **Depends on**: no workspace crate
* **Used by**: `ahma_mcp` (the `monitor_level` option of `run_terminal_command` and MTDF tools;
  redaction on every streamed line), re-exported as `ahma_mcp::log_monitor`; `ahma_llm_monitor`
  (redaction of a provider's error text, root SPEC R-LOG.5); `ahma_http_bridge` and
  `ahma_http_mcp_client` (`safe_log_text`, root SPEC R-LOG.10)

## 1. User Story / Problem Statement

*As an agent running a long command, I want to be told when its output shows an error,
with enough context to act, without reading the whole stream myself.*

## 2. Acceptance Criteria

- `LogLevelDetector` classifies a line's level (error, warn, info, debug, trace) by regex.
- `LogRingBuffer` keeps the last `LOG_CONTEXT_LINES` (100) stdout and stderr lines.
- `LogMonitor` fires on a line at or above `monitor_level` on the chosen stream(s), returns
  a `LogSnapshot` of the recent context, and rate-limits itself (60 s by default).
- `redact_sensitive_line` / `redact_sensitive_text` remove authorization headers, tokens and
  similar secrets. Every streamed output line passes through them before it is stored,
  spilled or sent anywhere.
- `safe_log_text(raw, max_chars)` makes text ahma did not write safe for one log line
  (root SPEC R-LOG.10): control characters and line breaks become spaces, the line is
  redacted, then it is clipped to `max_chars` characters with a note of how many were
  cut. It redacts before it clips, so a secret cut in two by the limit leaves nothing
  behind.
- **A secret is removed in every shape it arrives in, not only as `KEY=value`.** The same
  function redacts command output and the execution audit log's argument summary, which is
  serialised JSON, so the rules cover:
  - a name that says the value is a secret (`password`, `passphrase`, `secret`, `token`,
    `api_key`, `access_key`, `private_key`, `secret_key`, `credentials`, and any name ending
    in one), written as `name=value`, `name: value`, **a key in quotes** (`"name":"value"`,
    also escaped inside a JSON string), or a flag and its next word (`--name value`). A quoted
    value is taken whole, spaces included;
  - an upper-case name ending in `_KEY`, `_PAT` or `_CREDENTIALS` that is assigned with `=`;
  - `Authorization`, `Bearer`, `Cookie` and `Set-Cookie` values;
  - the password in `scheme://user:password@host` and in `-u user:password`;
  - tokens known by their own shape: AWS access key ids, GitHub, GitLab, Slack, Google,
    Stripe, Hugging Face, npm and Groq tokens, `sk-` provider keys, JSON Web Tokens;
  - a PEM private key block that is on one line, as the audit log's flattening leaves it.
- One table-driven test holds one case per shape, reports every case that is open, and never
  prints a value. A second holds lines that must come back unchanged (`--max-tokens 100`,
  `docker run -u 1000:1000`, `ssh://git@host`, `cache_key=…`), so a rule is not widened into
  ordinary output by mistake. Before these rules, all 29 cases of the first test were open:
  the one rule that read a name required `[:=]` straight after it, so no JSON key matched.
- **What it does not do.** Each line is redacted on its own. Of a PEM key printed across
  lines, the `BEGIN` line is removed and the base64 lines under it are not. A secret with no
  name beside it and no known shape (a bare password as a positional argument) is not
  recognised. Redaction lowers what a log holds; it is not a reason to pass a secret on a
  command line.

## 3. Non-Functional Requirements

- Pure and synchronous: no I/O. Delivering an alert (an `Alert` event on the operation,
  pushed as a progress notification) is the caller's job.

## 4. Out of Scope

- LLM-based analysis — that is the `livelog` tool type (`ahma_llm_monitor`).
