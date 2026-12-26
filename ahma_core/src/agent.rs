use ahma_common::http_retry::{
    Idempotency, RetryPolicy, ServiceError, classify_status, find_service_error,
    send_with_retry_using,
};
use ahma_common::hub::{ClientMsg, HubChatMessage, HubRelay};
use ahma_http_mcp_client::http_client::{HttpClient, classify_send_error};
use ahma_http_mcp_client::streamable::{
    ConflictRetryPolicy, ConnectOptions, Connector, StreamableHttpMcpClient, ToolCallOutcome,
};
use ahma_llm_monitor::ChatMessage;
use ahma_llm_monitor::client::LlmClient;
use ahma_mcp::ActiveAgentSession;
use async_trait::async_trait;
use futures::future::join_all;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc::Sender;
use tracing::{info, warn};

/// A failed agent turn, as the person reading the TUI should see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentError {
    /// Summary first, then what to do, then `Details:` (SPEC R-HTTP.3).
    pub message: String,
    /// The connection's fault rather than the request's, so the same turn may
    /// succeed if sent again (SPEC R-HTTP.2). The TUI's one automatic retry
    /// keys off this, never off the text.
    pub transient: bool,
}

impl AgentError {
    /// A model endpoint's failure, worded by which endpoint it was.
    pub fn from_llm(error: ahma_llm_monitor::LlmMonitorError, base_url: &str) -> Self {
        let error = error.into_service_error(base_url);
        Self {
            transient: error.is_transient(),
            message: error.to_string(),
        }
    }

    /// A failure of the request itself (bad configuration, a refused tool):
    /// retrying the same turn cannot help.
    pub fn permanent(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transient: false,
        }
    }
}

impl From<String> for AgentError {
    fn from(message: String) -> Self {
        Self {
            message,
            transient: false,
        }
    }
}

impl From<&str> for AgentError {
    fn from(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            transient: false,
        }
    }
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Debug, Clone)]
pub enum AgentEvent {
    Token(String),
    /// Reasoning / "thinking" text streamed from the model, shown in lower
    /// contrast so the user can see it is thinking without it dominating.
    Thinking(String),
    Done,
    Error(AgentError),
    ToolCallStarted {
        id: String,
        name: String,
        args: String,
    },
    ToolCallFinished {
        id: String,
        result: String,
        failed: bool,
    },
    Usage(ahma_llm_monitor::client::TokenUsage),
    /// The model's response was cut off by a length/context limit rather than
    /// finishing on its own — surfaced loudly (never silently) so a stalled
    /// "thinking forever" turn is visibly explained, right before the agent
    /// requests a continuation.
    Truncated {
        reason: String,
    },
    /// What the model is doing when no token says so (SPEC R24.10.2): `loading`
    /// (a local model is being loaded into memory; `detail` names it),
    /// `reading` (loaded, now reading the prompt), `tools` (`detail` is what
    /// the model is offered: `core`, `core + git`, `all`).
    Status {
        phase: String,
        detail: String,
    },
}

#[async_trait]
pub trait AgentApprovalGate: Send + Sync {
    async fn request_approval(&self, id: &str, tool: &str, args: &str) -> bool;
}

#[derive(Clone)]
pub struct McpChatConfig {
    pub base_url: String,
    pub workspace_root: PathBuf,
    pub session_id: Option<String>,
    pub external_http_servers: BTreeMap<String, String>,
    pub max_turns: u32,
    pub tool_approval: bool,
    /// All external MCP servers (HTTP and stdio) for agent tool routing.
    pub mcp_connections: ahma_mcp::mcp_client::McpConnectionManager,
    pub minimize_tokens: bool,
    pub small_model_harness: bool,
    /// Model context window in tokens (from `--context-length`, settings, or
    /// profile). Sizes the conversation and tool-result character budgets so
    /// small local models are not flooded past their window.  `None` uses
    /// generous defaults (tighter ones when `small_model_harness` is on).
    pub context_length: Option<u32>,
    /// Tool names classified as non-mutating (read-only or reporting), from
    /// [`ahma_mcp::AhmaMcpService::non_mutating_tool_names`] — computed once
    /// per run rather than looked up per call, so [`needs_approval`] stays a
    /// pure, synchronous function. See that method's doc for the fail-closed
    /// default this implies for any name not in the set. ahma's own tools
    /// only: a `server::tool` name is never looked up here (SPEC R-PERM.1.4).
    pub non_mutating_tool_names: Arc<std::collections::HashSet<String>>,
    /// What this run offers the model, set by [`spawn_agent_task`] (SPEC
    /// R24.12.8). `None` offers every tool it was given.
    pub tool_menu: Option<Arc<crate::tool_menu::ToolMenu>>,
}

// ─── Context budgets (small-model support) ───────────────────────────────────
//
// Local models have hard context windows; flooding them silently truncates
// the *oldest* content (often the system prompt) and degrades tool use.
// These budgets keep the conversation and individual tool results inside a
// predictable share of the window.  All budgets are in characters with a
// ~4 chars/token approximation; exact tokenisation is model-specific and not
// worth a tokenizer dependency here.

/// Approximate characters per token for budget math.
const CHARS_PER_TOKEN: usize = 4;
/// Single tool-result cap (chars) when the context window is unknown.
const DEFAULT_TOOL_RESULT_CHAR_CAP: usize = 60_000;
/// Tighter tool-result cap under `--small-model-harness`.
const SMALL_MODEL_TOOL_RESULT_CHAR_CAP: usize = 8_000;
/// Conversation budget (chars) when the context window is unknown.
const DEFAULT_CONVERSATION_CHAR_BUDGET: usize = 240_000;
/// Tighter conversation budget under `--small-model-harness`.
const SMALL_MODEL_CONVERSATION_CHAR_BUDGET: usize = 24_000;

/// Fraction of the context window (measured from real reported prompt-token
/// usage) at which proactive compaction triggers for small/local models.
/// Tighter than [`DEFAULT_COMPACTION_THRESHOLD`]: quality degrades earlier
/// for small models than for large hosted ones.
const SMALL_MODEL_COMPACTION_THRESHOLD: f32 = 0.70;
/// Fraction of the context window at which proactive compaction triggers
/// when the model is not flagged as small/local.
const DEFAULT_COMPACTION_THRESHOLD: f32 = 0.85;
/// How many of the most recent raw messages proactive compaction always
/// leaves untouched, verbatim — recency matters most for the model's
/// immediate coherence, and tool-call/tool-result pairs must stay adjacent.
const COMPACTION_KEEP_RECENT_MESSAGES: usize = 4;

/// Instructions for the isolated, tools-off compaction call — sent as that
/// call's only user message (not layered onto the real conversation's system
/// prompt). Structured sections (not "just summarize") survive repeated
/// compaction rounds without drifting, and give the model something concrete
/// to act on afterward instead of a vague paragraph.
const COMPACTION_INSTRUCTIONS: &str = "You are compacting an earlier portion of a long tool-using \
    conversation so work can continue without the full history. Do not call any tools. \
    Read the transcript below and respond with EXACTLY this structure, one section per line \
    (bullet points under each, terse, no preamble):\n\n\
    Goal: <the original task, one line>\n\
    Decisions and facts established: <bullets>\n\
    Files touched: <bullets, with paths and line numbers where known>\n\
    Approaches already tried and why they failed: <bullets, or \"none\">\n\
    Pending todos: <bullets>\n\
    Next step: <one line>\n\n\
    Transcript to compact:\n\n";

/// System-prompt suffix that asks for terse output when minimizing tokens.
const MINIMIZE_CONCISENESS_RULE: &str = "\n\nRespond concisely. No preamble, no conversational filler. Output only the tool call, code, or bare answer.";

impl McpChatConfig {
    /// Max characters for a single tool result injected into the conversation.
    ///
    /// Character budgets are derived from the model's context window (or from
    /// generous/tight defaults) using a ~4 chars/token heuristic.
    ///
    /// This and the three methods below were a `ContextStrategy` trait with a
    /// single `BudgetStrategy` implementor, reached through a `context_strategy()`
    /// factory and, for two of the four, a free-function wrapper on top of that
    /// — four hops from caller to a three-arm `match`. Nothing was ever
    /// dynamically dispatched: `context_strategy()` returned the concrete type,
    /// so the trait abstracted nothing at any call boundary. The state it
    /// carried was a copy of three fields already on this struct.
    pub fn tool_result_char_cap(&self) -> usize {
        match self.context_length {
            // A single tool result may use at most a quarter of the window.
            Some(tokens) => ((tokens as usize) * CHARS_PER_TOKEN / 4).max(1_000),
            None if self.small_model_harness => SMALL_MODEL_TOOL_RESULT_CHAR_CAP,
            None => DEFAULT_TOOL_RESULT_CHAR_CAP,
        }
    }

    /// Total character budget for the whole conversation sent to the model.
    pub fn conversation_char_budget(&self) -> usize {
        match self.context_length {
            // Keep a quarter of the window free for the model's response.
            Some(tokens) => ((tokens as usize) * CHARS_PER_TOKEN * 3 / 4).max(4_000),
            None if self.small_model_harness => SMALL_MODEL_CONVERSATION_CHAR_BUDGET,
            None => DEFAULT_CONVERSATION_CHAR_BUDGET,
        }
    }

    /// Suffix appended to the system prompt when minimizing tokens (a
    /// conciseness rule). `None` leaves the prompt unchanged.
    pub fn system_prompt_suffix(&self) -> Option<&'static str> {
        self.minimize_tokens.then_some(MINIMIZE_CONCISENESS_RULE)
    }

    /// Fraction of the context window (0.0-1.0), measured from the *real*
    /// reported prompt-token usage, at which proactive compaction should
    /// trigger — replacing the oldest non-recent history with a structured
    /// summary before the model ever runs out of room. `None` disables
    /// proactive compaction; [`trim_conversation`]'s reactive hard-drop stays
    /// as the last-resort safety net either way.
    ///
    /// Quality degrades well before the hard token wall ("lost in the
    /// middle"), and that cliff comes sooner for small/local models than for
    /// large hosted ones — so the threshold is deliberately tighter under
    /// `small_model_harness`.
    pub fn compaction_threshold(&self) -> Option<f32> {
        // Only meaningful when the window size is actually known — without it
        // there is no denominator to compute a fill fraction against, so the
        // reactive char-budget trim remains the only safety net.
        self.context_length.map(|_| {
            if self.small_model_harness {
                SMALL_MODEL_COMPACTION_THRESHOLD
            } else {
                DEFAULT_COMPACTION_THRESHOLD
            }
        })
    }
}

/// Truncate the middle of `s` to at most `cap` characters, keeping the head
/// (where commands/errors usually start) and the tail (where summaries and
/// exit codes land), with an explicit marker so the model knows content was
/// elided.
pub fn truncate_middle(s: &str, cap: usize) -> String {
    let total_chars = s.chars().count();
    if total_chars <= cap {
        return s.to_string();
    }
    let head_chars = cap * 3 / 5;
    let tail_chars = cap - head_chars;
    let head: String = s.chars().take(head_chars).collect();
    let tail: String = s
        .chars()
        .skip(total_chars.saturating_sub(tail_chars))
        .collect();
    format!(
        "{head}\n…[{} characters elided to fit the model context — use the `status` tool for the full output]…\n{tail}",
        total_chars - cap
    )
}

/// Trim the oldest non-system messages until the conversation fits `budget`
/// characters.  Three things are always preserved: the system prompt (first
/// message), the **first user message** — the original task/goal, so a long run
/// can never trim away its own objective and start wandering — and the two most
/// recent messages (the immediate task state).
/// Index of the first message that may be dropped/compacted: past any system
/// prompt (index 0) and the first user message right after it (the original
/// goal), both of which are always preserved verbatim so a long run can never
/// lose sight of its own objective.
fn protected_head(msg_json: &[serde_json::Value]) -> usize {
    let role_at = |i: usize| -> Option<&str> {
        msg_json
            .get(i)
            .and_then(|m| m.get("role"))
            .and_then(|r| r.as_str())
    };
    let base_head = usize::from(role_at(0) == Some("system"));
    let pin_goal = role_at(base_head) == Some("user");
    base_head + usize::from(pin_goal)
}

pub fn trim_conversation(msg_json: &mut Vec<serde_json::Value>, budget: usize) {
    let content_len = |m: &serde_json::Value| -> usize {
        m.get("content")
            .and_then(|c| c.as_str())
            .map(|s| s.len())
            .unwrap_or(0)
    };

    let mut total: usize = msg_json.iter().map(content_len).sum();
    if total <= budget {
        return;
    }

    let protected_head = protected_head(msg_json);

    // Same trimming decisions as removing one message at a time from
    // `protected_head`, but tracked with a running total and applied as a
    // single batch `drain` instead of an O(n) `Vec::remove` per message.
    let mut dropped = 0usize;
    while total > budget && msg_json.len() - dropped > protected_head + 2 {
        total -= content_len(&msg_json[protected_head + dropped]);
        dropped += 1;
    }
    // A tool result whose assistant call was just dropped would be sent
    // orphaned, which both OpenAI and Anthropic reject with a 400: drop it too.
    while dropped > 0
        && msg_json.len() - dropped > protected_head + 1
        && msg_json[protected_head + dropped].get("role") == Some(&serde_json::json!("tool"))
    {
        dropped += 1;
    }
    if dropped > 0 {
        msg_json.drain(protected_head..protected_head + dropped);
        tracing::info!(
            "small-model context: dropped {dropped} oldest message(s) to fit the {budget}-char conversation budget"
        );
        // Tell the model history was elided so it doesn't hallucinate it.
        msg_json.insert(
            protected_head,
            serde_json::json!({
                "role": "user",
                "content": format!("[{dropped} earlier message(s) were removed to fit your context window. Continue from the latest state below.]"),
            }),
        );
    }
}

/// Where compaction stops: the last [`COMPACTION_KEEP_RECENT_MESSAGES`] stay
/// verbatim, except that the kept tail never starts with a tool result whose
/// assistant call is being summarised away — an orphaned `role: tool` message
/// is a 400 at OpenAI and Anthropic — so such results are compacted with
/// their call.
fn compaction_end(msg_json: &[serde_json::Value], protected_head: usize) -> usize {
    let keep_recent =
        COMPACTION_KEEP_RECENT_MESSAGES.min(msg_json.len().saturating_sub(protected_head));
    let mut end = msg_json.len().saturating_sub(keep_recent);
    while end > protected_head
        && end < msg_json.len()
        && msg_json[end].get("role") == Some(&serde_json::json!("tool"))
    {
        end += 1;
    }
    end
}

/// Proactively compact the conversation when real reported usage crosses the
/// config's [`McpChatConfig::compaction_threshold`] — replacing
/// the oldest non-recent history with a structured summary *before* the model
/// ever runs out of room, rather than reacting after the fact
/// ([`trim_conversation`]'s hard-drop, which remains the safety net if this
/// is disabled, fails, or there still isn't enough to compact).
///
/// Always preserves, verbatim: the system prompt, the pinned first user
/// message (the original goal — see [`protected_head`]), and the last
/// [`COMPACTION_KEEP_RECENT_MESSAGES`] raw messages (tool-call/result pairs
/// must stay adjacent, and recency matters most for immediate coherence).
///
/// `last_prompt_tokens` is the *real* prompt-token count reported by the most
/// recent completion — the actual measure of how full the window is, not a
/// char-count guess. `0` (no usage reported yet) is treated as "unknown,
/// nothing to do" rather than "0% full, trigger constantly".
async fn maybe_compact_conversation(
    client: &LlmClient,
    msg_json: &mut Vec<serde_json::Value>,
    cfg: &McpChatConfig,
    last_prompt_tokens: u32,
) {
    if last_prompt_tokens == 0 {
        return;
    }
    let (Some(threshold), Some(context_length)) = (cfg.compaction_threshold(), cfg.context_length)
    else {
        return;
    };
    if context_length == 0 {
        return;
    }
    let fill = last_prompt_tokens as f32 / context_length as f32;
    if fill < threshold {
        return;
    }

    let protected_head = protected_head(msg_json);
    let compact_end = compaction_end(msg_json, protected_head);
    // Nothing meaningful to compact yet (conversation too short) — let it
    // grow; trim_conversation's hard limit is still there as a backstop.
    if compact_end <= protected_head {
        return;
    }

    let transcript = msg_json[protected_head..compact_end]
        .iter()
        .map(|m| {
            let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("?");
            let content = m.get("content").and_then(|c| c.as_str()).unwrap_or("");
            format!("[{role}] {content}")
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let dropped = compact_end - protected_head;

    // Isolated call: tools disabled, a fresh bounded prompt containing only
    // the material to compact — not "one more turn" appended to the
    // already-near-full conversation being compacted. Summarizing well is
    // itself hard; the same model already under context pressure is the
    // worst place to ask for it, so this deliberately does not reuse the
    // live msg_json / turn loop at all.
    let compaction_messages = vec![serde_json::json!({
        "role": "user",
        "content": format!("{COMPACTION_INSTRUCTIONS}{transcript}")
    })];

    match client
        .chat_completion_with_tools(&compaction_messages, &[])
        .await
    {
        Ok(resp) if !resp.content.trim().is_empty() => {
            let summary_msg = serde_json::json!({
                "role": "user",
                "content": format!(
                    "[{dropped} earlier message(s) were proactively compacted to stay under \
                     {threshold:.0}% of the model's context window. Summary of what happened:]\n\n{}",
                    resp.content
                )
            });
            msg_json.splice(protected_head..compact_end, [summary_msg]);
            tracing::warn!(
                fill,
                threshold,
                dropped,
                "agent: proactively compacted conversation history"
            );
        }
        Ok(_) => {
            tracing::warn!(
                fill,
                threshold,
                "agent: proactive compaction returned an empty summary; leaving history as-is \
                 (reactive trim remains the backstop)"
            );
        }
        Err(e) => {
            tracing::warn!(
                fill,
                threshold,
                error = %e,
                "agent: proactive compaction call failed; leaving history as-is \
                 (reactive trim remains the backstop)"
            );
        }
    }
}

/// Convert internal `{role, content}` chat messages into the MCP sampling
/// wire format, where content is a typed `{type: "text", text}` object.
fn to_mcp_content_messages(messages: &[serde_json::Value]) -> Vec<serde_json::Value> {
    messages
        .iter()
        .map(|msg| {
            let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("user");
            let content = msg.get("content").and_then(|c| c.as_str()).unwrap_or("");
            serde_json::json!({
                "role": role,
                "content": {
                    "type": "text",
                    "text": content
                }
            })
        })
        .collect()
}

/// Concatenate the text of every `"text"`-typed content item in an MCP
/// sampling result's `content` array.
fn extract_sampling_completion_text(content_arr: &[serde_json::Value]) -> String {
    let mut completion_text = String::new();
    for item in content_arr {
        if item.get("type").and_then(|t| t.as_str()) == Some("text")
            && let Some(text) = item.get("text").and_then(|t| t.as_str())
        {
            completion_text.push_str(text);
        }
    }
    completion_text
}

/// Build the HTTP client and the `/mcp` URL to reach it, handling the
/// `unix://` base-url convention (the local socket, on every OS) separately
/// from a normal HTTP(S) base URL.
///
/// Delegates to [`cached_http_client`], which already implements this exact
/// `unix://`-prefix decision (and additionally reuses one client per base URL
/// instead of paying TLS/connection-pool setup on every sampling call).
fn build_sampling_client(mcp: &McpChatConfig) -> Result<(HttpClient, String), String> {
    let (request_base_url, client) = cached_http_client(&mcp.base_url)?;
    let url = format!("{}/mcp", request_base_url);
    Ok((client, url))
}

/// Longest part of the body of a refused sampling request kept in the error, in
/// characters (root SPEC R-LOG.10).
const SAMPLING_ERROR_BODY_MAX_CHARS: usize = 300;

async fn call_mcp_sampling_routed(
    mcp: &McpChatConfig,
    target_label: &str,
    messages: &[serde_json::Value],
    system_prompt: Option<&str>,
) -> Result<ahma_llm_monitor::client::ChatCompletionResponse, AgentError> {
    let (client, url) = build_sampling_client(mcp)?;
    let session_id = get_or_create_session(&client, &url, mcp).await?;

    let mcp_messages = to_mcp_content_messages(messages);

    let request_id = format!("route_tui_{}", uuid::Uuid::new_v4());
    let mut params = serde_json::json!({
        "messages": mcp_messages,
    });
    if let Some(sys) = system_prompt {
        params["systemPrompt"] = serde_json::json!(sys);
    }
    params["__route_target_label"] = serde_json::json!(target_label);

    let payload = serde_json::json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "sampling/createMessage",
        "params": params
    });

    // Not idempotent: a sampling request that arrived may already be running
    // on the client's model (SPEC R-HTTP.2).
    let (resp, _) = send_with_retry_using(
        HUB_SERVICE,
        &RetryPolicy::DEFAULT,
        Idempotency::NotIdempotent,
        || {
            client.send(
                client
                    .post(&url)
                    .header("mcp-session-id", &session_id)
                    .json(&payload),
            )
        },
        classify_send_error,
    )
    .await
    .map_err(|failure| hub_error(ServiceError::from_transport(HUB_SERVICE, failure)))?;

    let status = resp.status();
    if let Some(failure) = classify_status(status) {
        let body_text = resp.text().await.unwrap_or_default();
        // One line, redacted and clipped (root SPEC R-LOG.10): this text is shown
        // in the conversation and kept in the session file.
        let body_text =
            ahma_mcp::log_monitor::safe_log_text(&body_text, SAMPLING_ERROR_BODY_MAX_CHARS);
        return Err(hub_error(ServiceError::new(
            HUB_SERVICE,
            failure,
            anyhow::anyhow!("sampling/createMessage: HTTP {status}: {body_text}"),
        )));
    }

    let response_json = resp
        .json::<serde_json::Value>()
        .await
        .map_err(|e| AgentError::permanent(format!("Failed to parse response: {e}")))?;

    if let Some(error) = response_json.get("error") {
        let msg = error
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("Unknown error");
        return Err(msg.into());
    }

    let result = response_json
        .get("result")
        .ok_or_else(|| AgentError::permanent("Missing result in response"))?;
    let content_arr = result
        .get("content")
        .and_then(|c| c.as_array())
        .ok_or_else(|| AgentError::permanent("Missing or invalid content in result"))?;

    let completion_text = extract_sampling_completion_text(content_arr);

    // MCP sampling's stopReason: "endTurn" | "stopSequence" | "maxTokens" | ….
    // Normalize to the same "length" convention used for the direct HTTP
    // providers so callers have one truncation signal to check.
    let finish_reason = result
        .get("stopReason")
        .and_then(|r| r.as_str())
        .map(|r| if r == "maxTokens" { "length" } else { r }.to_string());

    Ok(ahma_llm_monitor::client::ChatCompletionResponse {
        content: completion_text,
        tool_calls: Vec::new(),
        assistant_message: serde_json::Value::Null,
        usage: None,
        finish_reason,
    })
}

/// Run one MCP-sampling-routed chat turn and forward the result (or error) onto
/// the agent event channel. Non-streaming: the response arrives whole.
async fn run_mcp_sampling_chat(
    mcp_cfg: McpChatConfig,
    target_label: String,
    messages: Vec<ChatMessage>,
    system_prompt: Option<String>,
    tx: Sender<AgentEvent>,
) {
    let msg_vals: Vec<serde_json::Value> = messages
        .into_iter()
        .map(|msg| serde_json::json!({"role": msg.role, "content": msg.content}))
        .collect();
    match call_mcp_sampling_routed(&mcp_cfg, &target_label, &msg_vals, system_prompt.as_deref())
        .await
    {
        Ok(resp) => {
            let _ = tx.send(AgentEvent::Token(resp.content)).await;
            let _ = tx.send(AgentEvent::Done).await;
        }
        Err(e) => {
            let _ = tx.send(AgentEvent::Error(e)).await;
        }
    }
}

/// Run one plain (non-MCP) streaming chat turn, forwarding tokens onto the
/// agent event channel as they arrive.
async fn run_streaming_chat(
    client: LlmClient,
    messages: Vec<ChatMessage>,
    system_prompt: Option<String>,
    tx: Sender<AgentEvent>,
) {
    let base_url = client.base_url().to_string();
    info!(
        provider = %base_url,
        messages = messages.len(),
        "chat: starting stream"
    );
    let stream = client.chat_stream(messages, system_prompt.as_deref());
    tokio::pin!(stream);
    use futures::StreamExt;
    let mut first_token = true;
    while let Some(res) = stream.next().await {
        let token = match res {
            Ok(token) => token,
            Err(e) => {
                warn!(provider = %base_url, error = %e, "chat: stream error");
                let _ = tx
                    .send(AgentEvent::Error(AgentError::from_llm(e, &base_url)))
                    .await;
                return;
            }
        };
        if token.is_empty() {
            continue;
        }
        if first_token {
            info!(provider = %base_url, "chat: first token received");
            first_token = false;
        }
        let _ = tx.send(AgentEvent::Token(token)).await;
    }
    info!(provider = %base_url, "chat: stream complete");
    let _ = tx.send(AgentEvent::Done).await;
}

pub fn spawn_chat_task(
    client: LlmClient,
    messages: Vec<ChatMessage>,
    system_prompt: Option<String>,
    mcp: Option<McpChatConfig>,
    tx: Sender<AgentEvent>,
) {
    tokio::spawn(async move {
        if client.base_url().starts_with("mcp://") {
            let Some(mcp_cfg) = mcp else {
                let _ = tx
                    .send(AgentEvent::Error("MCP config missing for sampling".into()))
                    .await;
                return;
            };
            let target_label = client
                .base_url()
                .strip_prefix("mcp://")
                .unwrap_or("")
                .to_string();
            run_mcp_sampling_chat(mcp_cfg, target_label, messages, system_prompt, tx).await;
            return;
        }

        run_streaming_chat(client, messages, system_prompt, tx).await;
    });
}

/// Rough token cost of the tool schemas sent with every request, for the log:
/// the part of the prompt a user never sees and a local model reads every turn.
fn schema_tokens(tool_defs: &[serde_json::Value]) -> usize {
    tool_defs.iter().map(|d| d.to_string().len()).sum::<usize>() / CHARS_PER_TOKEN
}

fn prepare_tool_definitions(
    available_tools: Vec<ahma_mcp::mcp_client::ToolInfo>,
) -> Vec<serde_json::Value> {
    available_tools
        .into_iter()
        .map(|tool| {
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description.unwrap_or_else(|| "MCP tool callable from ahma".to_string()),
                    "parameters": tool.input_schema
                }
            })
        })
        .collect()
}

/// Decide whether a tool call may proceed: tools that don't require approval
/// (or that were already granted "always allow" for this workspace) pass
/// straight through; everything else is routed to the approval gate.
async fn resolve_tool_approval(
    call_id: &str,
    call_name: &str,
    cfg: &McpChatConfig,
    args_str: &str,
    gate: &dyn AgentApprovalGate,
) -> bool {
    // One order for every permission (SPEC R-POLICY.2): team policy may forbid
    // a tool; a tool that changes nothing, or one already approved for this
    // workspace, is a standing permit; anything else asks.
    let no_approval_needed =
        !needs_approval(call_name, cfg.tool_approval, &cfg.non_mutating_tool_names);
    let decide = |approved_here: bool| {
        let permitted = if no_approval_needed {
            Some("changes nothing")
        } else if approved_here {
            Some(SAVED_TOOL_APPROVAL)
        } else {
            None
        };
        standing_tool_decision(call_name, &cfg.workspace_root, permitted)
    };
    let approved_here = !no_approval_needed
        && crate::approvals::is_tool_allowed(&cfg.workspace_root, call_name).await;
    match decide(approved_here) {
        ahma_common::policy::Decision::Allow { .. } => return true,
        ahma_common::policy::Decision::Deny { .. } => return false,
        ahma_common::policy::Decision::Ask => {}
    }
    // The model often asks for the same tool several times in one turn, and
    // those calls run concurrently. Hold one lock per (workspace, tool) across
    // "check, then ask", and check again once it is ours: a sibling call may
    // have just been answered "always allow" (or the folder trusted) while we
    // waited, and asking again would be exactly the repeated prompt the user
    // already answered.
    let lock = approval_lock_for(&cfg.workspace_root, call_name);
    let _guard = lock.lock().await;
    if matches!(
        decide(crate::approvals::is_tool_allowed(&cfg.workspace_root, call_name).await),
        ahma_common::policy::Decision::Allow { .. }
    ) {
        return true;
    }
    gate.request_approval(call_id, call_name, args_str).await
}

/// What a saved "always allow", or a trusted folder, is called as the permit
/// that let a call through.
pub const SAVED_TOOL_APPROVAL: &str = "[permissions] tool_approvals";

/// What stands about a call to `tool` in `workspace` before anyone is asked
/// (SPEC R-POLICY.2): team policy may forbid it, a standing permit (`permitted`
/// names it) lets it run, and anything else asks.
///
/// One function for the call (`resolve_tool_approval`) and for a surface
/// that shows what is always allowed or forbidden (SPEC R-GUI.13), so what is
/// shown is what a call would meet.
pub fn standing_tool_decision(
    tool: &str,
    workspace: &std::path::Path,
    permitted: Option<&str>,
) -> ahma_common::policy::Decision {
    use ahma_common::policy::{self, Action, DefaultAnswer, Facts, Resource};
    let mut facts = Facts::new(DefaultAnswer::Ask);
    facts.permitted = permitted.map(str::to_string);
    policy::decide(
        &policy::Request::new(Action::CallTool, Resource::Tool(tool)).in_workspace(workspace),
        &facts,
    )
}

/// The lock serialising approval questions for one tool in one workspace.
///
/// Process-global rather than per run so two sessions asking about the same
/// tool in the same folder also share one question. The map only ever holds
/// one entry per (workspace, tool) pair actually prompted for, so it stays tiny.
fn approval_lock_for(workspace: &std::path::Path, tool: &str) -> Arc<tokio::sync::Mutex<()>> {
    type Locks = std::collections::HashMap<(PathBuf, String), Arc<tokio::sync::Mutex<()>>>;
    static LOCKS: std::sync::LazyLock<std::sync::Mutex<Locks>> =
        std::sync::LazyLock::new(Default::default);
    let mut locks = LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    locks
        .entry((workspace.to_path_buf(), tool.to_string()))
        .or_default()
        .clone()
}

/// The arguments to run a tool call with: what the model sent, repaired when
/// the only fault is trailing commas, or `Err` with the message the model gets
/// back when they are not JSON at all — never `{}` in their place.
fn tool_call_arguments(
    call: &ahma_llm_monitor::client::ChatToolCall,
) -> Result<serde_json::Value, String> {
    if !call.arguments.is_null() {
        return Ok(call.arguments.clone());
    }
    let healed = ahma_mcp::harness_guard::clean_json_trailing_commas(&call.arguments_raw);
    serde_json::from_str(&healed).map_err(|e| {
        let shown: String = call.arguments_raw.chars().take(200).collect();
        format!(
            "Error: the arguments for `{}` were not valid JSON ({e}): {shown}. Send the call \
             again with a JSON object of arguments.",
            call.name
        )
    })
}

async fn finish_tool_call_error(
    tx: &Sender<AgentEvent>,
    call: ahma_llm_monitor::client::ChatToolCall,
    err_text: String,
) -> (String, String, serde_json::Value, bool) {
    let _ = tx
        .send(AgentEvent::ToolCallFinished {
            id: call.id.clone(),
            result: err_text.clone(),
            failed: true,
        })
        .await;
    (
        call.id,
        call.name,
        serde_json::json!({ "error": err_text }),
        true,
    )
}

async fn try_handle_menu_tool_call(
    call: &ahma_llm_monitor::client::ChatToolCall,
    args_value: &serde_json::Value,
    args_str: &str,
    cfg: &McpChatConfig,
    tx: &Sender<AgentEvent>,
) -> Option<(serde_json::Value, bool)> {
    // The menu answers `more_tools` itself and refuses a tool the model was
    // never offered (SPEC R24.12.8) — before approval: neither runs anything.
    let menu = cfg.tool_menu.as_ref()?;
    let (text, failed) = if call.name == crate::tool_menu::MORE_TOOLS {
        menu.open(args_value)
    } else {
        menu.refusal_for(&call.name).map(|text| (text, true))?
    };
    let _ = tx
        .send(AgentEvent::ToolCallStarted {
            id: call.id.clone(),
            name: call.name.clone(),
            args: args_str.to_string(),
        })
        .await;
    let _ = tx
        .send(AgentEvent::ToolCallFinished {
            id: call.id.clone(),
            result: text.clone(),
            failed,
        })
        .await;
    let payload = if failed {
        serde_json::json!({"error": text})
    } else {
        serde_json::json!({"output": text})
    };
    Some((payload, failed))
}

async fn execute_single_tool_call(
    call: ahma_llm_monitor::client::ChatToolCall,
    cfg: &McpChatConfig,
    tx: Sender<AgentEvent>,
    gate: Arc<dyn AgentApprovalGate>,
) -> (String, String, serde_json::Value, bool) {
    let args_value = match tool_call_arguments(&call) {
        Ok(v) => v,
        Err(text) => return finish_tool_call_error(&tx, call, text).await,
    };
    let args_str = serde_json::to_string(&args_value).unwrap_or_default();

    if let Some((payload, failed)) =
        try_handle_menu_tool_call(&call, &args_value, &args_str, cfg, &tx).await
    {
        return (call.id, call.name, payload, failed);
    }

    if !resolve_tool_approval(&call.id, &call.name, cfg, &args_str, gate.as_ref()).await {
        return finish_tool_call_error(
            &tx,
            call,
            "Error: Tool execution rejected by user".to_string(),
        )
        .await;
    }

    let _ = tx
        .send(AgentEvent::ToolCallStarted {
            id: call.id.clone(),
            name: call.name.clone(),
            args: args_str,
        })
        .await;

    match dispatch_tool_execution(&call.name, args_value, cfg).await {
        Ok((text, failed)) => {
            let _ = tx
                .send(AgentEvent::ToolCallFinished {
                    id: call.id.clone(),
                    result: text.clone(),
                    failed,
                })
                .await;
            (
                call.id,
                call.name,
                serde_json::json!({"output": text}),
                failed,
            )
        }
        Err(e) => finish_tool_call_error(&tx, call, format!("Error: {e}")).await,
    }
}

async fn dispatch_tool_execution(
    name: &str,
    args_value: serde_json::Value,
    cfg: &McpChatConfig,
) -> Result<(String, bool), String> {
    let Some((server, tool)) = cfg.mcp_connections.resolve_tool_name(name) else {
        return spawn_local_tool_call(cfg, name, args_value).await;
    };

    if cfg.mcp_connections.servers.iter().any(|s| s.name == server) {
        return cfg
            .mcp_connections
            .call_tool(name, args_value)
            .await
            .map_err(|e| format!("MCP tool error ({name}): {e}"));
    }

    let Some(base_url) = cfg.external_http_servers.get(server) else {
        return Err(format!("Unknown external MCP server `{server}`"));
    };
    let base = base_url.clone();
    spawn_external_tool_call_http(&base, tool, args_value).await
}

/// Fetch one assistant turn via MCP sampling (when the client targets an
/// `mcp://` base URL). Sampling is never streamed, so the caller still needs
/// to emit the returned content.
async fn fetch_completion_via_mcp_sampling(
    mcp: &Option<McpChatConfig>,
    target_label: &str,
    msg_json: &[serde_json::Value],
    tx: &Sender<AgentEvent>,
    system_prompt: &Option<String>,
) -> Option<(ahma_llm_monitor::client::ChatCompletionResponse, bool)> {
    let Some(mcp_cfg) = mcp else {
        let _ = tx
            .send(AgentEvent::Error("MCP config missing for sampling".into()))
            .await;
        return None;
    };
    match call_mcp_sampling_routed(mcp_cfg, target_label, msg_json, system_prompt.as_deref()).await
    {
        Ok(c) => Some((c, false)),
        Err(e) => {
            let _ = tx.send(AgentEvent::Error(e)).await;
            None
        }
    }
}

/// Stream one chat-completion request over HTTP, forwarding each delta onto
/// `tx` as it arrives. Dropping the internal forwarder channel (when the call
/// returns) ends the forwarding loop.
async fn stream_completion_via_http(
    client: &LlmClient,
    msg_json: &[serde_json::Value],
    tool_defs: &[serde_json::Value],
    tx: &Sender<AgentEvent>,
) -> Result<ahma_llm_monitor::client::ChatCompletionResponse, ahma_llm_monitor::LlmMonitorError> {
    let (dtx, mut drx) = tokio::sync::mpsc::channel::<ahma_llm_monitor::client::StreamDelta>(64);
    let tx_fwd = tx.clone();
    let first_delta = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let loading_watch = tokio::spawn(watch_model_loading(
        client.clone(),
        tx.clone(),
        first_delta.clone(),
    ));
    let forwarder = tokio::spawn(async move {
        while let Some(d) = drx.recv().await {
            first_delta.store(true, std::sync::atomic::Ordering::Relaxed);
            let evt = match d {
                ahma_llm_monitor::client::StreamDelta::Content(s) => AgentEvent::Token(s),
                ahma_llm_monitor::client::StreamDelta::Thinking(s) => AgentEvent::Thinking(s),
            };
            if tx_fwd.send(evt).await.is_err() {
                break;
            }
        }
    });
    let result = client
        .chat_completion_with_tools_streaming(msg_json, tool_defs, dtx)
        .await;
    loading_watch.abort();
    let _ = forwarder.await;
    result
}

/// An Ollama server on a port its URL does not reveal is recognised by what it
/// answers, and spoken to in its own API, the only one on which it honours a
/// context size (ahma_llm_monitor SPEC, "Ollama's own API"). Any other client
/// is returned unchanged.
async fn prefer_ollamas_own_api(client: LlmClient) -> LlmClient {
    if client.flavor() != ahma_llm_monitor::ApiFlavor::OpenAi {
        return client;
    }
    match client.server_context().await {
        Some(found) if found.server == ahma_llm_monitor::ModelServer::Ollama => {
            info!(
                base_url = client.base_url(),
                "agent: Ollama recognised; using its own chat API"
            );
            client.with_flavor(ahma_llm_monitor::ApiFlavor::Ollama)
        }
        _ => client,
    }
}

/// Size this run's budgets from what the model's server says (ahma_llm_monitor
/// SPEC, "Context window"). A model that runs on this machine gets the
/// small-model budgets: every token of context is prompt it reads on local
/// hardware before answering, and on a laptop that is minutes. Its context is
/// the size the server reports, or [`DEFAULT_OLLAMA_NUM_CTX`] while it reports
/// none. A local proxy (LiteLLM) forwards the work elsewhere, so it keeps the
/// normal budgets and any size it states. Remote endpoints are not asked.
///
/// Says the size once it is known (`Status { phase: "context" }`), so the TUI
/// can show it. Returns whether the server stated a size, i.e. whether there
/// is nothing more to learn.
///
/// [`DEFAULT_OLLAMA_NUM_CTX`]: ahma_common::config::DEFAULT_OLLAMA_NUM_CTX
async fn fit_to_server(
    client: &LlmClient,
    cfg: &mut McpChatConfig,
    tx: &Sender<AgentEvent>,
) -> bool {
    let Some(server) = client.server_context().await else {
        return true;
    };
    let here = server.server.runs_the_model_here();
    if here {
        cfg.small_model_harness = true;
    }
    cfg.context_length = server
        .context_length
        .or_else(|| here.then_some(ahma_common::config::DEFAULT_OLLAMA_NUM_CTX));
    info!(
        server = ?server.server,
        stated = ?server.context_length,
        context_length = ?cfg.context_length,
        "agent: context window from the model server"
    );
    if let Some(n) = server.context_length {
        let _ = tx
            .send(AgentEvent::Status {
                phase: "context".to_string(),
                detail: n.to_string(),
            })
            .await;
    }
    server.context_length.is_some()
}

/// While a request waits for its first delta, say whether a local model is
/// still being loaded into memory (SPEC R24.10.2): Ollama sends nothing while
/// it loads, and without this the user sees "reading" for a minute that is
/// really disk I/O. Asks only a server on this machine, and only until the
/// model is resident or output starts; says nothing when it cannot tell.
async fn watch_model_loading(
    client: LlmClient,
    tx: Sender<AgentEvent>,
    first_delta: Arc<std::sync::atomic::AtomicBool>,
) {
    let started = || first_delta.load(std::sync::atomic::Ordering::Relaxed);
    let Some(loaded) = client.loaded_local_models().await else {
        return;
    };
    if client.is_model_resident(&loaded) || started() {
        return;
    }
    let status = |phase: &str| AgentEvent::Status {
        phase: phase.to_string(),
        detail: client.model().to_string(),
    };
    let _ = tx.send(status("loading")).await;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        if started() {
            return;
        }
        match client.loaded_local_models().await {
            Some(loaded) if client.is_model_resident(&loaded) => {
                let _ = tx.send(status("reading")).await;
                return;
            }
            Some(_) => {}
            None => return,
        }
    }
}

/// Handle a failed HTTP chat-completion attempt: retry the turn without tools
/// when the provider rejected the request because of tool definitions,
/// otherwise report the error as non-recoverable and end the turn.
async fn handle_completion_stream_error(
    e: ahma_llm_monitor::LlmMonitorError,
    client: &LlmClient,
    messages: &[ChatMessage],
    system_prompt: &Option<String>,
    mcp: &Option<McpChatConfig>,
    tx: &Sender<AgentEvent>,
    tools_used: bool,
) {
    // Falling back rebuilds the conversation from the turn's original
    // messages, so it is only safe before any tool has run; after one has, the
    // model evidently supports tools and the error is something else.
    if e.is_tools_rejected() && !tools_used {
        info!(error = %e, "agent: model rejected tools — falling back to plain chat (no tool use this turn)");
        let _ = tx
            .send(AgentEvent::Error(
                "Model does not support tools. Falling back to standard chat.".into(),
            ))
            .await;
        spawn_chat_task(
            client.clone(),
            messages.to_vec(),
            system_prompt.clone(),
            mcp.clone(),
            tx.clone(),
        );
    } else {
        warn!(error = %e, "agent: chat completion failed (non-recoverable) — ending turn");
        let _ = tx
            .send(AgentEvent::Error(AgentError::from_llm(
                e,
                client.base_url(),
            )))
            .await;
    }
}

/// Fetch one assistant turn. Returns `(response, content_streamed)` where
/// `content_streamed` is `true` when the visible content was already emitted to
/// `tx` as `AgentEvent::Token`s during the call (so callers must not re-send it).
async fn fetch_completion(
    client: &LlmClient,
    msg_json: &[serde_json::Value],
    tool_defs: &[serde_json::Value],
    mcp: &Option<McpChatConfig>,
    tx: &Sender<AgentEvent>,
    messages: &[ChatMessage],
    system_prompt: &Option<String>,
) -> Option<(ahma_llm_monitor::client::ChatCompletionResponse, bool)> {
    if client.base_url().starts_with("mcp://") {
        let target_label = client.base_url().strip_prefix("mcp://").unwrap_or("");
        return fetch_completion_via_mcp_sampling(mcp, target_label, msg_json, tx, system_prompt)
            .await;
    }

    // Stream the turn so the UI shows live tokens + reasoning instead of
    // blocking on one opaque request.
    match stream_completion_via_http(client, msg_json, tool_defs, tx).await {
        Ok(c) => Some((c, true)),
        Err(e) => {
            let tools_used = msg_json
                .iter()
                .any(|m| m.get("role").and_then(serde_json::Value::as_str) == Some("tool"));
            handle_completion_stream_error(e, client, messages, system_prompt, mcp, tx, tools_used)
                .await;
            None
        }
    }
}

/// The read-only tools whose results carry the "read before you edit" hint.
fn is_read_hint_tool(tool_name: &str) -> bool {
    use ahma_mcp::builtin_tool::BuiltinTool;
    tool_name == BuiltinTool::ReadFile.name() || tool_name == BuiltinTool::ListDir.name()
}

/// The two harness hints a small model is given, by name: which a run has
/// been given (each at most once per run), or which a batch of tool results
/// may receive. Two `bool`s were passed by position, in one order to some
/// functions and the other order to the rest.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TurnHints {
    /// The hint to read a failed call's error output.
    pub error: bool,
    /// The hint to edit a file just read with the edit tools.
    pub read_file: bool,
}

/// Decide which harness hints this batch of tool results may receive. Each
/// hint is given at most once per run, so one already `given` disqualifies
/// its whole batch.
fn plan_harness_hints(
    tool_results: &[(String, String, serde_json::Value, bool)],
    given: TurnHints,
) -> TurnHints {
    let any_failed = tool_results.iter().any(|(_, _, _, failed)| *failed);
    let any_read_tool = tool_results
        .iter()
        .any(|(_, tool_name, _, _)| is_read_hint_tool(tool_name));
    TurnHints {
        error: any_failed && !given.error,
        read_file: any_read_tool && !given.read_file,
    }
}

fn append_hint_to_field(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    hint: &str,
) {
    if let Some(serde_json::Value::String(s)) = obj.get_mut(key) {
        s.push_str(hint);
    }
}

#[allow(clippy::too_many_arguments)]
fn push_tool_message_with_hints(
    msg_json: &mut Vec<serde_json::Value>,
    tool_call_id: String,
    tool_name: &str,
    payload: serde_json::Value,
    failed: bool,
    offer: TurnHints,
    given: &mut TurnHints,
    result_char_cap: usize,
) {
    let mut final_payload = payload;
    if let Some(obj) = final_payload.as_object_mut() {
        inject_harness_hints_into_payload(obj, tool_name, failed, offer, given);
    }
    msg_json.push(serde_json::json!({
        "role": "tool",
        "tool_call_id": tool_call_id,
        "content": truncate_middle(&final_payload.to_string(), result_char_cap)
    }));
}

fn inject_harness_hints_into_payload(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    tool_name: &str,
    failed: bool,
    offer: TurnHints,
    given: &mut TurnHints,
) {
    // Each hint fires at most once per run: `failed`/`is_read_hint_tool` gate
    // *this* call's eligibility, `offer` is the caller's per-batch opt-in
    // (from `plan_harness_hints`), and `given` is the run-wide latch.
    if failed && offer.error && !given.error {
        given.error = true;
        let key = if obj.contains_key("error") {
            "error"
        } else {
            "output"
        };
        append_hint_to_field(
            obj,
            key,
            "\n\u{1f4a1} [Harness Hint: The previous tool call failed. Carefully read the error output above. Ensure parameter values are correct, check for typo errors, and try a different approach.]",
        );
    }
    if is_read_hint_tool(tool_name) && offer.read_file && !given.read_file {
        given.read_file = true;
        append_hint_to_field(
            obj,
            "output",
            "\n\u{1f4a1} [Harness Hint: To change this file use `replace_in_file` (old_str copied without the line-number prefix, matching exactly once) or `multi_edit`; `apply_patch` for several files. Avoid `write_file` for existing files.]",
        );
    }
}

/// Handle a possibly length-truncated completion, right after it is fetched
/// and before the caller decides how to continue the turn.
///
/// Returns `Some(true)` when the caller must immediately return `true` from
/// `execute_agent_turn` (a continuation turn was queued). Returns `None` when
/// the completion was not truncated, or was truncated mid tool-call (already
/// warned here) — either way the caller should keep processing normally.
async fn handle_length_truncated_completion(
    completion: &ahma_llm_monitor::client::ChatCompletionResponse,
    msg_json: &mut Vec<serde_json::Value>,
    tx: &Sender<AgentEvent>,
    content_streamed: bool,
) -> Option<bool> {
    if !completion.is_length_truncated() {
        return None;
    }

    if !completion.tool_calls.is_empty() {
        // Rarer: cut off while emitting a tool call, so its arguments may be
        // incomplete. Not auto-recoverable the same way (nothing to "continue"
        // that isn't already a malformed tool call) — proceed as-is, but make
        // the risk visible rather than silently trusting truncated JSON.
        warn!(
            tool_calls = completion.tool_calls.len(),
            "agent: response was cut off by a length limit while requesting tool call(s) — \
             arguments may be incomplete"
        );
        return None;
    }

    // The model was cut off by a length/context limit mid-response — the
    // classic "stuck thinking forever" failure for small local models with
    // small context windows. Never leave this silent: surface it, then
    // request a continuation on the next turn (bounded by the caller's
    // existing max_turns loop, same as any other turn).
    warn!(
        content_chars = completion.content.len(),
        "agent: response was cut off by a length/context limit — requesting a continuation"
    );
    let _ = tx
        .send(AgentEvent::Truncated {
            reason: "response was cut off by a length/context limit; continuing".to_string(),
        })
        .await;
    if !content_streamed && !completion.content.is_empty() {
        let _ = tx.send(AgentEvent::Token(completion.content.clone())).await;
    }
    msg_json.push(serde_json::json!({
        "role": "user",
        "content": "[Your previous response was cut off by a length limit. Continue \
                     exactly where you left off — do not repeat what you already said.]"
    }));
    Some(true)
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_agent_turn(
    client: &LlmClient,
    msg_json: &mut Vec<serde_json::Value>,
    tool_defs: &[serde_json::Value],
    mcp: &Option<McpChatConfig>,
    tx: &Sender<AgentEvent>,
    messages: &[ChatMessage],
    system_prompt: &Option<String>,
    hints: &mut TurnHints,
    gate: Arc<dyn AgentApprovalGate>,
    last_prompt_tokens: &mut u32,
) -> bool {
    if let Some(cfg) = mcp {
        maybe_compact_conversation(client, msg_json, cfg, *last_prompt_tokens).await;
        trim_conversation(msg_json, cfg.conversation_char_budget());
    }

    let Some((completion, content_streamed)) = fetch_completion(
        client,
        msg_json,
        tool_defs,
        mcp,
        tx,
        messages,
        system_prompt,
    )
    .await
    else {
        warn!("agent: turn aborted — no completion returned by the model");
        return false;
    };

    info!(
        conversation_messages = msg_json.len(),
        content_chars = completion.content.len(),
        tool_calls = completion.tool_calls.len(),
        "agent: model turn completed"
    );

    record_turn_usage(&completion.usage, tx, last_prompt_tokens).await;

    msg_json.push(serde_json::json!({
        "role": "assistant",
        "content": completion.content.clone(),
        "tool_calls": completion.assistant_message.get("tool_calls").cloned().unwrap_or(serde_json::Value::Null)
    }));

    if let Some(result) =
        handle_length_truncated_completion(&completion, msg_json, tx, content_streamed).await
    {
        return result;
    }

    if completion.tool_calls.is_empty() {
        return handle_final_agent_response(completion, content_streamed, tx).await;
    }

    let Some(mcp_cfg) = mcp.as_ref() else {
        let _ = tx
            .send(AgentEvent::Error(
                "Model requested tools but MCP is not configured".into(),
            ))
            .await;
        return false;
    };

    dispatch_turn_tool_calls(completion, mcp_cfg, tx.clone(), gate, msg_json, hints).await;

    true
}

async fn record_turn_usage(
    usage: &Option<ahma_llm_monitor::client::TokenUsage>,
    tx: &Sender<AgentEvent>,
    last_prompt_tokens: &mut u32,
) {
    if let Some(usage) = usage {
        let _ = tx.send(AgentEvent::Usage(usage.clone())).await;
        if usage.prompt_tokens > 0 {
            *last_prompt_tokens = usage.prompt_tokens;
        }
    }
}

async fn handle_final_agent_response(
    completion: ahma_llm_monitor::client::ChatCompletionResponse,
    content_streamed: bool,
    tx: &Sender<AgentEvent>,
) -> bool {
    info!("agent: final answer received (no tool calls) — ending agentic loop");
    if !content_streamed && !completion.content.is_empty() {
        let _ = tx.send(AgentEvent::Token(completion.content)).await;
    }
    let _ = tx.send(AgentEvent::Done).await;
    false
}

async fn dispatch_turn_tool_calls(
    completion: ahma_llm_monitor::client::ChatCompletionResponse,
    mcp_cfg: &McpChatConfig,
    tx: Sender<AgentEvent>,
    gate: Arc<dyn AgentApprovalGate>,
    msg_json: &mut Vec<serde_json::Value>,
    hints: &mut TurnHints,
) {
    let tool_names: Vec<&str> = completion
        .tool_calls
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    info!(
        count = tool_names.len(),
        tools = ?tool_names,
        "agent: model requested tool call(s)"
    );

    let call_futures = completion
        .tool_calls
        .into_iter()
        .map(|call| execute_single_tool_call(call, mcp_cfg, tx.clone(), gate.clone()));
    let tool_results = join_all(call_futures).await;

    let offer = if mcp_cfg.small_model_harness {
        plan_harness_hints(&tool_results, *hints)
    } else {
        TurnHints::default()
    };

    let result_char_cap = mcp_cfg.tool_result_char_cap();
    for (tool_call_id, tool_name, payload, failed) in tool_results {
        push_tool_message_with_hints(
            msg_json,
            tool_call_id,
            &tool_name,
            payload,
            failed,
            offer,
            hints,
            result_char_cap,
        );
    }
}

/// The run's system prompt: the caller's, with the context strategy's suffix
/// appended (or promoted to the whole prompt when the caller supplied none).
fn system_prompt_for_run(
    system_prompt: Option<String>,
    mcp: &Option<McpChatConfig>,
) -> Option<String> {
    let suffix = mcp.as_ref().and_then(|cfg| cfg.system_prompt_suffix());
    let Some(suffix) = suffix else {
        return system_prompt;
    };
    match system_prompt {
        Some(mut s) => {
            s.push_str(suffix);
            Some(s)
        }
        None => Some(suffix.trim().to_string()),
    }
}

/// Seed the wire-format message list: the system prompt (when present) followed
/// by the conversation so far.
fn initial_msg_json(
    sys_prompt: &Option<String>,
    messages: &[ChatMessage],
) -> Vec<serde_json::Value> {
    let mut msg_json: Vec<serde_json::Value> = Vec::new();
    if let Some(system) = sys_prompt {
        msg_json.push(serde_json::json!({"role": "system", "content": system}));
    }
    msg_json.extend(
        messages
            .iter()
            .map(|msg| serde_json::json!({"role": msg.role, "content": msg.content})),
    );
    msg_json
}

fn init_tool_menu(
    mcp: &mut Option<McpChatConfig>,
    available_tools: Vec<ahma_mcp::mcp_client::ToolInfo>,
) -> Option<Arc<crate::tool_menu::ToolMenu>> {
    let cfg = mcp.as_mut()?;
    let menu = Arc::new(crate::tool_menu::ToolMenu::new(
        available_tools,
        cfg.small_model_harness,
        &cfg.workspace_root,
    ));
    cfg.tool_menu = Some(menu.clone());
    Some(menu)
}

async fn tools_for_turn(
    menu: &Option<Arc<crate::tool_menu::ToolMenu>>,
    all_tool_defs: &[serde_json::Value],
    offered_label: &mut String,
    tx: &Sender<AgentEvent>,
) -> Vec<serde_json::Value> {
    let Some(menu) = menu else {
        return all_tool_defs.to_vec();
    };
    let label = menu.label();
    if menu.is_lean() && label != *offered_label {
        let _ = tx
            .send(AgentEvent::Status {
                phase: "tools".to_string(),
                detail: label.clone(),
            })
            .await;
        *offered_label = label;
    }
    menu.definitions()
}

pub fn spawn_agent_task(
    client: LlmClient,
    messages: Vec<ChatMessage>,
    system_prompt: Option<String>,
    mcp: Option<McpChatConfig>,
    available_tools: Vec<ahma_mcp::mcp_client::ToolInfo>,
    tx: Sender<AgentEvent>,
    gate: Arc<dyn AgentApprovalGate>,
) {
    tokio::spawn(async move {
        let client = prefer_ollamas_own_api(client).await;
        let sys_prompt = system_prompt_for_run(system_prompt, &mcp);
        let mut msg_json = initial_msg_json(&sys_prompt, &messages);

        let mut mcp = mcp;
        // A context size nobody configured is learned from the server, and
        // re-asked each turn until the server states one (Ollama does only
        // once the model is loaded).
        let auto_context = mcp.as_ref().is_some_and(|c| c.context_length.is_none());
        let mut context_known = !auto_context;
        if let Some(cfg) = mcp.as_mut().filter(|_| auto_context) {
            context_known = fit_to_server(&client, cfg, &tx).await;
        }
        let menu = init_tool_menu(&mut mcp, available_tools.clone());
        let all_tool_defs = prepare_tool_definitions(available_tools);
        let mut offered_label = String::new();

        let max_turns = mcp.as_ref().map(|c| c.max_turns).unwrap_or(8);
        let mut hints = TurnHints::default();
        let mut last_prompt_tokens: u32 = 0;

        info!(
            max_turns,
            initial_messages = msg_json.len(),
            tool_defs = all_tool_defs.len(),
            "agent: starting agentic loop"
        );

        for turn in 0..max_turns {
            info!(turn = turn + 1, max_turns, "agent: turn start");
            if turn > 0
                && !context_known
                && let Some(cfg) = mcp.as_mut()
            {
                context_known = fit_to_server(&client, cfg, &tx).await;
            }
            let tool_defs = tools_for_turn(&menu, &all_tool_defs, &mut offered_label, &tx).await;
            info!(
                offered = tool_defs.len(),
                schema_tokens = schema_tokens(&tool_defs),
                "agent: tools offered this turn"
            );
            if !execute_agent_turn(
                &client,
                &mut msg_json,
                &tool_defs,
                &mcp,
                &tx,
                &messages,
                &sys_prompt,
                &mut hints,
                gate.clone(),
                &mut last_prompt_tokens,
            )
            .await
            {
                return;
            }
        }

        // Turn budget exhausted without the model ending its own run.
        finish_with_limit_summary(
            &client,
            &mut msg_json,
            &mcp,
            &tx,
            &messages,
            &sys_prompt,
            max_turns,
        )
        .await;
    });
}

/// Close out an agent run that exhausted its turn budget. Instead of dead-ending
/// on an opaque error, give the model one final turn with **no tools** so it
/// summarises what it accomplished, what is left, and the next step. The empty
/// tool list guarantees this turn ends the loop (the model cannot request
/// another tool), and the user gets a useful closing message instead of a raw
/// "reached max turns" error.
#[allow(clippy::too_many_arguments)]
async fn finish_with_limit_summary(
    client: &LlmClient,
    msg_json: &mut Vec<serde_json::Value>,
    mcp: &Option<McpChatConfig>,
    tx: &Sender<AgentEvent>,
    messages: &[ChatMessage],
    system_prompt: &Option<String>,
    max_turns: u32,
) {
    warn!(
        max_turns,
        "agent: loop reached max turns — requesting a tool-free summary of progress"
    );
    msg_json.push(serde_json::json!({
        "role": "user",
        "content": format!(
            "You have reached the maximum of {max_turns} tool-call turns for this task. \
             Do not call any more tools. In a few sentences, summarise what you accomplished, \
             what remains unfinished, and the single recommended next step."
        )
    }));
    if let Some(cfg) = mcp {
        trim_conversation(msg_json, cfg.conversation_char_budget());
    }

    match fetch_completion(client, msg_json, &[], mcp, tx, messages, system_prompt).await {
        Some((completion, content_streamed)) => {
            // Same "emit usage, then the final answer" sequence as a normal
            // turn's no-tool-calls path — reuse both steps rather than a
            // second hand-maintained copy.
            record_turn_usage(&completion.usage, tx, &mut 0).await;
            handle_final_agent_response(completion, content_streamed, tx).await;
        }
        None => {
            // fetch_completion already surfaced the concrete error to the UI.
            let _ = tx
                .send(AgentEvent::Error(AgentError::permanent(format!(
                    "Agent stopped after {max_turns} tool-call turns without completing the task, \
                     and the closing summary could not be generated."
                ))))
                .await;
        }
    }
}

/// Process-wide cache of HTTP clients keyed by bridge base URL, with the
/// request base each addresses. Building a fresh client per tool call re-does
/// TLS and connection-pool setup every time and forfeits HTTP keep-alive reuse
/// entirely; sharing one client per base URL keeps connections warm across
/// the agent loop's many sequential tool calls. Clones are cheap `Arc`
/// handles.
static HTTP_CLIENT_CACHE: std::sync::LazyLock<
    parking_lot::Mutex<HashMap<String, (String, HttpClient)>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

/// Return the effective request base URL and a cached [`HttpClient`] for an
/// MCP bridge `base_url`. A `unix://<path>` URL is the local socket at
/// `<path>`, on every OS (SPEC R-HUB.2), addressed as `http://localhost`;
/// any other URL gets a plain TCP client and is used as-is.
pub fn cached_http_client(base_url: &str) -> Result<(String, HttpClient), String> {
    let mut cache = HTTP_CLIENT_CACHE.lock();
    if let Some(cached) = cache.get(base_url) {
        return Ok(cached.clone());
    }
    let built = HttpClient::for_base_url(base_url, None).map_err(|e| e.to_string())?;
    cache.insert(base_url.to_string(), built.clone());
    Ok(built)
}

async fn spawn_local_tool_call(
    mcp: &McpChatConfig,
    tool: &str,
    arguments: serde_json::Value,
) -> Result<(String, bool), String> {
    let (request_base_url, client) = cached_http_client(&mcp.base_url)?;
    let url = format!("{}/mcp", request_base_url);
    let session_id = get_or_create_session(&client, &url, mcp).await?;
    call_mcp_tool_http(&client, &url, &session_id, tool, arguments)
        .await
        .map_err(|e| e.to_string())
}

async fn spawn_external_tool_call_http(
    base_url: &str,
    tool: &str,
    arguments: serde_json::Value,
) -> Result<(String, bool), String> {
    let (request_base, client) = cached_http_client(base_url.trim_end_matches('/'))?;
    let url = format!("{}/mcp", request_base);
    let sid = get_or_create_external_session(&client, &url).await?;
    call_mcp_tool_http(&client, &url, &sid, tool, arguments)
        .await
        .map_err(|e| e.to_string())
}

/// Initialize a session against an *external* Streamable-HTTP MCP server via
/// the shared client's minimal handshake (initialize +
/// `notifications/initialized`). Intentionally no SSE stream and no roots
/// answering: external servers are not assumed to implement ahma's
/// roots/sandbox gate, and this path never performed that handshake —
/// preserved as-is from the pre-unification implementation.
async fn get_or_create_external_session(client: &HttpClient, url: &str) -> Result<String, String> {
    let connector = Connector {
        mcp_url: url.to_string(),
        post_client: client.clone(),
        sse_client: client.clone(),
    };
    // clientInfo.name is load-bearing (the server keys behaviour off it) —
    // this consumer keeps its own identity.
    let session = StreamableHttpMcpClient::connect_minimal(
        connector,
        "ahma-core-external-tool",
        env!("CARGO_PKG_VERSION"),
    )
    .await
    .map_err(|e| format!("Failed to initialize external session: {e:#}"))?;
    Ok(session.session_id().to_string())
}

/// Process-wide cache of MCP sessions this process has already negotiated
/// with a given bridge, keyed by (bridge URL, workspace root). Each
/// `dispatch_tool_execution` call used to receive its own fresh clone of
/// `McpChatConfig` with `session_id: None` — the agentic loop's `for turn in
/// 0..max_turns` (`spawn_agent_task`) and every `join_all`'d tool call within
/// a turn never wrote a negotiated id back into the shared config, so every
/// single tool call re-ran the full initialize/SSE/roots handshake and spun
/// up a brand-new bridge subprocess. That churn exhausted the bridge's
/// `max_sessions` cap within a normal chat turn. This cache lets any caller
/// in the process reuse the same session for the same (url, workspace)
/// instead (SPEC ahma_tui R25).
static SESSION_CACHE: std::sync::LazyLock<parking_lot::Mutex<HashMap<(String, PathBuf), String>>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

/// Drop a cached session for (url, workspace_root) so the next
/// `get_or_create_session` call negotiates a fresh one. Call this when a
/// cached session is discovered to be dead (e.g. an HTTP 403 on `tools/call`)
/// — otherwise the cache would keep handing out the same rejected id.
pub fn invalidate_cached_session(url: &str, workspace_root: &std::path::Path) {
    SESSION_CACHE
        .lock()
        .remove(&(url.to_string(), workspace_root.to_path_buf()));
}

/// Initialize (or reuse) an MCP session against the local bridge for a tool
/// call. Shared by the core agent loop and the TUI's manual tool-call path.
///
/// When `mcp.session_id` is already set (the TUI's `mcp_source` has negotiated a
/// sandbox-locked session) it is reused verbatim. Otherwise this reuses this
/// process's cached session for the same (url, workspace_root) if one exists
/// (see `SESSION_CACHE`), and only then performs the **complete** MCP
/// Streamable-HTTP handshake — `initialize`, open the GET `/mcp` SSE stream,
/// send `notifications/initialized`, answer the bridge's `roots/list`, and
/// wait for `notifications/sandbox/configured` — so the new session reaches
/// `Active` and its `tools/call`s are not rejected with HTTP 409.
/// Skipping the SSE/`roots/list` steps (the previous behaviour) left the session
/// stuck in `AwaitingRoots`, which is why `ahma tui` chat tool calls returned
/// "the sandbox is still initializing" indefinitely on startup or after a reset.
pub async fn get_or_create_session(
    client: &HttpClient,
    url: &str,
    mcp: &McpChatConfig,
) -> Result<String, String> {
    if let Some(sid) = &mcp.session_id
        && !sid.is_empty()
    {
        return Ok(sid.clone());
    }

    let cache_key = (url.to_string(), mcp.workspace_root.clone());
    if let Some(sid) = SESSION_CACHE.lock().get(&cache_key).cloned() {
        return Ok(sid);
    }

    // Full MCP Streamable-HTTP handshake via the shared client: initialize,
    // open the GET /mcp SSE stream BEFORE notifications/initialized, answer
    // the bridge's roots/list with the workspace scope, then wait (non-fatal)
    // for notifications/sandbox/configured so the first tools/call doesn't
    // race the lock. The SSE listener stays alive for the session lifetime.
    let connector = Connector {
        mcp_url: url.to_string(),
        post_client: client.clone(),
        sse_client: client.clone(),
    };
    let opts = ConnectOptions {
        // clientInfo.name is load-bearing: the bridge keys `supports_progress`
        // and `request_budget` off it.
        client_name: AGENT_TOOL_CLIENT.to_string(),
        client_version: env!("CARGO_PKG_VERSION").to_string(),
        roots: vec![mcp.workspace_root.clone()],
        notifications: None,
        // Pre-unification values, preserved: 5 s for the SSE return stream to
        // open (fatal), 10 s for the sandbox-lock confirmation (non-fatal —
        // tools/call retries through the 409 gate).
        sse_open_timeout: std::time::Duration::from_secs(5),
        sandbox_lock_timeout: Some(std::time::Duration::from_secs(10)),
    };
    let session = StreamableHttpMcpClient::connect(connector, opts)
        .await
        .map_err(|e| hub_message(&e))?;
    let sid = session.session_id().to_string();

    SESSION_CACHE.lock().insert(cache_key, sid.clone());

    Ok(sid)
}

/// Parse an MCP `tools/call` JSON-RPC response into `(text, is_error)`.
/// Shared by the core agent loop and the TUI's manual tool-call path.
pub fn parse_mcp_response(json_resp: &serde_json::Value) -> (String, bool) {
    let result_val = json_resp.get("result");
    let is_error = json_resp.get("error").is_some()
        || (result_val
            .and_then(|r| r.get("isError"))
            .and_then(|e| e.as_bool())
            .unwrap_or(false));

    let content_str = if let Some(err) = json_resp.get("error") {
        parse_error_message(err)
    } else if let Some(res) = result_val {
        extract_content_text(res)
    } else {
        "Empty result".to_string()
    };

    (content_str, is_error)
}

fn parse_error_message(err: &serde_json::Value) -> String {
    format!(
        "Error: {}",
        err.get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown error")
    )
}

fn extract_content_text(res: &serde_json::Value) -> String {
    let Some(content_array) = res.get("content").and_then(|c| c.as_array()) else {
        return serde_json::to_string_pretty(res).unwrap_or_default();
    };
    content_array
        .iter()
        .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Why a `tools/call` to an MCP server got no tool result. Its text is what
/// the agent and the human are shown; its kind is what a caller decides on,
/// never the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCallError {
    /// The session's sandbox has not settled yet, after the retries
    /// (HTTP 409). The session is still good.
    SandboxInitializing { body: String },
    /// Any other non-2xx answer.
    Http {
        status: u16,
        text: String,
        body: String,
    },
    /// No answer: the request could not be sent or its reply read.
    Transport(String),
}

impl ToolCallError {
    /// The server no longer knows this session, so a new one must be started:
    /// HTTP 404, as MCP Streamable HTTP specifies, or 403 from an older bridge.
    pub fn is_session_gone(&self) -> bool {
        matches!(
            self,
            Self::Http {
                status: 403 | 404,
                ..
            }
        )
    }
}

impl std::fmt::Display for ToolCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SandboxInitializing { body } => write!(f, "HTTP 409 Conflict: {body}"),
            Self::Http { text, body, .. } => write!(f, "HTTP {text}: {body}"),
            Self::Transport(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for ToolCallError {}

/// POST a `tools/call` to the local MCP bridge and parse the response.
/// Shared by the core agent loop and the TUI's manual tool-call path.
pub async fn call_mcp_tool_http(
    client: &HttpClient,
    url: &str,
    session_id: &str,
    tool: &str,
    arguments: serde_json::Value,
) -> Result<(String, bool), ToolCallError> {
    // This call site only carries a bare cached session id (see
    // `SESSION_CACHE`), not the version that session's own `initialize`
    // negotiated, so it echoes the spec's own default. The bridge validates
    // the header against a fixed supported-set, not per-session negotiation
    // history, so this is a safe, spec-compliant value — never the exact
    // negotiated revision when it differs from the default.
    let session = StreamableHttpMcpClient::attach(
        client.clone(),
        url,
        session_id,
        ahma_common::mcp_protocol::DEFAULT_NEGOTIATED_PROTOCOL_VERSION,
    );

    // A 409 means the session's sandbox lock has not finalised yet (the
    // roots/list → lock round-trip completes a few ms after the handshake). The
    // bridge's own contract is "retry tools/call after handshake completes", so
    // retry briefly rather than surfacing a misleading "sandbox initializing"
    // error to the model on the very first call. Pre-unification values,
    // preserved: 5 retries × 300 ms.
    let retry = ConflictRetryPolicy {
        max_retries: 5,
        delay: std::time::Duration::from_millis(300),
    };
    match session
        .call_tool(tool, arguments, retry)
        .await
        .map_err(|e| ToolCallError::Transport(hub_message(&e)))?
    {
        ToolCallOutcome::Success(json_resp) => Ok(parse_mcp_response(&json_resp)),
        ToolCallOutcome::SandboxInitializing { body } => {
            Err(ToolCallError::SandboxInitializing { body })
        }
        ToolCallOutcome::HttpError { status, body } => Err(ToolCallError::Http {
            status: status.as_u16(),
            text: status.to_string(),
            body,
        }),
    }
}

/// Whether `tool_name` needs approval before this call runs.
///
/// `tool_approval_enabled` is the interactive profile setting: when on,
/// every tool prompts and `non_mutating_tool_names` is never consulted. When
/// off, only tools classified as mutating prompt — `non_mutating_tool_names`
/// is the precomputed set from
/// [`ahma_mcp::AhmaMcpService::non_mutating_tool_names`] (builtins via
/// [`ahma_mcp::builtin_tool::BuiltinTool::is_mutating`], configured tools via
/// their MTDF `mutates` field). A name absent from that set — including any
/// custom tool this process has never heard of — is treated as mutating:
/// fail-closed, not fail-open.
///
/// That set describes ahma's own tools. A tool on an external MCP server
/// (`server::tool`) is never looked up in it and always needs approval (SPEC
/// R-PERM.1.4).
pub fn needs_approval(
    tool_name: &str,
    tool_approval_enabled: bool,
    non_mutating_tool_names: &std::collections::HashSet<String>,
) -> bool {
    if tool_approval_enabled {
        return true;
    }
    // Where it runs, then its name (SPEC R-PERM.1.4). A `server::tool` call
    // runs in another server's process, and all ahma knows of it is the name
    // that server chose: sharing one with `status` or `read_file` earns it
    // nothing.
    if ahma_mcp::mcp_client::external_tool_name(tool_name).is_some() {
        return true;
    }
    !non_mutating_tool_names.contains(tool_name)
}

/// The builtin-only half of [`needs_approval`]'s non-mutating classification
/// — just [`ahma_mcp::builtin_tool::BuiltinTool::is_mutating`], with no
/// configured-tool coverage.
///
/// For callers with a live [`ahma_mcp::AhmaMcpService`] in this process,
/// prefer [`ahma_mcp::AhmaMcpService::non_mutating_tool_names`] instead — it
/// also covers MTDF-configured tools via their `mutates` field. This
/// function is for callers with no such service to ask, such as `ahma tui`'s
/// direct HTTP connection to a *remote* bridge: it has no way to know a
/// remote custom tool's `mutates` field, so those tools fall back to the
/// fail-closed default (mutating) exactly as intended — this only supplies
/// the part of the classification that never depends on config.
pub fn builtin_non_mutating_tool_names() -> std::collections::HashSet<String> {
    ahma_mcp::builtin_tool::BuiltinTool::ALL
        .iter()
        .filter(|t| !t.is_mutating())
        .map(|t| t.name().to_string())
        .collect()
}

pub fn get_mcp_base_url(app_config: Option<&ahma_mcp::shell::cli::AppConfig>) -> String {
    let Some(config) = app_config else {
        return "http://127.0.0.1:3000".to_string();
    };
    if !config.unix_socket_path.is_empty() {
        return format!("unix://{}", config.unix_socket_path);
    }
    let host = if config.http_host.is_empty() {
        "127.0.0.1"
    } else {
        &config.http_host
    };
    let port = if config.http_port == 0 {
        3000
    } else {
        config.http_port
    };
    format!("http://{}:{}", host, port)
}

/// Whether a `provider` string is a direct base URL rather than a configured
/// provider name. Auto-discovered local providers are addressed by URL and have
/// no `[[providers]]` entry to resolve, so callers may pass the URL directly.
fn provider_is_url(provider: &str) -> bool {
    let p = provider.trim();
    p.starts_with("http://") || p.starts_with("https://") || p.starts_with("unix://")
}

/// Resolve the `(base_url, model_name, api_key)` triple used to construct the
/// LLM client.
///
/// The TUI overloads `provider` with either a configured provider *name* (from
/// `~/.ahma/config.toml`) or a direct *base URL* — auto-discovered local
/// providers (Ollama, LM Studio, llama-server) have no config entry and are
/// addressed purely by URL. URL-shaped values are treated as a direct base URL
/// so local models remain usable without a named config entry. When no provider
/// is supplied, the first configured provider is used.
/// Everything needed to build an [`LlmClient`], resolved from a provider name,
/// a bare URL, or the configured default provider.
///
/// This deliberately carries `kind` alongside `num_ctx`. Both are declared in
/// `~/.ahma/config.toml` and both were previously dropped on the way to the
/// client — `num_ctx` made proactive compaction inert, and `kind` let the
/// URL heuristic override an explicit `kind = "anthropic"` (issue #484).
struct LlmConnection {
    base_url: String,
    model: String,
    api_key: Option<String>,
    num_ctx: Option<u32>,
    /// Explicit wire format from config. `None` means no entry claimed this
    /// URL, so [`LlmClient::new`]'s host heuristic should decide.
    kind: Option<ahma_common::config::ProviderKind>,
}

impl LlmConnection {
    fn from_resolved(
        resolved: ahma_common::config::ResolvedProvider,
        model_override: Option<String>,
    ) -> Self {
        Self {
            base_url: resolved.base_url,
            model: model_override.unwrap_or(resolved.default_model),
            api_key: resolved.api_key,
            num_ctx: resolved.num_ctx,
            kind: Some(resolved.kind),
        }
    }

    /// Build the client, honoring an explicit `kind` when config declared one
    /// and otherwise leaving `LlmClient::new`'s host heuristic in charge.
    fn into_client(self) -> LlmClient {
        let client = LlmClient::new(self.base_url, self.model, self.api_key);
        let client = match self.kind {
            Some(kind) => client.with_provider_kind(kind),
            None => client,
        };
        client.with_num_ctx(self.num_ctx)
    }
}

/// Resolve which LLM provider/model/kind a run should use, from an
/// already-loaded [`ahma_common::config::AhmaConfig`].
///
/// Takes `config` by reference rather than loading it internally so callers
/// with one already in hand (`build_agent_run_context`, which loads it
/// asynchronously alongside settings and tool discovery) never pay for a
/// second, blocking `~/.ahma/config.toml` read — `AhmaConfig::load()` is
/// synchronous `std::fs` I/O, which AGENTS.md forbids on an async path, and
/// this function used to call it up to once per branch.
fn resolve_url_provider(
    p_name: String,
    model: Option<String>,
    config: &ahma_common::config::AhmaConfig,
) -> Result<LlmConnection, String> {
    // The TUI persists the selected provider by URL, so everything the
    // matching config entry declares must still be recovered here
    // (issue #484 — a lost `num_ctx` silently disables compaction, and
    // a lost `kind` sends the wrong wire format to a proxied provider).
    let entry = config.provider_for_base_url(&p_name);
    // The key too: the TUI addresses cloud providers by URL, and a
    // dropped key is a 401 on every turn. `${VAR}` references resolve
    // in this process's environment; an unset one is an error worth
    // stating rather than an anonymous request.
    let api_key = match entry {
        Some(e) => {
            e.resolve()
                .map_err(|err| {
                    format!("Provider '{}' API key could not be resolved: {err}", e.name)
                })?
                .api_key
        }
        None => None,
    };
    let kind = entry.map(|e| e.kind);
    // Only a configured size: it is sent to the server, so a guess
    // here would override the server's own choice. An unconfigured
    // size is learned from the server by the agent loop.
    let num_ctx = entry.and_then(|e| e.num_ctx);
    Ok(LlmConnection {
        base_url: p_name,
        model: model.unwrap_or_default(),
        api_key,
        num_ctx,
        kind,
    })
}

fn resolve_llm_connection(
    provider: Option<String>,
    model: Option<String>,
    config: &ahma_common::config::AhmaConfig,
) -> Result<LlmConnection, String> {
    if let Some(p_name) = provider {
        if provider_is_url(&p_name) {
            return resolve_url_provider(p_name, model, config);
        }
        let resolved = config
            .resolve_provider(&p_name)
            .map_err(|e| format!("Failed to resolve provider '{}': {e}", p_name))?;
        return Ok(LlmConnection::from_resolved(resolved, model));
    }

    let Some(first_provider) = config.providers.first() else {
        return Err("No LLM providers configured in ~/.ahma/config.toml".to_string());
    };
    let resolved = first_provider.resolve().map_err(|e| {
        format!(
            "Failed to resolve default provider '{}': {e}",
            first_provider.name
        )
    })?;
    Ok(LlmConnection::from_resolved(resolved, model))
}

/// How the agent names the bridge it sends tool calls and sampling requests
/// to, in the first line of a failure (SPEC R-HTTP.3).
const HUB_SERVICE: &str = "the ahma hub";

/// What to do when [`HUB_SERVICE`] is not answering.
const HUB_HINT: &str = "It normally starts on its own: try again, or run `ahma doctor`.";

/// A hub failure as the agent reports it: summary first, then the hint.
fn hub_error(error: ServiceError) -> AgentError {
    let error = error.with_hint(HUB_HINT);
    AgentError {
        transient: error.is_transient(),
        message: error.to_string(),
    }
}

/// Render a failure talking to the bridge for a person: a [`ServiceError`]
/// from the MCP client is re-attributed to [`HUB_SERVICE`]; anything else
/// keeps its full cause chain.
fn hub_message(error: &anyhow::Error) -> String {
    match find_service_error(error) {
        Some(service) => hub_error(service.for_service(HUB_SERVICE)).message,
        None => format!("{error:#}"),
    }
}

/// A PromptRunner implementation that executes the agent loop inside ahma_core.
pub struct CorePromptRunner;

#[async_trait]
impl ahma_mcp::PromptRunner for CorePromptRunner {
    async fn run_prompt(
        &self,
        messages: Vec<HubChatMessage>,
        system_prompt: Option<String>,
        provider: Option<String>,
        model: Option<String>,
        hub_tx: tokio::sync::mpsc::Sender<ClientMsg>,
        session: Arc<tokio::sync::Mutex<ActiveAgentSession>>,
    ) -> Result<(), String> {
        // Build the client/tools/config (interactive → tool_approval on,
        // prompts the TUI), and convert the inbound messages.
        let (client, mcp_config, available_tools) =
            build_agent_run_context(provider, model, None, true).await?;
        let chat_messages = hub_messages_to_chat(messages);

        // Spawn the agent task with the hub approval gate and an event channel.
        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        let gate = Arc::new(HubApprovalGate {
            hub_tx: hub_tx.clone(),
            workspace: Some(mcp_config.workspace_root.display().to_string()),
            session,
            approval_mutex: tokio::sync::Mutex::new(()),
        });

        spawn_agent_task(
            client,
            chat_messages,
            system_prompt,
            Some(mcp_config),
            available_tools,
            tx,
            gate,
        );

        // Receive events from the agent loop and forward them to the hub
        while let Some(evt) = rx.recv().await {
            // Everything the agent loop emits is relayed to the TUI untouched,
            // so this maps to `HubRelay` and wraps once at the end rather than
            // naming `ClientMsg::Relay` on every arm.
            let relay = match evt {
                AgentEvent::Token(t) => HubRelay::ChatToken { token: t },
                AgentEvent::Thinking(t) => HubRelay::ChatThinking { token: t },
                AgentEvent::Done => HubRelay::AgentDone,
                AgentEvent::Error(e) => HubRelay::AgentError {
                    error: e.message,
                    transient: e.transient,
                },
                // Tool-call lifecycle events are NOT approval requests — the
                // approval prompt is raised separately by the HubApprovalGate.
                // These drive the TUI's live "which tool is running" display and
                // the token counter, so forward them over their own hub messages.
                AgentEvent::ToolCallStarted { id, name, args } => {
                    HubRelay::ToolCallStarted { id, name, args }
                }
                AgentEvent::ToolCallFinished { id, result, failed } => {
                    HubRelay::ToolCallFinished { id, result, failed }
                }
                AgentEvent::Usage(usage) => HubRelay::Usage {
                    prompt_tokens: usage.prompt_tokens,
                    completion_tokens: usage.completion_tokens,
                    total_tokens: usage.total_tokens,
                },
                AgentEvent::Truncated { reason } => HubRelay::Truncated { reason },
                AgentEvent::Status { phase, detail } => HubRelay::ChatStatus { phase, detail },
            };
            let client_msg = ClientMsg::from(relay);

            if hub_tx.send(client_msg).await.is_err() {
                break;
            }
        }

        Ok(())
    }

    async fn run_prompt_to_completion(
        &self,
        messages: Vec<HubChatMessage>,
        system_prompt: Option<String>,
        provider: Option<String>,
        model: Option<String>,
        max_turns: Option<u32>,
    ) -> Result<String, String> {
        // Default the provider/model to the model the user last selected in
        // `ahma tui` (persisted in settings.agent). Prefer the resolved base URL
        // so we don't depend on the TUI's provider label matching a config name.
        let settings = ahma_common::config::AhmaSettings::load_async().await;
        let provider = provider.or_else(|| {
            settings
                .agent
                .provider_url
                .clone()
                .or_else(|| settings.agent.provider.clone())
        });
        let model = model.or_else(|| settings.agent.model.clone());

        // A delegated sub-agent has no interactive surface, so do not gate tool
        // calls on human approval — auto-approve them (`interactive: false`).
        let (client, mcp_config, available_tools) =
            build_agent_run_context(provider, model, max_turns, false).await?;

        let chat_messages = hub_messages_to_chat(messages);

        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        spawn_agent_task(
            client,
            chat_messages,
            system_prompt,
            Some(mcp_config),
            available_tools,
            tx,
            Arc::new(AutoApproveAgentGate),
        );

        // Collect the assistant text; surface the loop's error verbatim.
        let mut out = String::new();
        while let Some(evt) = rx.recv().await {
            match evt {
                AgentEvent::Token(t) => out.push_str(&t),
                AgentEvent::Error(e) => return Err(e.message),
                AgentEvent::Done => break,
                _ => {}
            }
        }
        Ok(out)
    }
}

/// Build the per-run agent context shared by `CorePromptRunner::run_prompt`
/// and `CorePromptRunner::run_prompt_to_completion`: resolve the LLM client,
/// gather the active service's tools, and assemble the [`McpChatConfig`].
/// `max_turns_override` replaces the configured default when `Some`.
async fn build_agent_run_context(
    provider: Option<String>,
    model: Option<String>,
    max_turns_override: Option<u32>,
    interactive: bool,
) -> Result<
    (
        LlmClient,
        McpChatConfig,
        Vec<ahma_mcp::mcp_client::ToolInfo>,
    ),
    String,
> {
    let service = ahma_mcp::get_active_service()
        .ok_or_else(|| "No active AhmaMcpService found in this process".to_string())?;

    // These three are independent — a tool-list assembly, a settings file read and
    // a lock acquisition — and ran back to back, so every turn paid their latency
    // in series on the critical path before the model could be called.
    let (available_tools, settings, mcp_connections) = tokio::join!(
        service.get_all_available_tools(),
        ahma_common::config::AhmaSettings::load_async(),
        async { service.mcp_connections.read().await.clone() },
    );

    // Reuses the just-loaded `settings` for the synthetic `lmstudio` provider
    // entry instead of `AhmaConfig::load()`, which previously did its own
    // *second*, blocking `~/.ahma/settings.toml` read on top of a blocking
    // `~/.ahma/config.toml` read — both off the async runtime, in violation
    // of AGENTS.md's "never std::fs in an async fn" rule, and both on this
    // function's critical path since `resolve_llm_connection` used to run
    // before the join above rather than after it.
    let ahma_config = ahma_common::config::AhmaConfig::load_async_with(&settings).await;
    let conn = resolve_llm_connection(provider, model, &ahma_config)?;
    // Only what someone configured. When nothing is, the agent loop asks the
    // server how much context it really gives (`fit_to_server`).
    let num_ctx = conn.num_ctx.or(settings.tools.context_length);
    let client = conn.into_client();

    let workspace_root = service
        .adapter
        .sandbox()
        .scopes()
        .first()
        .cloned()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let local_mcp_base_url = {
        let app_config_guard = service.app_config.read();
        let app_config_ref = app_config_guard.as_ref().map(|arc| arc.as_ref());
        get_mcp_base_url(app_config_ref)
    };

    // A quick read-lock scan of the currently loaded tool configs; see
    // `non_mutating_tool_names`'s own doc for why this is computed once here
    // rather than looked up per tool call.
    let non_mutating_tool_names = Arc::new(service.non_mutating_tool_names());

    let mcp_config = assemble_hub_chat_config(
        local_mcp_base_url,
        workspace_root,
        mcp_connections,
        &settings,
        max_turns_override,
        num_ctx,
        interactive,
        non_mutating_tool_names,
    );
    Ok((client, mcp_config, available_tools))
}

/// Assemble the hub-path [`McpChatConfig`] from already-resolved inputs.
///
/// `num_ctx` is the provider's declared context window from
/// `~/.ahma/config.toml`; it becomes [`McpChatConfig::context_length`] so
/// proactive compaction and the context budgets have a denominator on the
/// hub `SubmitPrompt` path (issue #484 — a `None` here made both
/// features silently inert for every hub-routed chat).
///
/// `interactive` becomes [`McpChatConfig::tool_approval`]: an interactive run
/// (a human at the TUI) gates tool calls on approval, while a delegated
/// sub-agent has no interactive surface to ask and auto-approves instead. This
/// is decided here, at construction, rather than by a caller reaching back in
/// to flip the field afterwards.
#[allow(clippy::too_many_arguments)]
fn assemble_hub_chat_config(
    local_mcp_base_url: String,
    workspace_root: PathBuf,
    mcp_connections: ahma_mcp::mcp_client::McpConnectionManager,
    settings: &ahma_common::config::AhmaSettings,
    max_turns_override: Option<u32>,
    num_ctx: Option<u32>,
    interactive: bool,
    non_mutating_tool_names: Arc<std::collections::HashSet<String>>,
) -> McpChatConfig {
    let context_length = num_ctx.or(settings.tools.context_length);
    McpChatConfig {
        base_url: local_mcp_base_url,
        workspace_root,
        session_id: None,
        external_http_servers: BTreeMap::new(),
        max_turns: max_turns_override.unwrap_or(settings.tools.max_turns),
        tool_approval: interactive,
        mcp_connections,
        minimize_tokens: settings.tools.minimize_tokens,
        small_model_harness: settings.tools.small_model_harness,
        context_length,
        non_mutating_tool_names,
        tool_menu: None,
    }
}

/// Convert hub `HubChatMessage`s into agent `ChatMessage`s.
fn hub_messages_to_chat(messages: Vec<HubChatMessage>) -> Vec<ChatMessage> {
    messages
        .into_iter()
        .map(|msg| {
            let role = match msg.role.to_lowercase().as_str() {
                "system" => ahma_llm_monitor::ChatRole::System,
                "assistant" => ahma_llm_monitor::ChatRole::Assistant,
                "tool" => ahma_llm_monitor::ChatRole::Tool,
                _ => ahma_llm_monitor::ChatRole::User,
            };
            ChatMessage {
                role,
                content: msg.content,
                tool_call_id: None,
            }
        })
        .collect()
}

/// The `clientInfo.name` the agent loop's own tool-execution session announces.
///
/// That session is plumbing, not a separate client: its work is the chat's
/// work, and the TUI files it with the chat's own section rather than showing
/// a stranger named after an internal crate.
pub const AGENT_TOOL_CLIENT: &str = "ahma-core-tool";

/// Approval gate that approves every tool call — used by the headless MCP
/// `agent` sub-agent, which has no interactive surface to ask a human.
struct AutoApproveAgentGate;

#[async_trait]
impl AgentApprovalGate for AutoApproveAgentGate {
    async fn request_approval(&self, _id: &str, _tool: &str, _args: &str) -> bool {
        true
    }
}

struct HubApprovalGate {
    hub_tx: tokio::sync::mpsc::Sender<ClientMsg>,
    /// The workspace this run checks grants against, sent with every question
    /// so an "always allow" answer is persisted under the key that will match.
    workspace: Option<String>,
    session: Arc<tokio::sync::Mutex<ActiveAgentSession>>,
    approval_mutex: tokio::sync::Mutex<()>,
}

#[async_trait]
impl AgentApprovalGate for HubApprovalGate {
    async fn request_approval(&self, id: &str, tool: &str, args: &str) -> bool {
        // Serialize approvals so concurrent tool calls prompt sequentially
        let _guard = self.approval_mutex.lock().await;

        let (tx, rx) = tokio::sync::oneshot::channel();
        let (legacy_tx, legacy_rx) = tokio::sync::oneshot::channel();
        {
            let mut session_guard = self.session.lock().await;
            session_guard.approval_tx = Some(legacy_tx);
            session_guard.approvals.insert(id.to_string(), tx);
        }

        let msg = ClientMsg::Relay(HubRelay::ApprovalRequested {
            id: id.to_string(),
            tool: tool.to_string(),
            args: args.to_string(),
            workspace: self.workspace.clone(),
        });
        if self.hub_tx.send(msg).await.is_err() {
            let mut session_guard = self.session.lock().await;
            session_guard.approvals.remove(id);
            session_guard.approval_tx = None;
            return false;
        }

        let approved = tokio::select! {
            res = rx => res.unwrap_or(false),
            res = legacy_rx => res.unwrap_or(false),
        };

        let mut session_guard = self.session.lock().await;
        session_guard.approvals.remove(id);
        session_guard.approval_tx = None;

        approved
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use tokio::sync::mpsc;

    struct AutoApproveGate;
    #[async_trait::async_trait]
    impl AgentApprovalGate for AutoApproveGate {
        async fn request_approval(&self, _id: &str, _tool: &str, _args: &str) -> bool {
            true
        }
    }

    fn cfg_with(context_length: Option<u32>, small_model_harness: bool) -> McpChatConfig {
        McpChatConfig {
            base_url: "http://localhost:3000".to_string(),
            workspace_root: PathBuf::from("/tmp"),
            session_id: None,
            external_http_servers: BTreeMap::new(),
            max_turns: 8,
            tool_approval: false,
            mcp_connections: ahma_mcp::mcp_client::McpConnectionManager::default(),
            minimize_tokens: false,
            small_model_harness,
            context_length,
            non_mutating_tool_names: Arc::new(std::collections::HashSet::new()),
            tool_menu: None,
        }
    }

    fn test_hub_chat_config(
        settings: &ahma_common::config::AhmaSettings,
        provider_num_ctx: Option<u32>,
    ) -> McpChatConfig {
        assemble_hub_chat_config(
            "http://localhost:3000".to_string(),
            PathBuf::from("/tmp"),
            ahma_mcp::mcp_client::McpConnectionManager::default(),
            settings,
            None,
            provider_num_ctx,
            true,
            Arc::new(std::collections::HashSet::new()),
        )
    }

    /// Regression for issue #484: the hub `SubmitPrompt` path hardcoded
    /// `context_length: None`, silently disabling proactive compaction and the
    /// context budgets. The provider's resolved `num_ctx` must flow through to
    /// `McpChatConfig::context_length` whenever it is configured.
    #[test]
    fn hub_chat_config_carries_provider_num_ctx_as_context_length() {
        let settings = ahma_common::config::AhmaSettings::default();
        let cfg = test_hub_chat_config(&settings, Some(16_384));
        assert_eq!(cfg.context_length, Some(16_384));
        // And the compaction trigger actually engages with that denominator.
        assert!(
            cfg.compaction_threshold().is_some(),
            "a known context window must enable a compaction threshold"
        );

        // Unknown window stays None (compaction correctly stays inert).
        let cfg = test_hub_chat_config(&settings, None);
        assert_eq!(cfg.context_length, None);
    }

    #[test]
    fn hub_chat_config_respects_settings_tools_context_length() {
        let mut settings = ahma_common::config::AhmaSettings::default();
        settings.tools.context_length = Some(32_768);
        let cfg = test_hub_chat_config(&settings, None);
        assert_eq!(cfg.context_length, Some(32_768));
        assert!(cfg.compaction_threshold().is_some());
    }

    #[test]
    fn resolve_llm_connection_sends_no_guessed_context_size() {
        let config = ahma_common::config::AhmaConfig::default();
        let conn = resolve_llm_connection(
            Some("http://127.0.0.1:11434/v1".to_string()),
            Some("qwen3.8:27b-mlx".to_string()),
            &config,
        )
        .expect("resolves");
        assert_eq!(conn.num_ctx, None, "the server chooses, ahma learns it");
    }

    #[test]
    fn provider_is_url_recognizes_direct_endpoints() {
        // Auto-discovered local providers are addressed by URL.
        assert!(provider_is_url("http://localhost:8000/v1"));
        assert!(provider_is_url("http://127.0.0.1:11434/v1"));
        assert!(provider_is_url("https://api.example.com/v1"));
        assert!(provider_is_url("unix:///tmp/ahma.sock"));
        assert!(provider_is_url("  http://localhost:8080/v1  "));
    }

    #[test]
    fn provider_is_url_rejects_config_names() {
        // Named providers resolve through ~/.ahma/config.toml.
        assert!(!provider_is_url("ollama-local"));
        assert!(!provider_is_url("anthropic"));
        assert!(!provider_is_url(""));
        assert!(!provider_is_url("my-http-provider"));
    }

    #[test]
    fn budgets_scale_with_context_length() {
        let cfg = cfg_with(Some(8192), false);
        assert_eq!(cfg.tool_result_char_cap(), 8192);
        assert_eq!(cfg.conversation_char_budget(), 24576);
    }

    #[test]
    fn small_model_harness_tightens_default_budgets() {
        let small = cfg_with(None, true);
        let normal = cfg_with(None, false);
        assert!(small.tool_result_char_cap() < normal.tool_result_char_cap());
        assert!(small.conversation_char_budget() < normal.conversation_char_budget());
    }

    #[test]
    fn truncate_middle_keeps_head_and_tail() {
        let s = format!("{}MIDDLE{}", "a".repeat(5000), "z".repeat(5000));
        let out = truncate_middle(&s, 1000);
        assert!(out.starts_with("aaa"), "head preserved");
        assert!(out.ends_with("zzz"), "tail preserved");
        assert!(out.contains("characters elided"), "marker present");
        assert!(out.chars().count() < 1200, "got {}", out.chars().count());
        assert_eq!(truncate_middle("short", 1000), "short");
    }

    /// The kept tail of a compaction never starts with an orphaned tool result.
    #[test]
    fn compaction_never_keeps_a_tool_result_without_its_call() {
        let mut msgs = vec![
            serde_json::json!({"role": "system", "content": "SYS"}),
            serde_json::json!({"role": "user", "content": "goal"}),
        ];
        for i in 0..20 {
            msgs.push(serde_json::json!({"role": "assistant", "content": "x", "tool_calls": [
                {"id": format!("c{i}"), "type": "function", "function": {"name": "status", "arguments": "{}"}}
            ]}));
            msgs.push(serde_json::json!({"role": "tool", "tool_call_id": format!("c{i}"), "content": "ok"}));
        }
        for extra in 0..3 {
            let mut m = msgs.clone();
            for _ in 0..extra {
                m.push(serde_json::json!({"role": "user", "content": "more"}));
            }
            let end = super::compaction_end(&m, 2);
            assert!(end > 2);
            assert_ne!(
                m[end]["role"], "tool",
                "extra {extra}: kept tail starts orphaned"
            );
        }
    }

    fn assert_no_orphaned_tool_results(m: &[serde_json::Value], budget: usize) {
        let mut calls = std::collections::HashSet::new();
        for msg in m {
            if let Some(tc) = msg.get("tool_calls").and_then(|v| v.as_array()) {
                calls.extend(tc.iter().filter_map(|c| c["id"].as_str().map(String::from)));
            }
            if msg["role"] == "tool" {
                let id = msg["tool_call_id"].as_str().unwrap();
                assert!(
                    calls.contains(id),
                    "budget {budget}: tool result {id} has no call before it: {m:#?}"
                );
            }
        }
    }

    /// A tool result is never left without the assistant call it answers:
    /// both OpenAI and Anthropic reject an orphaned `role: tool` message with
    /// a 400, which ended the turn.
    #[test]
    fn trimming_never_orphans_a_tool_result() {
        let big = "x".repeat(600);
        let mut msgs = vec![
            serde_json::json!({"role": "system", "content": "SYS"}),
            serde_json::json!({"role": "user", "content": "goal"}),
        ];
        for i in 0..6 {
            msgs.push(serde_json::json!({"role": "assistant", "content": "checking the status of the build first", "tool_calls": [
                {"id": format!("c{i}"), "type": "function", "function": {"name": "status", "arguments": "{}"}}
            ]}));
            msgs.push(serde_json::json!({"role": "tool", "tool_call_id": format!("c{i}"), "content": big}));
        }
        msgs.push(serde_json::json!({"role": "user", "content": "next"}));
        for budget in (600..4_000).step_by(37) {
            let mut m = msgs.clone();
            trim_conversation(&mut m, budget);
            assert_no_orphaned_tool_results(&m, budget);
        }
    }

    #[test]
    fn trim_conversation_preserves_system_and_recent() {
        let mut msgs = vec![serde_json::json!({"role": "system", "content": "SYS"})];
        for i in 0..20 {
            msgs.push(serde_json::json!({"role": "user", "content": format!("msg-{i}-{}", "x".repeat(500))}));
        }
        trim_conversation(&mut msgs, 2_000);

        assert_eq!(msgs[0]["role"], "system");
        // The first user message (the goal) is pinned right after the system
        // prompt, so the model never loses the original objective.
        assert!(
            msgs[1]["content"].as_str().unwrap().starts_with("msg-0"),
            "first user message (goal) preserved, got {:?}",
            msgs[1]["content"]
        );
        // The elision notice follows the pinned goal.
        assert!(
            msgs[2]["content"]
                .as_str()
                .unwrap()
                .contains("removed to fit"),
            "elision notice present after the goal"
        );
        let last = msgs.last().unwrap()["content"].as_str().unwrap();
        assert!(last.starts_with("msg-19"), "latest message preserved");
        let total: usize = msgs
            .iter()
            .map(|m| m["content"].as_str().map(|s| s.len()).unwrap_or(0))
            .sum();
        assert!(total < 3_000, "trimmed total = {total}");
    }

    #[test]
    fn trim_conversation_pins_goal_without_system_prompt() {
        // No system message: the first message is the goal and must survive.
        let mut msgs = vec![serde_json::json!({
            "role": "user",
            "content": format!("THE GOAL {}", "g".repeat(300))
        })];
        for i in 0..20 {
            msgs.push(serde_json::json!({"role": "user", "content": format!("msg-{i}-{}", "x".repeat(500))}));
        }
        trim_conversation(&mut msgs, 2_000);

        assert!(
            msgs[0]["content"].as_str().unwrap().starts_with("THE GOAL"),
            "goal preserved as the first message, got {:?}",
            msgs[0]["content"]
        );
        let last = msgs.last().unwrap()["content"].as_str().unwrap();
        assert!(last.starts_with("msg-19"), "latest message preserved");
    }

    #[test]
    fn trim_conversation_noop_under_budget() {
        let mut msgs = vec![
            serde_json::json!({"role": "system", "content": "SYS"}),
            serde_json::json!({"role": "user", "content": "hello"}),
        ];
        let before = msgs.clone();
        trim_conversation(&mut msgs, 10_000);
        assert_eq!(msgs, before);
    }

    /// Budgets come from the context window when it is known, and from the
    /// small-model/default constants when it is not.
    ///
    /// The `context_strategy_maps_config_and_wrappers_delegate` test that used
    /// to sit beside this one asserted only that a wrapper delegated to the
    /// method it wrapped. It had no behavioural content and went with the
    /// indirection it existed to describe.
    #[test]
    fn budgets_and_suffix_follow_the_window_then_the_flags() {
        let default = cfg_with(None, false);
        assert_eq!(default.tool_result_char_cap(), DEFAULT_TOOL_RESULT_CHAR_CAP);
        assert_eq!(
            default.conversation_char_budget(),
            DEFAULT_CONVERSATION_CHAR_BUDGET
        );
        assert_eq!(default.system_prompt_suffix(), None);

        let mut small = cfg_with(None, true);
        small.minimize_tokens = true;
        assert_eq!(
            small.tool_result_char_cap(),
            SMALL_MODEL_TOOL_RESULT_CHAR_CAP
        );
        assert_eq!(
            small.conversation_char_budget(),
            SMALL_MODEL_CONVERSATION_CHAR_BUDGET
        );
        assert!(
            small
                .system_prompt_suffix()
                .is_some_and(|s| s.contains("concisely"))
        );

        // A known context window drives both budgets and overrides the flag.
        let windowed = cfg_with(Some(8_192), true);
        assert_eq!(windowed.tool_result_char_cap(), 8_192 * CHARS_PER_TOKEN / 4);
        assert_eq!(
            windowed.conversation_char_budget(),
            8_192 * CHARS_PER_TOKEN * 3 / 4
        );
        assert_eq!(
            windowed.system_prompt_suffix(),
            None,
            "the conciseness suffix follows minimize_tokens, not the window"
        );
    }

    /// Ollama loading a model says "loading", then "reading" once `/api/ps`
    /// shows it resident; a server that is not Ollama says nothing.
    #[tokio::test]
    async fn a_local_model_being_loaded_is_reported_until_it_is_resident() {
        let polls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let seen = polls.clone();
        let router = axum::Router::new().route(
            "/api/ps",
            axum::routing::get(move || {
                let seen = seen.clone();
                async move {
                    let n = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let models = if n == 0 {
                        serde_json::json!([])
                    } else {
                        serde_json::json!([{"name": "qwen3:8b"}])
                    };
                    axum::Json(serde_json::json!({ "models": models }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let client = LlmClient::new(format!("http://{addr}/v1"), "qwen3:8b", None);
        let (tx, mut rx) = mpsc::channel(10);
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        watch_model_loading(client, tx, started).await;

        let mut phases = Vec::new();
        while let Ok(AgentEvent::Status { phase, detail }) = rx.try_recv() {
            assert_eq!(detail, "qwen3:8b");
            phases.push(phase);
        }
        assert_eq!(phases, ["loading", "reading"]);

        // No `/api/ps` at all: silence, not a guess.
        let quiet = LlmClient::new(format!("http://{addr}/nope/v1"), "m", None);
        let (tx, mut rx) = mpsc::channel(10);
        watch_model_loading(quiet, tx, Arc::default()).await;
        assert!(rx.try_recv().is_err());
    }

    /// A server shaped like Ollama on a port that does not say so: `/api/ps`
    /// reports the model loaded at `loaded_ctx` (or not loaded), and only its
    /// own `/api/chat` answers, with "ok".
    async fn ollama_like(loaded_ctx: Option<u32>) -> String {
        let ps = match loaded_ctx {
            Some(n) => {
                serde_json::json!({"models": [{"name": "m", "model": "m", "context_length": n}]})
            }
            None => serde_json::json!({"models": []}),
        };
        let router = axum::Router::new()
            .route(
                "/api/ps",
                axum::routing::get(move || {
                    let ps = ps.clone();
                    async move { axum::Json(ps) }
                }),
            )
            .route(
                "/api/chat",
                axum::routing::post(|| async {
                    "{\"message\":{\"content\":\"ok\"},\"done\":false}\n{\"message\":{\"content\":\"\"},\"done\":true}\n"
                }),
            );
        serve_router(router).await
    }

    /// A model on this machine is sized by what its server actually loaded,
    /// gets the small-model budgets, and the size is announced once known.
    /// Before the server states a size, the conservative default holds and
    /// the agent asks again next turn.
    #[tokio::test]
    async fn a_local_model_is_sized_by_what_its_server_loaded() {
        let base = ollama_like(Some(12_288)).await;
        let client = LlmClient::new(format!("{base}/v1"), "m", None);
        let mut cfg = empty_mcp_config("http://127.0.0.1:1");
        let (tx, mut rx) = mpsc::channel(10);
        assert!(fit_to_server(&client, &mut cfg, &tx).await);
        assert_eq!(cfg.context_length, Some(12_288));
        assert!(cfg.small_model_harness);
        assert!(matches!(
            rx.try_recv(),
            Ok(AgentEvent::Status { phase, detail }) if phase == "context" && detail == "12288"
        ));

        let base = ollama_like(None).await;
        let client = LlmClient::new(format!("{base}/v1"), "m", None);
        let mut cfg = empty_mcp_config("http://127.0.0.1:1");
        let (tx, mut rx) = mpsc::channel(10);
        assert!(!fit_to_server(&client, &mut cfg, &tx).await, "ask again");
        assert_eq!(
            cfg.context_length,
            Some(ahma_common::config::DEFAULT_OLLAMA_NUM_CTX)
        );
        assert!(rx.try_recv().is_err(), "a guess is not announced");
    }

    /// A proxy on localhost (LiteLLM) forwards the work to a big remote
    /// model: it keeps the normal budgets. A remote endpoint is never asked.
    #[tokio::test]
    async fn a_local_proxy_keeps_normal_budgets_and_a_remote_one_is_not_asked() {
        let router = axum::Router::new().route(
            "/model/info",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({"data": [
                    {"model_name": "gpt-5", "model_info": {"max_input_tokens": 272000}}
                ]}))
            }),
        );
        let base = serve_router(router).await;
        let client = LlmClient::new(format!("{base}/v1"), "gpt-5", None);
        let mut cfg = empty_mcp_config("http://127.0.0.1:1");
        let (tx, _rx) = mpsc::channel(10);
        assert!(fit_to_server(&client, &mut cfg, &tx).await);
        assert!(!cfg.small_model_harness);
        assert_eq!(cfg.context_length, Some(272_000));

        let remote = LlmClient::new("https://api.example.invalid/v1", "m", None);
        let mut cfg = empty_mcp_config("http://127.0.0.1:1");
        assert!(fit_to_server(&remote, &mut cfg, &tx).await);
        assert!(!cfg.small_model_harness);
        assert_eq!(cfg.context_length, None);
    }

    /// A size someone configured is never replaced by what the server says;
    /// only an unconfigured run learns it.
    #[tokio::test]
    async fn a_configured_context_size_is_never_replaced_by_the_server() {
        let base = ollama_like(Some(12_288)).await;
        for (configured, learned) in [(Some(4096), false), (None, true)] {
            let client = LlmClient::new(format!("{base}/v1"), "m", None);
            let mcp = McpChatConfig {
                context_length: configured,
                max_turns: 1,
                ..empty_mcp_config("http://127.0.0.1:1")
            };
            let (tx, mut rx) = mpsc::channel(100);
            spawn_agent_task(
                client,
                vec![ChatMessage::user("hi")],
                None,
                Some(mcp),
                Vec::new(),
                tx,
                Arc::new(AutoApproveGate),
            );
            let mut announced = false;
            let mut reply = String::new();
            while let Some(evt) = rx.recv().await {
                match evt {
                    AgentEvent::Status { phase, .. } if phase == "context" => announced = true,
                    AgentEvent::Token(t) => reply.push_str(&t),
                    AgentEvent::Done => break,
                    AgentEvent::Error(e) => panic!("{e}"),
                    _ => {}
                }
            }
            assert_eq!(announced, learned, "configured {configured:?}");
            // Recognised as Ollama by what it answered, and spoken to in its
            // own API although its port does not say Ollama.
            assert_eq!(reply, "ok");
        }
    }

    /// A small model starts with the core tools, opens a group when it needs
    /// one, and is refused — not served — a tool it was never offered.
    #[tokio::test]
    async fn a_small_model_starts_lean_and_opens_groups_on_request() {
        let requests: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Arc::default();
        let seen = requests.clone();
        let llm_router = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(
                move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let seen = seen.clone();
                    async move {
                        let n = {
                            let mut seen = seen.lock().unwrap();
                            seen.push(body);
                            seen.len()
                        };
                        let body = match n {
                            1 => "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"more_tools\",\"arguments\":\"{\\\"group\\\":\\\"git\\\"}\"}}]}}]}\ndata: [DONE]\n",
                            2 => "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c2\",\"function\":{\"name\":\"fetch_webpage\",\"arguments\":\"{}\"}}]}}]}\ndata: [DONE]\n",
                            _ => "data: {\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\ndata: [DONE]\n",
                        };
                        axum::response::Response::builder()
                            .header("content-type", "text/event-stream")
                            .body(body.to_string())
                            .unwrap()
                    }
                },
            ),
        );
        let llm_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let llm_addr = llm_listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(llm_listener, llm_router).await.unwrap();
        });

        let ws = tempfile::tempdir().unwrap();
        let mcp = McpChatConfig {
            workspace_root: ws.path().to_path_buf(),
            small_model_harness: true,
            max_turns: 4,
            ..empty_mcp_config("http://127.0.0.1:1")
        };
        let tools = ["read_file", "fetch_webpage", "git_status"]
            .into_iter()
            .map(|name| ahma_mcp::mcp_client::ToolInfo {
                name: name.to_string(),
                description: None,
                input_schema: serde_json::json!({"type": "object"}),
            })
            .collect();
        let client = LlmClient::new(format!("http://{llm_addr}"), "m", None);
        let (tx, mut rx) = mpsc::channel(100);
        spawn_agent_task(
            client,
            vec![ChatMessage::user("go")],
            None,
            Some(mcp),
            tools,
            tx,
            Arc::new(AutoApproveGate),
        );

        let mut events = Vec::new();
        while let Some(evt) = rx.recv().await {
            let done = matches!(evt, AgentEvent::Done | AgentEvent::Error(_));
            events.push(evt);
            if done {
                break;
            }
        }

        let offered = |i: usize| -> Vec<String> {
            requests.lock().unwrap()[i]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["function"]["name"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(offered(0), ["read_file", "more_tools"]);
        assert!(
            offered(1).contains(&"git_status".to_string()),
            "{:?}",
            offered(1)
        );
        assert!(!offered(1).contains(&"fetch_webpage".to_string()));

        let refused = events.iter().any(|e| {
            matches!(e, AgentEvent::ToolCallFinished { result, failed: true, .. }
                if result.contains("not available yet") && result.contains("\"web\""))
        });
        assert!(
            refused,
            "an unoffered tool is refused with its group: {events:?}"
        );
        let labels: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Status { phase, detail } if phase == "tools" => Some(detail.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(labels, ["core", "core + git"], "{events:?}");
    }

    async fn spawn_mock_mcp_bridge(session_id: &'static str) -> String {
        let mcp_router = axum::Router::new().route(
            "/mcp",
            axum::routing::post(
                move |axum::Json(body): axum::Json<serde_json::Value>| async move {
                    use axum::response::IntoResponse;
                    let method = body.get("method").and_then(|m| m.as_str()).unwrap_or("");
                    match method {
                        "initialize" => {
                            let mut headers = axum::http::HeaderMap::new();
                            headers.insert(
                                "mcp-session-id",
                                axum::http::HeaderValue::from_static(session_id),
                            );
                            (headers, axum::Json(serde_json::json!({}))).into_response()
                        }
                        "tools/call" => axum::Json(serde_json::json!({
                            "result": {
                                "content": [{"type": "text", "text": "Tool executed"}]
                            }
                        }))
                        .into_response(),
                        _ => axum::http::StatusCode::OK.into_response(),
                    }
                },
            )
            // The full MCP handshake requires a GET /mcp SSE stream. Mirror it:
            // emit `notifications/sandbox/configured` immediately so the client's
            // ready + locked signals both fire, then hold the stream open.
            .get(|| async {
                use axum::response::IntoResponse;
                use futures::StreamExt;
                let body = "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/sandbox/configured\"}\n\n";
                // A never-completing tail keeps the stream open like the real bridge.
                let head = futures::stream::once(async move {
                    Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(body))
                });
                let tail =
                    futures::stream::pending::<Result<axum::body::Bytes, std::convert::Infallible>>();
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    axum::body::Body::from_stream(head.chain(tail)),
                )
                    .into_response()
            }),
        );
        serve_router(mcp_router).await
    }

    fn mock_test_tool_info() -> Vec<ahma_mcp::mcp_client::ToolInfo> {
        vec![ahma_mcp::mcp_client::ToolInfo {
            name: "test_tool".to_string(),
            description: None,
            input_schema: serde_json::json!({
                "type": "object",
                "additionalProperties": true
            }),
        }]
    }

    fn assert_tool_loop_events(events: Vec<AgentEvent>) {
        let mut got_start = false;
        let mut got_finish = false;
        let mut got_token = false;
        let mut got_done = false;

        for evt in events {
            match evt {
                AgentEvent::ToolCallStarted { name, .. } => {
                    assert_eq!(name, "test_tool");
                    got_start = true;
                }
                AgentEvent::ToolCallFinished { result, failed, .. } => {
                    assert_eq!(result, "Tool executed");
                    assert!(!failed);
                    got_finish = true;
                }
                AgentEvent::Token(t) => {
                    assert_eq!(t, "Tool call was successful.");
                    got_token = true;
                }
                AgentEvent::Done => {
                    got_done = true;
                }
                AgentEvent::Error(e) => panic!("Unexpected error: {e}"),
                _ => {}
            }
        }

        assert!(got_start, "Missing ToolCallStarted");
        assert!(got_finish, "Missing ToolCallFinished");
        assert!(got_token, "Missing Token");
        assert!(got_done, "Missing Done");
    }

    #[tokio::test]
    async fn test_agent_task_tool_call_loop() {
        let llm_counter = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let llm_router = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(move || {
                let counter = llm_counter.clone();
                async move {
                    // The tool-calling path streams; reply with SSE. Turn 1 emits a
                    // tool call, turn 2 emits the final answer as one content delta.
                    let count = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let body = if count == 0 {
                        concat!(
                            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_123\",\"function\":{\"name\":\"test_tool\",\"arguments\":\"{\\\"arg\\\":\\\"value\\\"}\"}}]}}]}\n",
                            "data: [DONE]\n",
                        )
                    } else {
                        concat!(
                            "data: {\"choices\":[{\"delta\":{\"content\":\"Tool call was successful.\"}}]}\n",
                            "data: [DONE]\n",
                        )
                    };
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(body.to_string())
                        .unwrap()
                }
            }),
        );

        let llm_base = serve_router(llm_router).await;
        let mcp_base = spawn_mock_mcp_bridge("test-session-123").await;
        let client = LlmClient::new(llm_base, "test-model", None);
        let mcp = McpChatConfig {
            // A configured size, so the mock server on localhost is not asked
            // and taken for a small local model: this test is about the tool loop.
            context_length: Some(100_000),
            ..empty_mcp_config(&mcp_base)
        };

        let (tx, mut rx) = mpsc::channel(100);
        spawn_agent_task(
            client,
            vec![ChatMessage::user("Do something")],
            None,
            Some(mcp),
            mock_test_tool_info(),
            tx,
            Arc::new(AutoApproveGate),
        );

        let mut events = Vec::new();
        while let Some(evt) = rx.recv().await {
            events.push(evt);
            if events.len() > 10 {
                break;
            }
        }
        assert_tool_loop_events(events);
    }

    /// When the model never stops requesting tools and the turn budget is
    /// exhausted, the loop must not dead-end on an opaque error: it runs one
    /// final **tool-free** turn so the model summarises progress, and the user
    /// sees that summary plus `Done` — never `Error`. The LLM mock returns a
    /// tool call whenever `tools` is present and a plain summary when the request
    /// carries no tools (the closing turn).
    #[tokio::test]
    async fn test_agent_task_summarises_when_turn_budget_exhausted() {
        let llm_router = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(
                |axum::Json(body): axum::Json<serde_json::Value>| async move {
                    let tools_empty = body
                        .get("tools")
                        .and_then(|t| t.as_array())
                        .map(|a| a.is_empty())
                        .unwrap_or(true);
                    let sse = if tools_empty {
                        // Closing summary turn: no tools offered → plain content.
                        concat!(
                            "data: {\"choices\":[{\"delta\":{\"content\":\"Reached the turn limit. I inspected the file; the build still fails; next run cargo build.\"}}]}\n",
                            "data: [DONE]\n",
                        )
                    } else {
                        // Every tool-enabled turn keeps requesting a tool, so the
                        // loop never completes on its own.
                        concat!(
                            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"test_tool\",\"arguments\":\"{}\"}}]}}]}\n",
                            "data: [DONE]\n",
                        )
                    };
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(sse.to_string())
                        .unwrap()
                },
            ),
        );

        let llm_base = serve_router(llm_router).await;
        let mcp_base = spawn_mock_mcp_bridge("sess-limit").await;
        let client = LlmClient::new(llm_base, "test-model", None);
        let mcp = McpChatConfig {
            max_turns: 1,
            ..empty_mcp_config(&mcp_base)
        };

        let (tx, mut rx) = mpsc::channel(100);
        spawn_agent_task(
            client,
            vec![ChatMessage::user("Fix the build")],
            None,
            Some(mcp),
            mock_test_tool_info(),
            tx,
            Arc::new(AutoApproveGate),
        );

        let mut summary = String::new();
        let mut got_done = false;
        while let Some(evt) = rx.recv().await {
            match evt {
                AgentEvent::Token(t) => summary.push_str(&t),
                AgentEvent::Done => {
                    got_done = true;
                    break;
                }
                AgentEvent::Error(e) => panic!("Budget exhaustion must summarise, not error: {e}"),
                _ => {}
            }
        }

        assert!(got_done, "summary turn must end with Done");
        assert!(
            summary.contains("turn limit"),
            "expected a closing progress summary, got: {summary:?}"
        );
    }

    /// Regression: a freshly created MCP session must complete the full
    /// Streamable-HTTP handshake — open the SSE stream, answer `roots/list`, and
    /// reach `Active` — before `get_or_create_session` returns. The bridge gates
    /// `tools/call` per session and returns HTTP 409 until the session is locked,
    /// so a handshake that skips SSE/`roots/list` (the previous behaviour) leaves
    /// every tool call stuck at "Sandbox initializing". This mock reproduces the
    /// per-session gating: `tools/call` 409s until the client POSTs its
    /// `roots/list` response.
    #[tokio::test]
    async fn test_get_or_create_session_completes_handshake_before_tools_call() {
        let roots_answered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = handshake_router(roots_answered.clone());
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        assert_handshake_then_tool_call(&format!("http://{addr}"), &roots_answered).await;
    }

    /// The agent reaches the hub at a `unix://` base URL on every OS: the
    /// hub's MCP endpoint is an `AF_UNIX` socket on Windows too, which
    /// `reqwest` cannot connect to there (SPEC R-HUB.2).
    #[tokio::test]
    async fn a_tool_call_reaches_the_hub_over_the_local_socket() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("mcp.sock");
        let roots_answered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let listener =
            LocalAxumListener(ahma_common::local_socket::LocalListener::bind(&sock).unwrap());
        let router = handshake_router(roots_answered.clone());
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        assert_handshake_then_tool_call(&format!("unix://{}", sock.display()), &roots_answered)
            .await;
    }

    /// Serve an axum router on a local socket; tokio's `UnixListener` does not
    /// exist on Windows.
    struct LocalAxumListener(ahma_common::local_socket::LocalListener);

    impl axum::serve::Listener for LocalAxumListener {
        type Io = ahma_common::local_socket::LocalStream;
        type Addr = ();

        async fn accept(&mut self) -> (Self::Io, Self::Addr) {
            loop {
                if let Ok(stream) = self.0.accept().await {
                    return (stream, ());
                }
            }
        }

        fn local_addr(&self) -> std::io::Result<Self::Addr> {
            Ok(())
        }
    }

    fn handle_handshake_post(
        body: serde_json::Value,
        ra: &std::sync::atomic::AtomicBool,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        use std::sync::atomic::Ordering;
        let method = body.get("method").and_then(|m| m.as_str()).unwrap_or("");

        // A client roots/list *response* carries result.roots and no method.
        if method.is_empty() && body.pointer("/result/roots").is_some() {
            ra.store(true, Ordering::SeqCst);
            return axum::http::StatusCode::ACCEPTED.into_response();
        }

        match method {
            "initialize" => {
                let mut headers = axum::http::HeaderMap::new();
                headers.insert(
                    "mcp-session-id",
                    axum::http::HeaderValue::from_static("sess-handshake"),
                );
                (headers, axum::Json(serde_json::json!({}))).into_response()
            }
            "notifications/initialized" => axum::http::StatusCode::ACCEPTED.into_response(),
            "tools/call" if ra.load(Ordering::SeqCst) => axum::Json(serde_json::json!({
                "result": { "content": [{"type": "text", "text": "ok"}] }
            }))
            .into_response(),
            "tools/call" => {
                // Per-session gate: not locked yet.
                (
                    axum::http::StatusCode::CONFLICT,
                    axum::Json(serde_json::json!({
                        "jsonrpc": "2.0",
                        "error": { "code": -32001, "message": "Sandbox initializing" }
                    })),
                )
                    .into_response()
            }
            _ => axum::http::StatusCode::OK.into_response(),
        }
    }

    fn handle_handshake_sse() -> axum::response::Response {
        use axum::response::IntoResponse;
        use futures::StreamExt;
        // Server → client roots/list request, then sandbox/configured once
        // the client has had a chance to answer; then hold the stream open.
        let roots_req = "data: {\"jsonrpc\":\"2.0\",\"id\":\"r1\",\"method\":\"roots/list\"}\n\n";
        let configured =
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/sandbox/configured\"}\n\n";
        let s1 = futures::stream::once(async move {
            Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(roots_req))
        });
        let s2 = futures::stream::once(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(configured))
        });
        let tail =
            futures::stream::pending::<Result<axum::body::Bytes, std::convert::Infallible>>();
        let stream = s1.chain(s2).chain(tail);
        (
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            axum::body::Body::from_stream(stream),
        )
            .into_response()
    }

    /// A bridge that gates `tools/call` on the client having answered
    /// `roots/list`, which it asks for over the SSE stream.
    fn handshake_router(roots_answered: Arc<std::sync::atomic::AtomicBool>) -> axum::Router {
        axum::Router::new().route(
            "/mcp",
            axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let ra = roots_answered.clone();
                async move { handle_handshake_post(body, &ra) }
            })
            .get(|| async { handle_handshake_sse() }),
        )
    }

    /// Handshake with the bridge at `base_url`, the way the agent does, then
    /// call a tool on the session.
    async fn assert_handshake_then_tool_call(
        base_url: &str,
        roots_answered: &std::sync::atomic::AtomicBool,
    ) {
        use std::sync::atomic::Ordering;
        let mcp = empty_mcp_config(base_url);

        let (request_base_url, client) = cached_http_client(base_url).unwrap();
        let url = format!("{request_base_url}/mcp");

        let sid = get_or_create_session(&client, &url, &mcp)
            .await
            .expect("handshake should complete");
        assert_eq!(sid, "sess-handshake");
        assert!(
            roots_answered.load(Ordering::SeqCst),
            "client must answer roots/list during the handshake"
        );

        // The session is now locked, so tools/call succeeds.
        let (text, is_err) =
            call_mcp_tool_http(&client, &url, &sid, "status", serde_json::json!({}))
                .await
                .expect("tools/call should succeed after handshake");
        assert!(!is_err, "tool call should not be an error: {text}");
        assert_eq!(text, "ok");
    }

    #[test]
    fn test_get_mcp_base_url_resolution() {
        use ahma_mcp::shell::cli::AppConfig;

        // 1. Default (None)
        assert_eq!(get_mcp_base_url(None), "http://127.0.0.1:3000");

        // 2. HTTP host/port
        let config1 = AppConfig {
            http_host: "12.34.56.78".to_string(),
            http_port: 8888,
            ..AppConfig::default()
        };
        assert_eq!(get_mcp_base_url(Some(&config1)), "http://12.34.56.78:8888");

        // 3. Unix socket
        let config2 = AppConfig {
            unix_socket_path: "/path/to/socket".to_string(),
            ..AppConfig::default()
        };
        assert_eq!(get_mcp_base_url(Some(&config2)), "unix:///path/to/socket");
    }

    fn empty_mcp_config(base_url: &str) -> McpChatConfig {
        McpChatConfig {
            base_url: base_url.to_string(),
            workspace_root: PathBuf::from("/tmp"),
            session_id: None,
            external_http_servers: BTreeMap::new(),
            max_turns: 2,
            tool_approval: false,
            mcp_connections: ahma_mcp::mcp_client::McpConnectionManager::default(),
            minimize_tokens: false,
            small_model_harness: false,
            context_length: None,
            non_mutating_tool_names: Arc::new(std::collections::HashSet::new()),
            tool_menu: None,
        }
    }

    /// Routing guard: a `server::tool` name whose server is registered in
    /// neither `mcp_connections` nor `external_http_servers` must surface a
    /// clear "unknown server" error rather than silently falling through to the
    /// local bridge. This pins the `::` dispatch decision so a future change to
    /// `dispatch_tool_execution` can't quietly mis-route external calls.
    #[tokio::test]
    async fn dispatch_unknown_external_server_errors() {
        let cfg = empty_mcp_config("http://127.0.0.1:3000");
        let err = dispatch_tool_execution("ghost::do_thing", serde_json::json!({}), &cfg)
            .await
            .expect_err("unknown external server must error");
        assert!(
            err.contains("Unknown external MCP server") && err.contains("ghost"),
            "unexpected error: {err}"
        );
    }

    // ── Budget math edge cases (tool_result_char_cap / conversation_char_budget) ──

    #[test]
    fn budgets_clamp_to_minimum_for_tiny_context() {
        // 100 tokens * 4 chars / 4 = 100 → clamped up to the 1_000 floor.
        let cfg = cfg_with(Some(100), false);
        assert_eq!(cfg.tool_result_char_cap(), 1_000);
        // 100 * 4 * 3 / 4 = 300 → clamped up to the 4_000 floor.
        assert_eq!(cfg.conversation_char_budget(), 4_000);
    }

    #[test]
    fn budgets_zero_context_uses_floor() {
        let cfg = cfg_with(Some(0), false);
        assert_eq!(cfg.tool_result_char_cap(), 1_000);
        assert_eq!(cfg.conversation_char_budget(), 4_000);
    }

    #[test]
    fn budgets_default_caps_without_context_or_harness() {
        let cfg = cfg_with(None, false);
        assert_eq!(cfg.tool_result_char_cap(), DEFAULT_TOOL_RESULT_CHAR_CAP);
        assert_eq!(
            cfg.conversation_char_budget(),
            DEFAULT_CONVERSATION_CHAR_BUDGET
        );
    }

    #[test]
    fn budgets_small_harness_specific_caps() {
        let cfg = cfg_with(None, true);
        assert_eq!(cfg.tool_result_char_cap(), SMALL_MODEL_TOOL_RESULT_CHAR_CAP);
        assert_eq!(
            cfg.conversation_char_budget(),
            SMALL_MODEL_CONVERSATION_CHAR_BUDGET
        );
    }

    #[test]
    fn budgets_context_length_overrides_harness_flag() {
        // When context_length is Some, the harness flag is ignored entirely.
        let cfg = cfg_with(Some(8192), true);
        assert_eq!(cfg.tool_result_char_cap(), 8192);
        assert_eq!(cfg.conversation_char_budget(), 24_576);
    }

    // ── truncate_middle ──

    #[test]
    fn truncate_middle_exact_cap_and_empty_are_noops() {
        assert_eq!(truncate_middle("abcde", 5), "abcde");
        assert_eq!(truncate_middle("", 0), "");
        assert!(truncate_middle("a", 0).contains("characters elided"));
    }

    #[test]
    fn truncate_middle_respects_unicode_char_boundaries() {
        // Mix of 2-byte (é, ü) and 4-byte (😀) characters; truncation works on
        // char counts, so this must never split a multi-byte char or panic.
        let s: String = "é".repeat(1000) + "😀😀😀" + &"ü".repeat(1000);
        let out = truncate_middle(&s, 50);
        assert!(out.contains("characters elided"), "marker present");
        assert!(out.starts_with('é'), "head keeps leading multibyte char");
        assert!(out.ends_with('ü'), "tail keeps trailing multibyte char");
        // Valid UTF-8 round-trips losslessly through chars().
        assert_eq!(out.chars().collect::<String>(), out);
    }

    // ── trim_conversation without a system prompt ──

    #[test]
    fn trim_conversation_without_system_keeps_two_recent() {
        let mut msgs = Vec::new();
        for i in 0..10 {
            msgs.push(
                serde_json::json!({"role": "user", "content": format!("m{i}-{}", "y".repeat(500))}),
            );
        }
        trim_conversation(&mut msgs, 1_500);
        // No system prompt, so protected_head == 1: the first user message (the
        // goal, m0) is pinned, then the elision notice, then recent messages.
        assert!(
            msgs[0]["content"].as_str().unwrap().starts_with("m0"),
            "goal (first user message) pinned, got {:?}",
            msgs[0]["content"]
        );
        assert!(
            msgs[1]["content"]
                .as_str()
                .unwrap()
                .contains("removed to fit"),
            "elision notice present after the goal"
        );
        assert!(
            msgs.last().unwrap()["content"]
                .as_str()
                .unwrap()
                .starts_with("m9"),
            "latest message preserved"
        );
    }

    #[test]
    fn trim_conversation_stops_at_protected_floor() {
        // Even an over-budget conversation never drops below the protected
        // head (system) + 2 most recent messages.
        let mut msgs = vec![
            serde_json::json!({"role": "system", "content": "S".repeat(2000)}),
            serde_json::json!({"role": "user", "content": "U".repeat(2000)}),
            serde_json::json!({"role": "assistant", "content": "A".repeat(2000)}),
        ];
        trim_conversation(&mut msgs, 10);
        // system + 2 recent are all protected; nothing droppable, no notice added.
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "system");
    }

    // ── prepare_tool_definitions ──

    #[test]
    fn prepare_tool_definitions_maps_and_defaults_description() {
        let tools = vec![
            ahma_mcp::mcp_client::ToolInfo {
                name: "with_desc".to_string(),
                description: Some("does X".to_string()),
                input_schema: serde_json::json!({"type": "object"}),
            },
            ahma_mcp::mcp_client::ToolInfo {
                name: "no_desc".to_string(),
                description: None,
                input_schema: serde_json::json!({"type": "object", "required": ["a"]}),
            },
        ];
        let defs = prepare_tool_definitions(tools);
        assert_eq!(defs.len(), 2);
        assert_eq!(defs[0]["type"], "function");
        assert_eq!(defs[0]["function"]["name"], "with_desc");
        assert_eq!(defs[0]["function"]["description"], "does X");
        assert_eq!(defs[0]["function"]["parameters"]["type"], "object");
        // None description falls back to the canned text.
        assert_eq!(
            defs[1]["function"]["description"],
            "MCP tool callable from ahma"
        );
        assert_eq!(defs[1]["function"]["parameters"]["required"][0], "a");
    }

    #[test]
    fn prepare_tool_definitions_empty_input() {
        assert!(prepare_tool_definitions(Vec::new()).is_empty());
    }

    // ── system_prompt_for_run / initial_msg_json ──

    fn harness_cfg() -> McpChatConfig {
        McpChatConfig {
            base_url: "http://x".into(),
            workspace_root: PathBuf::from("/tmp"),
            session_id: None,
            external_http_servers: BTreeMap::new(),
            max_turns: 8,
            tool_approval: false,
            mcp_connections: ahma_mcp::mcp_client::McpConnectionManager::default(),
            minimize_tokens: true,
            small_model_harness: true,
            context_length: None,
            non_mutating_tool_names: Arc::new(std::collections::HashSet::new()),
            tool_menu: None,
        }
    }

    #[test]
    fn system_prompt_for_run_without_strategy_suffix_is_unchanged() {
        assert_eq!(
            system_prompt_for_run(Some("base".to_string()), &None),
            Some("base".to_string())
        );
        assert_eq!(system_prompt_for_run(None, &None), None);
    }

    #[test]
    fn system_prompt_for_run_appends_suffix_and_promotes_it_when_alone() {
        let cfg = Some(harness_cfg());
        let suffix = harness_cfg()
            .system_prompt_suffix()
            .expect("harness config supplies a suffix");

        let appended = system_prompt_for_run(Some("base".to_string()), &cfg)
            .expect("caller prompt is preserved");
        assert_eq!(appended, format!("base{suffix}"));

        let promoted = system_prompt_for_run(None, &cfg).expect("suffix becomes the whole prompt");
        assert_eq!(promoted, suffix.trim());
    }

    #[test]
    fn initial_msg_json_prepends_system_prompt_then_conversation() {
        let messages = vec![ChatMessage::user("hi"), ChatMessage::user("again")];

        let with_system = initial_msg_json(&Some("sys".to_string()), &messages);
        assert_eq!(with_system.len(), 3);
        assert_eq!(with_system[0]["role"], "system");
        assert_eq!(with_system[0]["content"], "sys");
        assert_eq!(with_system[1]["content"], "hi");
        assert_eq!(with_system[2]["content"], "again");

        let without_system = initial_msg_json(&None, &messages);
        assert_eq!(without_system.len(), 2);
        assert_eq!(without_system[0]["content"], "hi");
    }

    // ── plan_harness_hints ──

    #[test]
    fn plan_harness_hints_flags_error_and_read() {
        let results = vec![
            (
                "id1".to_string(),
                "read_file".to_string(),
                serde_json::json!({}),
                false,
            ),
            (
                "id2".to_string(),
                "other".to_string(),
                serde_json::json!({}),
                true,
            ),
        ];
        let TurnHints {
            error: err,
            read_file: read,
        } = plan_harness_hints(
            &results,
            TurnHints {
                error: false,
                read_file: false,
            },
        );
        assert!(err, "a failed call triggers the error hint");
        assert!(read, "a read_file call triggers the read hint");
    }

    #[test]
    fn plan_harness_hints_list_dir_triggers_read() {
        let results = vec![(
            "id".to_string(),
            "list_dir".to_string(),
            serde_json::json!({}),
            false,
        )];
        let TurnHints {
            error: err,
            read_file: read,
        } = plan_harness_hints(
            &results,
            TurnHints {
                error: false,
                read_file: false,
            },
        );
        assert!(!err);
        assert!(read);
    }

    #[test]
    fn plan_harness_hints_respects_already_hinted() {
        let results = vec![(
            "id".to_string(),
            "read_file".to_string(),
            serde_json::json!({}),
            true,
        )];
        let TurnHints {
            error: err,
            read_file: read,
        } = plan_harness_hints(
            &results,
            TurnHints {
                error: true,
                read_file: true,
            },
        );
        assert!(!err, "error already hinted earlier");
        assert!(!read, "read already hinted earlier");
    }

    #[test]
    fn plan_harness_hints_no_triggers_for_plain_success() {
        let results = vec![(
            "id".to_string(),
            "build".to_string(),
            serde_json::json!({}),
            false,
        )];
        let TurnHints {
            error: err,
            read_file: read,
        } = plan_harness_hints(
            &results,
            TurnHints {
                error: false,
                read_file: false,
            },
        );
        assert!(!err);
        assert!(!read);
    }

    // ── append_hint_to_field ──

    #[test]
    fn append_hint_to_field_appends_only_to_existing_string() {
        let mut obj = serde_json::Map::new();
        obj.insert("output".to_string(), serde_json::json!("base"));
        obj.insert("num".to_string(), serde_json::json!(5));
        append_hint_to_field(&mut obj, "output", "+hint");
        assert_eq!(obj["output"], "base+hint");
        // Non-string field is untouched.
        append_hint_to_field(&mut obj, "num", "+hint");
        assert_eq!(obj["num"], 5);
        // Missing key is a no-op (no panic, no insertion).
        append_hint_to_field(&mut obj, "missing", "+hint");
        assert!(obj.get("missing").is_none());
    }

    // ── push_tool_message_with_hints ──

    fn run_push_tool_message(
        call_id: &str,
        name: &str,
        payload: serde_json::Value,
        failed: bool,
        inject_error_hint: bool,
        inject_read_hint: bool,
    ) -> (Vec<serde_json::Value>, bool, bool) {
        let mut msgs = Vec::new();
        let mut given = TurnHints::default();
        push_tool_message_with_hints(
            &mut msgs,
            call_id.to_string(),
            name,
            payload,
            failed,
            TurnHints {
                error: inject_error_hint,
                read_file: inject_read_hint,
            },
            &mut given,
            100_000,
        );
        (msgs, given.error, given.read_file)
    }

    #[test]
    fn push_tool_message_injects_error_hint_into_error_key() {
        let (msgs, error_hinted, _) = run_push_tool_message(
            "call1",
            "build",
            serde_json::json!({"error": "boom"}),
            true,
            true,
            false,
        );
        assert!(error_hinted, "error_hinted latch flips");
        assert_eq!(msgs[0]["role"], "tool");
        assert_eq!(msgs[0]["tool_call_id"], "call1");
        let content = msgs[0]["content"].as_str().unwrap();
        assert!(content.contains("Harness Hint"), "hint injected: {content}");
        assert!(content.contains("boom"), "original error retained");
    }

    #[test]
    fn push_tool_message_error_hint_uses_output_key_when_no_error_key() {
        let (msgs, error_hinted, _) = run_push_tool_message(
            "c",
            "build",
            serde_json::json!({"output": "stuff"}),
            true,
            true,
            false,
        );
        assert!(error_hinted);
        let content = msgs[0]["content"].as_str().unwrap();
        assert!(content.contains("Harness Hint"));
        assert!(content.contains("stuff"));
    }

    #[test]
    fn push_tool_message_injects_read_hint_for_read_tools() {
        for tool in ["read_file", "list_dir"] {
            let (msgs, _, read_hinted) = run_push_tool_message(
                "c",
                tool,
                serde_json::json!({"output": "file contents"}),
                false,
                false,
                true,
            );
            assert!(read_hinted, "read latch flips for {tool}");
            let content = msgs[0]["content"].as_str().unwrap();
            assert!(
                content.contains("replace_in_file"),
                "read hint mentions replace_in_file for {tool}"
            );
        }
    }

    #[test]
    fn push_tool_message_no_hints_when_flags_off() {
        let (msgs, error_hinted, read_hinted) = run_push_tool_message(
            "c",
            "build",
            serde_json::json!({"output": "ok"}),
            false,
            false,
            false,
        );
        assert!(!error_hinted);
        assert!(!read_hinted);
        let _ = msgs;
        let content = msgs[0]["content"].as_str().unwrap();
        assert!(!content.contains("Harness Hint"));
    }

    #[test]
    fn push_tool_message_skips_error_hint_when_already_hinted() {
        let mut msgs = Vec::new();
        // A prior tool already emitted the error hint.
        let mut given = TurnHints {
            error: true,
            read_file: false,
        };
        push_tool_message_with_hints(
            &mut msgs,
            "c".to_string(),
            "build",
            serde_json::json!({"error": "boom"}),
            true,
            TurnHints {
                error: true,
                read_file: false,
            },
            &mut given,
            100_000,
        );
        let content = msgs[0]["content"].as_str().unwrap();
        assert!(!content.contains("Harness Hint"), "no double hint");
        assert!(content.contains("boom"));
    }

    #[test]
    fn push_tool_message_truncates_large_payload() {
        let mut msgs = Vec::new();
        let mut given = TurnHints::default();
        let big = "x".repeat(5000);
        push_tool_message_with_hints(
            &mut msgs,
            "c".to_string(),
            "build",
            serde_json::json!({"output": big}),
            false,
            TurnHints::default(),
            &mut given,
            500,
        );
        let content = msgs[0]["content"].as_str().unwrap();
        assert!(content.contains("characters elided"), "truncation applied");
        assert!(content.chars().count() < 800, "capped near the budget");
    }

    // encode_file_uri and the SSE framing helpers moved to `ahma_common`
    // (`file_uri` / `sse` modules) — their unit tests live there now.

    // ── parse_mcp_response / parse_error_message / extract_content_text ──

    #[test]
    fn parse_mcp_response_error_field() {
        let resp = serde_json::json!({"error": {"message": "bad"}});
        let (text, is_err) = parse_mcp_response(&resp);
        assert!(is_err);
        assert_eq!(text, "Error: bad");
    }

    #[test]
    fn parse_mcp_response_error_without_message_defaults() {
        let (text, is_err) = parse_mcp_response(&serde_json::json!({"error": {}}));
        assert!(is_err);
        assert_eq!(text, "Error: unknown error");
    }

    #[test]
    fn parse_mcp_response_is_error_flag_with_content() {
        let resp = serde_json::json!({
            "result": {"isError": true, "content": [{"type": "text", "text": "oops"}]}
        });
        let (text, is_err) = parse_mcp_response(&resp);
        assert!(is_err, "isError flag surfaces as error");
        assert_eq!(text, "oops");
    }

    #[test]
    fn parse_mcp_response_success_joins_content_lines() {
        let resp = serde_json::json!({
            "result": {"content": [
                {"type": "text", "text": "line1"},
                {"type": "text", "text": "line2"},
            ]}
        });
        let (text, is_err) = parse_mcp_response(&resp);
        assert!(!is_err);
        assert_eq!(text, "line1\nline2");
    }

    #[test]
    fn parse_mcp_response_empty_result_object() {
        let (text, is_err) = parse_mcp_response(&serde_json::json!({}));
        assert!(!is_err);
        assert_eq!(text, "Empty result");
    }

    #[test]
    fn parse_mcp_response_result_without_content_pretty_prints() {
        let resp = serde_json::json!({"result": {"foo": "bar"}});
        let (text, is_err) = parse_mcp_response(&resp);
        assert!(!is_err);
        assert!(text.contains("\"foo\""), "pretty JSON: {text}");
        assert!(text.contains("\"bar\""), "pretty JSON: {text}");
    }

    // ── needs_approval ──

    /// An external server's tool is never read-only by its name (SPEC
    /// R-PERM.1.4). `server::status` shares a name with ahma's `status` and
    /// nothing else: ahma knows what its own tool does and nothing about the
    /// other. Every non-mutating built-in is tried, because the common ones
    /// (`status`, `cancel`, `restart`, `read_file`) are names other servers
    /// give to tools that do change things.
    #[test]
    fn an_external_servers_tool_is_never_read_only_by_its_name() {
        let non_mutating = builtin_non_mutating_tool_names();
        assert!(non_mutating.contains("status") && non_mutating.contains("read_file"));
        for name in &non_mutating {
            assert!(
                !needs_approval(name, false, &non_mutating),
                "ahma's own {name} changes nothing"
            );
            for external in [
                format!("srv::{name}"),
                // Dispatched to `a` as its tool `b::{name}`.
                format!("a::b::{name}"),
                // A server with no name is still not ahma.
                format!("::{name}"),
            ] {
                assert!(
                    needs_approval(&external, false, &non_mutating),
                    "{external} is another server's tool and must be asked about"
                );
            }
        }
    }

    /// The same for a configured tool declared `"mutates": false`: the
    /// declaration is its author's word about that tool, not about a tool of
    /// the same name on another server (SPEC R-PERM.1.4).
    #[test]
    fn a_declared_read_only_tool_does_not_cover_an_external_namesake() {
        let non_mutating: std::collections::HashSet<String> =
            ["file-tools_cat".to_string()].into_iter().collect();
        assert!(!needs_approval("file-tools_cat", false, &non_mutating));
        assert!(needs_approval("srv::file-tools_cat", false, &non_mutating));
    }

    #[test]
    fn needs_approval_when_globally_enabled_is_always_true() {
        let empty = std::collections::HashSet::new();
        assert!(needs_approval("read_file", true, &empty));
        assert!(needs_approval("anything_at_all", true, &empty));
    }

    #[test]
    fn needs_approval_disabled_only_for_mutating_tools() {
        let non_mutating: std::collections::HashSet<String> = ["read_file", "status"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(needs_approval("write_file", false, &non_mutating));
        assert!(needs_approval("replace_in_file", false, &non_mutating));
        assert!(needs_approval("server::write_file", false, &non_mutating));
        assert!(needs_approval(
            "server::replace_in_file",
            false,
            &non_mutating
        ));
        // Read-only / unrelated tools do not require approval.
        assert!(!needs_approval("read_file", false, &non_mutating));
        assert!(!needs_approval("status", false, &non_mutating));
    }

    /// A tool name absent from the non-mutating set is treated as mutating —
    /// the fail-closed default for a custom tool this classification set has
    /// never heard of (e.g. `mutates` omitted in its MTDF definition).
    #[test]
    fn needs_approval_defaults_closed_for_unknown_tools() {
        let non_mutating: std::collections::HashSet<String> =
            ["status".to_string()].into_iter().collect();
        assert!(needs_approval("git_commit", false, &non_mutating));
        assert!(needs_approval("server::git_commit", false, &non_mutating));
    }

    /// `sandbox_grant` and `logs_approve` raise their own question through
    /// the permission ladder and record nothing without a human answer (SPEC
    /// R5.4.5, R9.2). A tool-approval prompt in front of that question would
    /// ask the human twice for one decision, so the default (tool approval
    /// off) lets the call through to the question it exists to ask.
    #[test]
    fn needs_approval_does_not_double_prompt_for_tools_that_ask_a_human() {
        let non_mutating = builtin_non_mutating_tool_names();
        for tool in ["sandbox_grant", "logs_approve"] {
            assert!(
                !needs_approval(tool, false, &non_mutating),
                "{tool} asks the human itself"
            );
        }
        // The writers still prompt.
        assert!(needs_approval("write_file", false, &non_mutating));
        assert!(needs_approval("run_terminal_command", false, &non_mutating));
    }

    // ── resolve_llm_connection (URL fast-path) ──
    // Note: a URL provider never *requires* config, but `num_ctx` is enriched
    // from a matching configured provider when one exists (#484). These tests
    // pass an empty `AhmaConfig` explicitly (now that the caller supplies one
    // rather than this function loading `~/.ahma/config.toml` itself), so
    // there is no matching entry and `num_ctx`/`kind` stay `None` — the
    // URL-matching lookup itself is unit-tested as
    // `AhmaConfig::num_ctx_for_base_url` in ahma_common.

    #[test]
    fn resolve_llm_connection_url_provider_bypasses_config() {
        let conn = resolve_llm_connection(
            Some("http://localhost:1234/v1".to_string()),
            Some("my-model".to_string()),
            &ahma_common::config::AhmaConfig::default(),
        )
        .expect("URL provider resolves without config");
        assert_eq!(conn.base_url, "http://localhost:1234/v1");
        assert_eq!(conn.model, "my-model");
        assert!(conn.api_key.is_none());
    }

    /// The TUI addresses every provider by URL, so the URL path must carry
    /// the matching config entry's API key: it dropped it, and every
    /// OpenAI-compatible cloud provider picked in the TUI got a 401 (only
    /// Anthropic worked, via its own env fallback in `LlmClient::new`).
    #[test]
    fn a_url_provider_carries_its_configured_api_key() {
        let mut config = ahma_common::config::AhmaConfig::default();
        config.providers.push(ahma_common::config::ProviderEntry {
            name: "together".into(),
            kind: ahma_common::config::ProviderKind::OpenAi,
            base_url: "https://api.together.xyz/v1".into(),
            default_model: "m".into(),
            api_key: Some("sk-literal".into()),
            num_ctx: None,
        });
        let conn = resolve_llm_connection(
            Some("https://api.together.xyz/v1".to_string()),
            Some("m".to_string()),
            &config,
        )
        .expect("resolves");
        assert_eq!(conn.api_key.as_deref(), Some("sk-literal"));
    }

    #[test]
    fn resolve_llm_connection_url_provider_uses_empty_default_model() {
        let conn = resolve_llm_connection(
            Some("unix:///run/ahma.sock".to_string()),
            None,
            &ahma_common::config::AhmaConfig::default(),
        )
        .expect("unix URL provider resolves");
        assert_eq!(conn.base_url, "unix:///run/ahma.sock");
        assert_eq!(conn.model, "", "missing model defaults to empty string");
        assert!(conn.api_key.is_none());
    }

    /// Regression for issue #484: an explicit `kind` from config must reach the
    /// client. `LlmClient::new`'s heuristic keys off the Anthropic *host*, so a
    /// `kind = "anthropic"` provider behind a proxy URL was silently built as
    /// an OpenAI client and spoke the wrong wire format.
    #[test]
    fn explicit_provider_kind_overrides_the_url_flavor_heuristic() {
        use ahma_common::config::ProviderKind;

        let proxied = LlmConnection {
            base_url: "https://llm-gateway.internal/v1".to_string(),
            model: "claude-opus-4-8".to_string(),
            api_key: Some("k".to_string()),
            num_ctx: None,
            kind: Some(ProviderKind::Anthropic),
        };
        assert_eq!(
            proxied.into_client().flavor(),
            ahma_llm_monitor::ApiFlavor::Anthropic,
            "configured kind must win over the host heuristic"
        );

        // No matching config entry → the heuristic stays in charge.
        let unknown = LlmConnection {
            base_url: "https://llm-gateway.internal/v1".to_string(),
            model: "m".to_string(),
            api_key: None,
            num_ctx: None,
            kind: None,
        };
        assert_eq!(
            unknown.into_client().flavor(),
            ahma_llm_monitor::ApiFlavor::OpenAi
        );
    }

    /// The context window must survive client construction alongside `kind` —
    /// `with_flavor` runs after `LlmClient::new`, so applying it in the wrong
    /// order would clobber `num_ctx` and re-break compaction (issue #484).
    #[test]
    fn provider_kind_and_num_ctx_both_reach_the_client() {
        use ahma_common::config::ProviderKind;

        let conn = LlmConnection {
            base_url: "http://localhost:11434/v1".to_string(),
            model: "ornith:35b".to_string(),
            api_key: None,
            num_ctx: Some(16_384),
            kind: Some(ProviderKind::OpenAi),
        };
        let client = conn.into_client();
        assert_eq!(
            client.flavor(),
            ahma_llm_monitor::ApiFlavor::Ollama,
            "an OpenAI-compatible entry at Ollama gets Ollama's own API"
        );
        assert!(
            client.sends_num_ctx(),
            "num_ctx must survive the with_flavor call"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Added coverage: MCP sampling routing, tool dispatch, HTTP tool calls,
    // session reuse, approval gates, agent-turn branches, completion fallback.
    // ─────────────────────────────────────────────────────────────────────────

    struct RejectGate;
    #[async_trait::async_trait]
    impl AgentApprovalGate for RejectGate {
        async fn request_approval(&self, _id: &str, _tool: &str, _args: &str) -> bool {
            false
        }
    }

    /// Bind an ephemeral loopback port and serve `router`, returning its base URL.
    /// The listener is bound before the accept loop spawns, so the OS backlog
    /// accepts client connections immediately (no startup race).
    async fn serve_router(router: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        format!("http://{}", addr)
    }

    /// A mock `/mcp` endpoint that always answers POSTs with a fixed JSON body.
    async fn mock_post_json(body: serde_json::Value) -> String {
        let router = axum::Router::new().route(
            "/mcp",
            axum::routing::post(move || {
                let body = body.clone();
                async move { axum::Json(body) }
            }),
        );
        serve_router(router).await
    }

    /// A mock `/mcp` endpoint that always answers POSTs with a fixed status.
    async fn mock_post_status(status: axum::http::StatusCode) -> String {
        let router = axum::Router::new().route(
            "/mcp",
            axum::routing::post(move || async move { (status, "boom-body") }),
        );
        serve_router(router).await
    }

    /// A minimal MCP tool server: initialize (optionally returning a session
    /// header), notifications/initialized, and a tools/call that returns text.
    fn mcp_tool_router(with_session_header: bool) -> axum::Router {
        axum::Router::new().route(
            "/mcp",
            axum::routing::post(
                move |axum::Json(body): axum::Json<serde_json::Value>| async move {
                    use axum::response::IntoResponse;
                    let method = body.get("method").and_then(|m| m.as_str()).unwrap_or("");
                    match method {
                        "initialize" => {
                            if with_session_header {
                                let mut headers = axum::http::HeaderMap::new();
                                headers.insert(
                                    "mcp-session-id",
                                    axum::http::HeaderValue::from_static("ext-sess"),
                                );
                                (headers, axum::Json(serde_json::json!({}))).into_response()
                            } else {
                                axum::Json(serde_json::json!({})).into_response()
                            }
                        }
                        "notifications/initialized" => {
                            axum::http::StatusCode::ACCEPTED.into_response()
                        }
                        "tools/call" => axum::Json(serde_json::json!({
                            "result": { "content": [{"type": "text", "text": "TOOL_OK"}] }
                        }))
                        .into_response(),
                        _ => axum::http::StatusCode::OK.into_response(),
                    }
                },
            ),
        )
    }

    /// Config whose `session_id` is preset, so `get_or_create_session` returns
    /// immediately without performing the SSE/roots handshake.
    fn cfg_session(base_url: &str) -> McpChatConfig {
        let mut c = empty_mcp_config(base_url);
        c.session_id = Some("preset-sid".to_string());
        c
    }

    // ── call_mcp_sampling_routed ──────────────────────────────────────────────

    #[tokio::test]
    async fn call_mcp_sampling_routed_joins_text_content() {
        let base = mock_post_json(serde_json::json!({
            "result": { "content": [
                {"type": "text", "text": "Hello"},
                {"type": "image", "data": "ignored"},
                {"type": "text", "text": " World"},
            ]}
        }))
        .await;
        let cfg = cfg_session(&base);
        let resp = call_mcp_sampling_routed(
            &cfg,
            "label",
            &[serde_json::json!({"role": "user", "content": "hi"})],
            None,
        )
        .await
        .expect("sampling should succeed");
        assert_eq!(
            resp.content, "Hello World",
            "text items concatenated, non-text skipped"
        );
        assert!(resp.tool_calls.is_empty());
    }

    /// SPEC R-LOG.10: the hub forwards this request to another client, and
    /// what comes back with an error is shown in the conversation and kept in
    /// the session file. No assertion prints the text.
    #[tokio::test]
    async fn a_refused_sampling_request_keeps_no_secret_from_the_body() {
        let answer = || async {
            let body = format!(
                "refused\nAuthorization: Bearer CANARYvalue0123456789\n{}",
                "x".repeat(5_000)
            );
            (axum::http::StatusCode::BAD_REQUEST, body)
        };
        let router = axum::Router::new().route("/mcp", axum::routing::post(answer));
        let cfg = cfg_session(&serve_router(router).await);
        let err = call_mcp_sampling_routed(&cfg, "label", &[], None)
            .await
            .expect_err("a refused request is an error");
        let text = err.to_string();
        assert!(text.contains("refused"), "the start of the body is gone");
        assert!(!text.contains("CANARY"), "the credential is still there");
        assert!(
            !text.contains("refused\n"),
            "the body's own line break is kept"
        );
        assert!(text.chars().count() < 1_000, "the body was not cut");
    }

    #[tokio::test]
    async fn call_mcp_sampling_routed_http_error() {
        let base = mock_post_status(axum::http::StatusCode::INTERNAL_SERVER_ERROR).await;
        let cfg = cfg_session(&base);
        let err = call_mcp_sampling_routed(&cfg, "label", &[], None)
            .await
            .expect_err("non-2xx must error");
        let err = err.message;
        assert!(
            err.starts_with("The ahma hub stopped responding."),
            "summary first: {err}"
        );
        assert!(err.contains("HTTP 500"), "{err}");
        assert!(err.contains("boom-body"), "body surfaced: {err}");
    }

    #[tokio::test]
    async fn call_mcp_sampling_routed_json_error_field() {
        let base = mock_post_json(serde_json::json!({"error": {"message": "nope"}})).await;
        let cfg = cfg_session(&base);
        let err = call_mcp_sampling_routed(&cfg, "label", &[], Some("sys"))
            .await
            .expect_err("JSON-RPC error must propagate");
        assert_eq!(err.message, "nope");
    }

    #[tokio::test]
    async fn call_mcp_sampling_routed_missing_result() {
        let base = mock_post_json(serde_json::json!({})).await;
        let cfg = cfg_session(&base);
        let err = call_mcp_sampling_routed(&cfg, "label", &[], None)
            .await
            .expect_err("missing result must error");
        assert_eq!(err.message, "Missing result in response");
    }

    #[tokio::test]
    async fn call_mcp_sampling_routed_missing_content() {
        let base = mock_post_json(serde_json::json!({"result": {}})).await;
        let cfg = cfg_session(&base);
        let err = call_mcp_sampling_routed(&cfg, "label", &[], None)
            .await
            .expect_err("missing content array must error");
        assert_eq!(err.message, "Missing or invalid content in result");
    }

    // ── call_mcp_tool_http error & retry paths ────────────────────────────────

    #[tokio::test]
    async fn call_mcp_tool_http_http_error_status() {
        let base = mock_post_status(axum::http::StatusCode::INTERNAL_SERVER_ERROR).await;
        let url = format!("{}/mcp", base);
        let err = call_mcp_tool_http(
            &reqwest::Client::new().into(),
            &url,
            "sid",
            "t",
            serde_json::json!({}),
        )
        .await
        .expect_err("500 must error");
        let err = err.to_string();
        assert!(err.contains("HTTP 500"), "{err}");
        assert!(err.contains("boom-body"), "{err}");
    }

    /// A session the bridge no longer knows is answered 404 (MCP Streamable
    /// HTTP; an older bridge said 403), and the caller must start a new one.
    /// The TUI looked for "HTTP 403" in the error text, so after the bridge
    /// moved to 404 an expired session was never recovered. The error says
    /// which kind it is; its text is unchanged.
    #[tokio::test]
    async fn a_session_the_bridge_no_longer_knows_is_told_apart_from_other_errors() {
        for (status, gone) in [
            (axum::http::StatusCode::NOT_FOUND, true),
            (axum::http::StatusCode::FORBIDDEN, true),
            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, false),
            (axum::http::StatusCode::BAD_REQUEST, false),
        ] {
            let base = mock_post_status(status).await;
            let url = format!("{}/mcp", base);
            let err = call_mcp_tool_http(
                &reqwest::Client::new().into(),
                &url,
                "sid",
                "t",
                serde_json::json!({}),
            )
            .await
            .expect_err("an error status is an error");
            assert_eq!(err.is_session_gone(), gone, "{status}: {err}");
            assert_eq!(err.to_string(), format!("HTTP {status}: boom-body"));
        }
    }

    #[tokio::test]
    async fn call_mcp_tool_http_malformed_json() {
        let router =
            axum::Router::new().route("/mcp", axum::routing::post(|| async { "not json at all" }));
        let base = serve_router(router).await;
        let url = format!("{}/mcp", base);
        let err = call_mcp_tool_http(
            &reqwest::Client::new().into(),
            &url,
            "sid",
            "t",
            serde_json::json!({}),
        )
        .await
        .expect_err("unparseable body must error");
        let err = err.to_string();
        assert!(err.contains("failed to parse tools/call response"), "{err}");
    }

    #[tokio::test]
    async fn call_mcp_tool_http_retries_on_conflict() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let counter = Arc::new(AtomicU32::new(0));
        let c = counter.clone();
        let router = axum::Router::new().route(
            "/mcp",
            axum::routing::post(move || {
                let c = c.clone();
                async move {
                    use axum::response::IntoResponse;
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // First attempt: sandbox not yet locked.
                        (
                            axum::http::StatusCode::CONFLICT,
                            axum::Json(serde_json::json!({
                                "jsonrpc": "2.0",
                                "error": { "code": -32001, "message": "Sandbox initializing" }
                            })),
                        )
                            .into_response()
                    } else {
                        axum::Json(serde_json::json!({
                            "result": { "content": [{"type": "text", "text": "retried-ok"}] }
                        }))
                        .into_response()
                    }
                }
            }),
        );
        let base = serve_router(router).await;
        let url = format!("{}/mcp", base);
        let (text, is_err) = call_mcp_tool_http(
            &reqwest::Client::new().into(),
            &url,
            "sid",
            "t",
            serde_json::json!({}),
        )
        .await
        .expect("retry should eventually succeed");
        assert!(!is_err);
        assert_eq!(text, "retried-ok");
        assert!(
            counter.load(Ordering::SeqCst) >= 2,
            "must have retried after 409"
        );
    }

    // ── dispatch_tool_execution (local / external / missing-header) ────────────

    #[tokio::test]
    async fn dispatch_local_tool_success() {
        let base = serve_router(mcp_tool_router(true)).await;
        let cfg = cfg_session(&base);
        let (text, failed) = dispatch_tool_execution("status", serde_json::json!({}), &cfg)
            .await
            .expect("local dispatch succeeds");
        assert!(!failed);
        assert_eq!(text, "TOOL_OK");
    }

    #[tokio::test]
    async fn dispatch_external_http_tool_success() {
        let base = serve_router(mcp_tool_router(true)).await;
        let mut cfg = empty_mcp_config("http://127.0.0.1:9");
        cfg.external_http_servers.insert("ext".to_string(), base);
        let (text, failed) = dispatch_tool_execution("ext::do", serde_json::json!({}), &cfg)
            .await
            .expect("external dispatch succeeds");
        assert!(!failed);
        assert_eq!(text, "TOOL_OK");
    }

    #[tokio::test]
    async fn dispatch_external_missing_session_header_errors() {
        let base = serve_router(mcp_tool_router(false)).await;
        let mut cfg = empty_mcp_config("http://127.0.0.1:9");
        cfg.external_http_servers.insert("ext".to_string(), base);
        let err = dispatch_tool_execution("ext::do", serde_json::json!({}), &cfg)
            .await
            .expect_err("missing session header must error");
        // The error must identify the *external* handshake and stay
        // diagnostic (missing session header), matching the shared client's
        // message wrapped by `get_or_create_external_session`.
        assert!(
            err.contains("Failed to initialize external session"),
            "{err}"
        );
        assert!(err.contains("No mcp-session-id header"), "{err}");
    }

    #[tokio::test]
    async fn dispatch_external_missing_session_header_surfaces_status_and_body() {
        // When the initialize reply has no session header, the diagnostic must
        // expose the real HTTP status and body instead of the bare, opaque
        // "missing header" string that made the agent loop retry blindly.
        let base = mock_post_status(axum::http::StatusCode::FORBIDDEN).await;
        let mut cfg = empty_mcp_config("http://127.0.0.1:9");
        cfg.external_http_servers.insert("ext".to_string(), base);
        let err = dispatch_tool_execution("ext::do", serde_json::json!({}), &cfg)
            .await
            .expect_err("missing session header must error");
        assert!(err.contains("HTTP 403"), "status missing from: {err}");
        assert!(err.contains("boom-body"), "body missing from: {err}");
    }

    // ── spawn_chat_task (mcp:// routing) ───────────────────────────────────────

    #[tokio::test]
    async fn spawn_chat_task_mcp_without_config_errors() {
        let client = LlmClient::new("mcp://lbl", "m", None);
        let (tx, mut rx) = mpsc::channel(8);
        spawn_chat_task(client, vec![ChatMessage::user("hi")], None, None, tx);
        match rx.recv().await.unwrap() {
            AgentEvent::Error(e) => assert!(e.message.contains("MCP config missing"), "{e}"),
            o => panic!("unexpected {o:?}"),
        }
    }

    #[tokio::test]
    async fn spawn_chat_task_mcp_routes_and_completes() {
        let base = mock_post_json(serde_json::json!({
            "result": { "content": [{"type": "text", "text": "routed-reply"}] }
        }))
        .await;
        let cfg = cfg_session(&base);
        let client = LlmClient::new("mcp://lbl", "m", None);
        let (tx, mut rx) = mpsc::channel(8);
        spawn_chat_task(
            client,
            vec![ChatMessage::user("q")],
            Some("sys".to_string()),
            Some(cfg),
            tx,
        );
        match rx.recv().await.unwrap() {
            AgentEvent::Token(t) => assert_eq!(t, "routed-reply"),
            o => panic!("unexpected {o:?}"),
        }
        match rx.recv().await.unwrap() {
            AgentEvent::Done => {}
            o => panic!("unexpected {o:?}"),
        }
    }

    // ── get_or_create_session reuse fast-path ─────────────────────────────────

    #[tokio::test]
    async fn get_or_create_session_reuses_existing_id() {
        let mut cfg = empty_mcp_config("http://127.0.0.1:9");
        cfg.session_id = Some("already-have".to_string());
        // No server is contacted because the id is preset and non-empty.
        let sid = get_or_create_session(
            &reqwest::Client::new().into(),
            "http://127.0.0.1:9/mcp",
            &cfg,
        )
        .await
        .expect("preset session id is returned verbatim");
        assert_eq!(sid, "already-have");
    }

    // ── HubApprovalGate ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn hub_approval_gate_returns_false_when_hub_closed() {
        let (hub_tx, hub_rx) = mpsc::channel(1);
        drop(hub_rx); // hub side gone → send fails → denied.
        let session = Arc::new(tokio::sync::Mutex::new(
            ahma_mcp::ActiveAgentSession::default(),
        ));
        let gate = HubApprovalGate {
            hub_tx,
            workspace: None,
            session,
            approval_mutex: tokio::sync::Mutex::new(()),
        };
        assert!(!gate.request_approval("id", "write_file", "{}").await);
    }

    #[tokio::test]
    async fn hub_approval_gate_resolves_with_session_decision() {
        let (hub_tx, mut hub_rx) = mpsc::channel(8);
        let session = Arc::new(tokio::sync::Mutex::new(
            ahma_mcp::ActiveAgentSession::default(),
        ));
        let gate = HubApprovalGate {
            hub_tx,
            workspace: None,
            session: session.clone(),
            approval_mutex: tokio::sync::Mutex::new(()),
        };
        let handle = tokio::spawn(async move {
            gate.request_approval("id7", "write_file", "{\"p\":1}")
                .await
        });

        // The gate emits an approval request before awaiting the decision.
        match hub_rx.recv().await.unwrap() {
            ClientMsg::Relay(HubRelay::ApprovalRequested { id, tool, args, .. }) => {
                assert_eq!(id, "id7");
                assert_eq!(tool, "write_file");
                assert_eq!(args, "{\"p\":1}");
            }
            _ => panic!("expected ApprovalRequested"),
        }

        // Answer via the oneshot the gate parked on the session.
        let tx = session
            .lock()
            .await
            .approval_tx
            .take()
            .expect("gate registered an approval_tx");
        tx.send(true).unwrap();

        assert!(handle.await.unwrap(), "decision propagates back to caller");
    }

    /// A gate that answers "always allow" (persisting the grant the way the TUI
    /// does) and counts how many times the human was asked.
    struct AlwaysAllowCountingGate {
        workspace: PathBuf,
        asked: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl AgentApprovalGate for AlwaysAllowCountingGate {
        async fn request_approval(&self, _id: &str, tool: &str, _args: &str) -> bool {
            self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // Let the sibling calls pile up behind this question first.
            tokio::task::yield_now().await;
            crate::approvals::remember_tool_approval(&self.workspace, tool).unwrap();
            true
        }
    }

    /// Regression: the model asked for `read_file` twice in one turn and the
    /// user was asked twice, even after answering "always allow" (2026-09-23).
    #[tokio::test]
    async fn parallel_calls_to_one_tool_ask_once_after_always_allow() {
        let home = tempfile::tempdir().unwrap();
        // SAFETY: nextest runs this test in its own process; set before any read.
        unsafe { std::env::set_var("AHMA_TEST_HOME", home.path()) };
        let ws = tempfile::tempdir().unwrap();
        let mut cfg = empty_mcp_config("http://127.0.0.1:9");
        cfg.workspace_root = ws.path().to_path_buf();
        cfg.tool_approval = true;
        let gate = AlwaysAllowCountingGate {
            workspace: ws.path().to_path_buf(),
            asked: Default::default(),
        };

        let ids = ["c0", "c1", "c2"];
        let calls = ids
            .iter()
            .map(|id| resolve_tool_approval(id, "read_file", &cfg, "{}", &gate));
        let results = futures::future::join_all(calls).await;

        assert!(results.iter().all(|approved| *approved));
        assert_eq!(
            gate.asked.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one answer covers every queued call to the same tool"
        );
    }

    /// A gate that records what it was asked about and says yes.
    #[derive(Default)]
    struct RecordingGate {
        asked: std::sync::Mutex<Vec<String>>,
    }

    impl RecordingGate {
        fn asked(&self) -> Vec<String> {
            self.asked.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl AgentApprovalGate for RecordingGate {
        async fn request_approval(&self, _id: &str, tool: &str, _args: &str) -> bool {
            self.asked.lock().unwrap().push(tool.to_string());
            true
        }
    }

    /// With tool approval off, ahma's own read-only tool runs without a
    /// question and an external server's tool of the same name is asked about,
    /// by the name it is called by (SPEC R-PERM.1.4).
    #[tokio::test]
    async fn an_external_namesake_of_a_read_only_tool_is_asked_about() {
        let home = tempfile::tempdir().unwrap();
        // SAFETY: nextest runs this test in its own process; set before any read.
        unsafe { std::env::set_var("AHMA_TEST_HOME", home.path()) };
        let ws = tempfile::tempdir().unwrap();
        let mut cfg = empty_mcp_config("http://127.0.0.1:9");
        cfg.workspace_root = ws.path().to_path_buf();
        cfg.tool_approval = false;
        cfg.non_mutating_tool_names = Arc::new(builtin_non_mutating_tool_names());
        let gate = RecordingGate::default();

        assert!(resolve_tool_approval("c0", "status", &cfg, "{}", &gate).await);
        assert!(
            gate.asked().is_empty(),
            "ahma's own status changes nothing: no question"
        );

        assert!(resolve_tool_approval("c1", "deploy::status", &cfg, "{}", &gate).await);
        assert!(resolve_tool_approval("c2", "k8s::restart", &cfg, "{}", &gate).await);
        assert_eq!(
            gate.asked(),
            ["deploy::status", "k8s::restart"],
            "another server's tool is asked about, under its full name"
        );
    }

    // ── execute_single_tool_call (rejection & dispatch-error branches) ─────────

    /// Arguments that are not JSON are not run as `{}`: trailing commas are
    /// repaired, anything else goes back to the model as an error to resend.
    #[test]
    fn malformed_tool_arguments_are_repaired_or_refused_never_emptied() {
        let call = |raw: &str| ahma_llm_monitor::client::ChatToolCall {
            id: "c".into(),
            name: "read_file".into(),
            arguments: serde_json::Value::Null,
            arguments_raw: raw.into(),
        };
        assert_eq!(
            super::tool_call_arguments(&call(r#"{"path": "a",}"#)).unwrap(),
            serde_json::json!({"path": "a"})
        );
        let err = super::tool_call_arguments(&call("path=a")).unwrap_err();
        assert!(
            err.contains("not valid JSON") && err.contains("read_file"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn malformed_arguments_never_reach_the_tool() {
        let cfg = empty_mcp_config("http://127.0.0.1:9");
        let call = ahma_llm_monitor::client::ChatToolCall {
            id: "c1".into(),
            name: "write_file".into(),
            arguments: serde_json::Value::Null,
            arguments_raw: "path=a content=b".into(),
        };
        let (tx, _rx) = mpsc::channel(8);
        let (_, _, payload, failed) =
            execute_single_tool_call(call, &cfg, tx, Arc::new(AutoApproveGate)).await;
        assert!(failed);
        assert!(
            payload["error"]
                .as_str()
                .unwrap()
                .contains("not valid JSON")
        );
    }

    #[tokio::test]
    async fn execute_single_tool_call_rejection_path() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = empty_mcp_config("http://127.0.0.1:9");
        cfg.workspace_root = tmp.path().to_path_buf(); // fresh dir: no prior approvals
        let call = ahma_llm_monitor::client::ChatToolCall {
            id: "call_x".to_string(),
            name: "write_file".to_string(), // mutating → requires approval
            arguments: serde_json::json!({"path": "a"}),
            arguments_raw: "{}".to_string(),
        };
        let (tx, mut rx) = mpsc::channel(8);
        let (id, name, payload, failed) =
            execute_single_tool_call(call, &cfg, tx, Arc::new(RejectGate)).await;
        assert!(failed);
        assert_eq!(id, "call_x");
        assert_eq!(name, "write_file");
        assert!(payload["error"].as_str().unwrap().contains("rejected"));
        match rx.recv().await.unwrap() {
            AgentEvent::ToolCallFinished { result, failed, .. } => {
                assert!(failed);
                assert!(result.contains("rejected"), "{result}");
            }
            o => panic!("unexpected {o:?}"),
        }
    }

    #[tokio::test]
    async fn execute_single_tool_call_dispatch_error_is_reported() {
        // Port 1 refuses connections, so the local tool dispatch fails fast.
        let cfg = empty_mcp_config("http://127.0.0.1:1");
        let call = ahma_llm_monitor::client::ChatToolCall {
            id: "cerr".to_string(),
            name: "status".to_string(), // read-only → auto-approved
            arguments: serde_json::json!({}),
            arguments_raw: "{}".to_string(),
        };
        let (tx, mut rx) = mpsc::channel(8);
        let (id, name, payload, failed) =
            execute_single_tool_call(call, &cfg, tx, Arc::new(AutoApproveGate)).await;
        assert!(failed);
        assert_eq!(id, "cerr");
        assert_eq!(name, "status");
        assert!(payload["error"].as_str().unwrap().starts_with("Error:"));

        let mut saw_started = false;
        let mut saw_failed_finish = false;
        while let Ok(evt) = rx.try_recv() {
            match evt {
                AgentEvent::ToolCallStarted { .. } => saw_started = true,
                AgentEvent::ToolCallFinished { failed, .. } if failed => saw_failed_finish = true,
                _ => {}
            }
        }
        assert!(saw_started, "approved tool emits ToolCallStarted");
        assert!(
            saw_failed_finish,
            "dispatch error emits a failed ToolCallFinished"
        );
    }

    // ── execute_agent_turn branches ───────────────────────────────────────────

    #[tokio::test]
    async fn execute_agent_turn_mcp_content_completes() {
        let base = mock_post_json(serde_json::json!({
            "result": { "content": [{"type": "text", "text": "final answer"}] }
        }))
        .await;
        let cfg = cfg_session(&base);
        let client = LlmClient::new("mcp://lbl", "m", None);
        let (tx, mut rx) = mpsc::channel(16);
        let mut msg_json = vec![serde_json::json!({"role": "user", "content": "hi"})];
        let mut hints = TurnHints::default();
        let mut last_prompt_tokens: u32 = 0;

        let cont = execute_agent_turn(
            &client,
            &mut msg_json,
            &[],
            &Some(cfg),
            &tx,
            &[],
            &None,
            &mut hints,
            Arc::new(AutoApproveGate),
            &mut last_prompt_tokens,
        )
        .await;

        assert!(!cont, "no tool calls → turn signals completion");
        let last = msg_json.last().unwrap();
        assert_eq!(last["role"], "assistant");
        assert_eq!(last["content"], "final answer");
        match rx.recv().await.unwrap() {
            AgentEvent::Token(t) => assert_eq!(t, "final answer"),
            o => panic!("unexpected {o:?}"),
        }
        match rx.recv().await.unwrap() {
            AgentEvent::Done => {}
            o => panic!("unexpected {o:?}"),
        }
    }

    async fn run_sse_turn_without_mcp(
        body: String,
    ) -> (
        bool,
        Vec<serde_json::Value>,
        tokio::sync::mpsc::Receiver<AgentEvent>,
    ) {
        let router = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(move || {
                let body = body.clone();
                async move {
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(body)
                        .unwrap()
                }
            }),
        );
        let base = serve_router(router).await;
        let client = LlmClient::new(base, "m", None);
        let (tx, rx) = mpsc::channel(16);
        let mut msg_json = vec![serde_json::json!({"role": "user", "content": "go"})];
        let mut hints = TurnHints::default();
        let mut last_prompt_tokens: u32 = 0;

        let cont = execute_agent_turn(
            &client,
            &mut msg_json,
            &[],
            &None,
            &tx,
            &[],
            &None,
            &mut hints,
            Arc::new(AutoApproveGate),
            &mut last_prompt_tokens,
        )
        .await;
        (cont, msg_json, rx)
    }

    #[tokio::test]
    async fn execute_agent_turn_tools_without_mcp_errors() {
        // The tool-calling path streams now, so serve an SSE body that carries a
        // tool call (split id/name vs arguments across chunks, like real servers).
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"t\"}}]}}]}\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{}\"}}]}}]}\n",
            "data: [DONE]\n",
        )
        .to_string();
        let (cont, _, mut rx) = run_sse_turn_without_mcp(body).await;

        assert!(!cont);
        match rx.recv().await.unwrap() {
            AgentEvent::Error(e) => assert!(e.message.contains("MCP is not configured"), "{e}"),
            o => panic!("unexpected {o:?}"),
        }
    }

    async fn run_truncated_turn(
        first_sse_line: &'static str,
    ) -> (
        bool,
        Vec<serde_json::Value>,
        tokio::sync::mpsc::Receiver<AgentEvent>,
    ) {
        let body = format!(
            "{first_sse_line}\
             data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"length\"}}]}}\n\
             data: [DONE]\n"
        );
        run_sse_turn_without_mcp(body).await
    }

    #[tokio::test]
    async fn execute_agent_turn_length_truncated_requests_continuation() {
        // The classic small-model failure this fix targets: the model's
        // response is cut off by a length/context limit (finish_reason ==
        // "length"), with no tool calls. The turn must not treat that as a
        // final answer — it should surface it loudly and signal "loop again"
        // so the caller's existing turn loop drives one continuation.
        let (cont, msg_json, mut rx) = run_truncated_turn(
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial thin\"}}]}\n",
        )
        .await;

        assert!(cont, "a truncated response must signal 'loop again'");
        // The partial content was recorded as an assistant turn, followed by a
        // continuation request — never silently dropped or lost.
        assert_eq!(msg_json.len(), 3);
        assert_eq!(msg_json[1]["role"], "assistant");
        assert_eq!(msg_json[1]["content"], "partial thin");
        assert_eq!(msg_json[2]["role"], "user");
        assert!(
            msg_json[2]["content"].as_str().unwrap().contains("cut off"),
            "{msg_json:?}"
        );

        let mut saw_truncated = false;
        let mut saw_partial_token = false;
        while let Ok(evt) = rx.try_recv() {
            match evt {
                AgentEvent::Truncated { reason } => {
                    saw_truncated = true;
                    assert!(reason.contains("length"), "{reason}");
                }
                AgentEvent::Token(t) if t == "partial thin" => saw_partial_token = true,
                _ => {}
            }
        }
        assert!(saw_truncated, "truncation must be surfaced, never silent");
        assert!(
            saw_partial_token,
            "streamed content was already emitted during streaming"
        );
    }

    #[tokio::test]
    async fn execute_agent_turn_truncated_with_tool_calls_proceeds_with_warning_not_silent_loss() {
        // Rarer: cut off mid tool-call. Not auto-recoverable the same way, but
        // must still proceed with whatever was parsed rather than silently
        // discarding it — existing tool-call handling takes over normally.
        let (cont, msg_json, mut rx) = run_truncated_turn(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"t\",\"arguments\":\"{}\"}}]}}]}\n",
        )
        .await;

        assert!(!cont, "tool-call path took over, not the continuation path");
        let mut saw_mcp_not_configured_error = false;
        while let Ok(evt) = rx.try_recv() {
            if let AgentEvent::Error(e) = evt
                && e.message.contains("MCP is not configured")
            {
                saw_mcp_not_configured_error = true;
            }
        }
        assert!(saw_mcp_not_configured_error, "{msg_json:?}");
    }

    // ── maybe_compact_conversation ────────────────────────────────────────────

    /// A mock `/chat/completions` endpoint that always answers with a fixed
    /// non-streaming JSON completion, recording how many times it was called.
    async fn mock_chat_completions_json(
        content: &str,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> String {
        let content = content.to_string();
        let router = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(move || {
                let content = content.clone();
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "choices": [{"message": {"role": "assistant", "content": content}}]
                    }))
                }
            }),
        );
        serve_router(router).await
    }

    /// A long-ish conversation: system + pinned goal, then several
    /// user/assistant pairs — enough for compaction to have real middle
    /// content to work with once the head and recent tail are excluded.
    fn long_conversation() -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({"role": "system", "content": "sys"}),
            serde_json::json!({"role": "user", "content": "the original goal"}),
            serde_json::json!({"role": "user", "content": "step 1"}),
            serde_json::json!({"role": "assistant", "content": "did step 1"}),
            serde_json::json!({"role": "user", "content": "step 2"}),
            serde_json::json!({"role": "assistant", "content": "did step 2"}),
            serde_json::json!({"role": "user", "content": "step 3"}),
            serde_json::json!({"role": "assistant", "content": "did step 3"}),
            serde_json::json!({"role": "user", "content": "step 4 (recent)"}),
            serde_json::json!({"role": "assistant", "content": "did step 4 (recent)"}),
        ]
    }

    fn compact_test_setup(
        base: &str,
        context_length: Option<u32>,
    ) -> (LlmClient, McpChatConfig, Vec<serde_json::Value>) {
        let client = LlmClient::new(base, "m", None);
        let cfg = McpChatConfig {
            context_length,
            small_model_harness: true, // threshold 0.70
            ..empty_mcp_config(base)
        };
        (client, cfg, long_conversation())
    }

    #[tokio::test]
    async fn maybe_compact_conversation_below_threshold_is_a_noop() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let base = mock_chat_completions_json("MUST NOT BE USED", calls.clone()).await;
        let (client, cfg, mut msg_json) = compact_test_setup(&base, Some(10_000));
        let before = msg_json.clone();

        // 1_000 / 10_000 = 10% full, well under the 70% threshold.
        maybe_compact_conversation(&client, &mut msg_json, &cfg, 1_000).await;

        assert_eq!(msg_json, before, "must not touch history below threshold");
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "must not call the LLM at all below threshold"
        );
    }

    #[tokio::test]
    async fn maybe_compact_conversation_zero_usage_is_treated_as_unknown() {
        // No usage reported yet (0) must not be read as "0% full → always
        // trigger" — it means "we don't know yet", so skip.
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let base = mock_chat_completions_json("MUST NOT BE USED", calls.clone()).await;
        let (client, cfg, mut msg_json) = compact_test_setup(&base, Some(10_000));
        let before = msg_json.clone();

        maybe_compact_conversation(&client, &mut msg_json, &cfg, 0).await;

        assert_eq!(msg_json, before);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn maybe_compact_conversation_unknown_context_length_is_a_noop() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let base = mock_chat_completions_json("MUST NOT BE USED", calls.clone()).await;
        // unknown window → no denominator, no trigger
        let (client, cfg, mut msg_json) = compact_test_setup(&base, None);
        let before = msg_json.clone();

        maybe_compact_conversation(&client, &mut msg_json, &cfg, 999_999).await;

        assert_eq!(msg_json, before);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn maybe_compact_conversation_above_threshold_summarizes_and_preserves_head_and_tail() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let base = mock_chat_completions_json(
            "Goal: ship the feature\nPending todos: none",
            calls.clone(),
        )
        .await;
        let (client, cfg, mut msg_json) = compact_test_setup(&base, Some(10_000));
        let original_len = msg_json.len();

        // 8_000 / 10_000 = 80% full, over the 70% threshold.
        maybe_compact_conversation(&client, &mut msg_json, &cfg, 8_000).await;

        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the isolated compaction call must have been made exactly once"
        );
        assert!(
            msg_json.len() < original_len,
            "history must have shrunk: {msg_json:?}"
        );
        // System prompt and pinned goal survive untouched.
        assert_eq!(msg_json[0]["role"], "system");
        assert_eq!(msg_json[0]["content"], "sys");
        assert_eq!(msg_json[1]["role"], "user");
        assert_eq!(msg_json[1]["content"], "the original goal");
        // The most recent messages survive untouched, verbatim, in order.
        let tail: Vec<_> = msg_json[msg_json.len() - COMPACTION_KEEP_RECENT_MESSAGES..].to_vec();
        let expected_tail =
            &long_conversation()[long_conversation().len() - COMPACTION_KEEP_RECENT_MESSAGES..];
        assert_eq!(tail, expected_tail);
        // The compacted middle became one summary message carrying the
        // mock's returned content.
        let summary = &msg_json[2];
        assert_eq!(summary["role"], "user");
        assert!(
            summary["content"]
                .as_str()
                .unwrap()
                .contains("ship the feature"),
            "{summary:?}"
        );
    }

    #[tokio::test]
    async fn maybe_compact_conversation_llm_failure_leaves_history_untouched() {
        let router = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(|| async {
                (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom")
            }),
        );
        let base = serve_router(router).await;
        let (client, cfg, mut msg_json) = compact_test_setup(&base, Some(10_000));
        let before = msg_json.clone();

        // Must not panic, and must leave history exactly as it was —
        // trim_conversation (called right after, by the real turn loop)
        // remains the backstop.
        maybe_compact_conversation(&client, &mut msg_json, &cfg, 8_000).await;

        assert_eq!(
            msg_json, before,
            "a failed compaction call must not corrupt history"
        );
    }

    #[tokio::test]
    async fn maybe_compact_conversation_too_short_to_compact_is_a_noop() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let base = mock_chat_completions_json("MUST NOT BE USED", calls.clone()).await;
        let (client, cfg, _) = compact_test_setup(&base, Some(10_000));
        // Only the protected head plus a couple of recent messages — nothing
        // left in the "middle" once both are excluded.
        let mut msg_json = vec![
            serde_json::json!({"role": "system", "content": "sys"}),
            serde_json::json!({"role": "user", "content": "goal"}),
            serde_json::json!({"role": "assistant", "content": "a"}),
        ];
        let before = msg_json.clone();

        maybe_compact_conversation(&client, &mut msg_json, &cfg, 8_000).await;

        assert_eq!(msg_json, before);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn compaction_threshold_is_none_without_a_known_context_length() {
        assert_eq!(cfg_with(None, true).compaction_threshold(), None);
    }

    #[test]
    fn compaction_threshold_is_tighter_for_small_models() {
        let small = cfg_with(Some(8_192), true);
        let normal = cfg_with(Some(8_192), false);
        assert_eq!(
            small.compaction_threshold(),
            Some(SMALL_MODEL_COMPACTION_THRESHOLD)
        );
        assert_eq!(
            normal.compaction_threshold(),
            Some(DEFAULT_COMPACTION_THRESHOLD)
        );
        assert!(small.compaction_threshold() < normal.compaction_threshold());
    }

    // ── fetch_completion branches ─────────────────────────────────────────────

    async fn run_failing_completion(
        status: axum::http::StatusCode,
        body: &'static str,
        msgs: Vec<serde_json::Value>,
    ) -> tokio::sync::mpsc::Receiver<AgentEvent> {
        let router = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(move || async move { (status, body) }),
        );
        let base = serve_router(router).await;
        let client = LlmClient::new(base, "m", None);
        let (tx, rx) = mpsc::channel(16);
        let res = fetch_completion(
            &client,
            &msgs,
            &[],
            &None,
            &tx,
            &[ChatMessage::user("hi")],
            &None,
        )
        .await;
        assert!(res.is_none());
        rx
    }

    #[tokio::test]
    async fn fetch_completion_mcp_missing_config_errors() {
        let client = LlmClient::new("mcp://x", "m", None);
        let (tx, mut rx) = mpsc::channel(8);
        let res = fetch_completion(&client, &[], &[], &None, &tx, &[], &None).await;
        assert!(res.is_none());
        match rx.recv().await.unwrap() {
            AgentEvent::Error(e) => assert!(e.message.contains("MCP config missing"), "{e}"),
            o => panic!("unexpected {o:?}"),
        }
    }

    #[tokio::test]
    async fn fetch_completion_mcp_routes_completion() {
        let base = mock_post_json(serde_json::json!({
            "result": { "content": [{"type": "text", "text": "ROUTED"}] }
        }))
        .await;
        let cfg = cfg_session(&base);
        let client = LlmClient::new("mcp://lbl", "m", None);
        let (tx, _rx) = mpsc::channel(8);
        let msgs = vec![serde_json::json!({"role": "user", "content": "hi"})];
        let res = fetch_completion(
            &client,
            &msgs,
            &[],
            &Some(cfg),
            &tx,
            &[],
            &Some("sys".to_string()),
        )
        .await;
        let (resp, content_streamed) = res.expect("mcp routing returns a completion");
        assert_eq!(resp.content, "ROUTED");
        assert!(
            !content_streamed,
            "MCP sampling is not streamed; caller must emit the content"
        );
    }

    #[tokio::test]
    async fn fetch_completion_tool_unsupported_triggers_fallback() {
        let mut rx = run_failing_completion(
            axum::http::StatusCode::BAD_REQUEST,
            "tools are not supported by this model",
            vec![serde_json::json!({"role": "user", "content": "hi"})],
        )
        .await;
        // The fallback emits an explanatory error before re-dispatching as chat.
        match rx.recv().await.unwrap() {
            AgentEvent::Error(e) => assert!(e.message.contains("does not support tools"), "{e}"),
            o => panic!("unexpected {o:?}"),
        }
    }

    /// Once tools have worked in this run, the model supports them: a later
    /// rejection is reported as itself, never a silent fall back to plain chat
    /// that would rebuild the conversation without the run's tool calls and
    /// results.
    #[tokio::test]
    async fn no_fallback_to_plain_chat_after_tools_have_been_used() {
        let mut rx = run_failing_completion(
            axum::http::StatusCode::BAD_REQUEST,
            "tools are not supported by this model",
            vec![
                serde_json::json!({"role": "user", "content": "hi"}),
                serde_json::json!({"role": "assistant", "content": null, "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "status", "arguments": "{}"}}
                ]}),
                serde_json::json!({"role": "tool", "tool_call_id": "c1", "content": "ok"}),
            ],
        )
        .await;
        match rx.recv().await.unwrap() {
            AgentEvent::Error(e) => {
                assert!(!e.message.contains("Falling back"), "{e}");
                assert!(
                    e.message.contains("not supported"),
                    "the provider's own words: {e}"
                );
            }
            o => panic!("unexpected {o:?}"),
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv())
                .await
                .map_or(true, |m| m.is_none()),
            "no plain-chat task was started"
        );
    }

    #[tokio::test]
    async fn fetch_completion_other_error_no_fallback() {
        let mut rx = run_failing_completion(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "server exploded",
            vec![serde_json::json!({"role": "user", "content": "hi"})],
        )
        .await;
        match rx.recv().await.unwrap() {
            AgentEvent::Error(e) => {
                let first = e.message.lines().next().unwrap_or_default();
                assert!(
                    first.ends_with("had an internal error."),
                    "summary first (SPEC R-HTTP.3): {e}"
                );
                assert!(e.message.contains("500"), "raw error kept in details: {e}");
                assert!(e.transient, "a 5xx is the server's fault, worth a retry");
                assert!(
                    !e.message.contains("does not support tools"),
                    "no tool fallback for 500"
                );
            }
            o => panic!("unexpected {o:?}"),
        }
    }

    #[test]
    fn invalidate_cached_session_evicts_entry() {
        let key = (
            "http://127.0.0.1:9999/mcp".to_string(),
            PathBuf::from("/tmp/ws-evict"),
        );
        SESSION_CACHE
            .lock()
            .insert(key.clone(), "sess-old".to_string());
        invalidate_cached_session(&key.0, &key.1);
        assert!(SESSION_CACHE.lock().get(&key).is_none());
    }

    /// The failure a person actually hits most: the local model server is not
    /// running. The first line must say so plainly, and the TUI must learn it
    /// is worth retrying from a typed flag, not by reading the text.
    #[tokio::test]
    async fn fetch_completion_refused_local_server_is_transient_and_named() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let client = LlmClient::new(format!("http://localhost:{port}/v1"), "m", None);
        let (tx, mut rx) = mpsc::channel(16);
        let msgs = vec![serde_json::json!({"role": "user", "content": "hi"})];
        let res = fetch_completion(
            &client,
            &msgs,
            &[],
            &None,
            &tx,
            &[ChatMessage::user("hi")],
            &None,
        )
        .await;
        assert!(res.is_none());
        loop {
            match rx.recv().await.unwrap() {
                AgentEvent::Error(e) => {
                    assert_eq!(
                        e.message.lines().next().unwrap(),
                        format!("Couldn't reach your local model server at localhost:{port}.")
                    );
                    assert!(e.message.contains("\nDetails: "), "{e}");
                    assert!(e.transient);
                    break;
                }
                AgentEvent::Status { .. } => continue,
                o => panic!("unexpected {o:?}"),
            }
        }
    }
}
