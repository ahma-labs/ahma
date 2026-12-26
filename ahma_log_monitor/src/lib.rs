//! # Live Log Monitor
//!
//! Provides real-time monitoring of stdout/stderr streams from long-running processes.
//! When error or warning patterns are detected in the output, the monitor pushes
//! a context snapshot (recent stdout + stderr lines) to the AI client via MCP
//! progress notifications.
//!
//! ## Key Components
//!
//! - [`LogLevel`]: Standard Rust-style log levels (Error, Warn, Info, Debug, Trace).
//! - [`MonitorStream`]: Which stream(s) to monitor for trigger patterns.
//! - [`LogMonitorConfig`]: Configuration for a monitoring session.
//! - [`LogLevelDetector`]: Compiled regex patterns for detecting log levels in output lines.
//! - [`LogRingBuffer`]: Fixed-capacity ring buffers for recent stdout/stderr lines.
//! - [`LogMonitor`]: Orchestrator that ties detection, buffering, and rate-limiting together.
//!
//! ## Usage
//!
//! ```rust,no_run
//! use ahma_log_monitor::{LogMonitor, LogMonitorConfig, LogLevel, MonitorStream};
//!
//! let config = LogMonitorConfig {
//!     monitor_level: LogLevel::Error,
//!     monitor_stream: MonitorStream::Stderr,
//!     rate_limit_seconds: 60,
//! };
//! let mut monitor = LogMonitor::new(config);
//!
//! // Feed lines as they arrive from the process
//! if let Some(snapshot) = monitor.process_line("error[E0308]: mismatched types", true) {
//!     // snapshot contains the last 100 stdout + 100 stderr lines plus the trigger
//!     println!("Alert! {}", snapshot.trigger_line);
//! }
//! ```

use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt;
use std::sync::OnceLock;
use std::time::Instant;

use regex::{Regex, RegexSet};

/// Number of recent lines retained per stream for context snapshots.
/// This is a fixed constant, not user-configurable.
pub const LOG_CONTEXT_LINES: usize = 100;

/// Default rate limit between successive log alerts (seconds).
pub const DEFAULT_RATE_LIMIT_SECONDS: u64 = 60;

const REDACTION_PLACEHOLDER: &str = "[REDACTED]";

/// Names that say the value beside them is a secret, as a regex alternation.
/// One list for every rule that reads a name (`key = value`, a key in quotes,
/// a `--flag value`), so a name added here is known to all three.
const SECRET_NAMES: &str = "password|passwd|passphrase|secret|token|api[_-]?key|apikey|\
     access[_-]?key|private[_-]?key|secret[_-]?key|credentials?";

/// A value after a name: a quoted string, spaces included, or one word.
const VALUE: &str = r#"(?:"[^"]*"|'[^']*'|\S+)"#;

fn redaction_rules() -> &'static Vec<(Regex, &'static str)> {
    static RULES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    RULES.get_or_init(|| {
        let rule = |pattern: &str, replacement: &'static str| {
            let regex = Regex::new(pattern)
                .unwrap_or_else(|e| panic!("a redaction rule does not compile: {e}"));
            (regex, replacement)
        };
        vec![
            // A private key. The audit log flattens a value to one line, so
            // the whole block is on it; in multi-line output this removes the
            // BEGIN line only (see the note on `redact_sensitive_text`).
            rule(
                r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|$)",
                REDACTION_PLACEHOLDER,
            ),
            rule(
                r"(?i)\bAuthorization\b\s*:\s*\S+\s+\S+",
                "Authorization: [REDACTED]",
            ),
            rule(
                r"(?i)\bBearer\s+[A-Za-z0-9._+/=-]{8,}",
                "Bearer [REDACTED]",
            ),
            // A cookie header, up to the quote that closes it in a command.
            rule(
                r#"(?i)\b((?:Set-)?Cookie)\b\s*:\s*[^"'\r\n]*"#,
                "$1: [REDACTED]",
            ),
            // A name in quotes, which is how serialised JSON arguments carry
            // one: `"llm_api_key":"…"`, and `\"password\":\"…\"` when the JSON
            // is itself inside a JSON string. The `key = value` rule below
            // never matched these: a quote sits between the name and the
            // colon. A quoted value is taken whole, spaces included, and an
            // escaped quote does not end it, so the rule errs towards taking
            // too much.
            rule(
                &format!(
                    r#"(?i)(\\?["'])([a-z0-9_.-]*(?:{SECRET_NAMES}|authorization|cookie))\\?["']\s*[:=]\s*(?:\\?["'](?:\\.|[^"'\\])*["']?|[^\s,}}\]]+)"#
                ),
                "${1}${2}${1}:[REDACTED]",
            ),
            // `key = value` / `key: value` where the key *ends in* a
            // sensitive word. The optional `[a-z0-9_]*` prefix is what lets
            // env-var-style names like `ANTHROPIC_API_KEY=` or `MY_SECRET=`
            // match — a bare `\b(api_key)` never fires there because `_` is a
            // word character, so there is no boundary before `API` in
            // `ANTHROPIC_API_KEY`.
            rule(
                &format!(r"(?i)\b([a-z0-9_]*(?:{SECRET_NAMES}|_pat))\b\s*[:=]\s*{VALUE}"),
                "$1=[REDACTED]",
            ),
            // An upper-case name ending in `_KEY`, `_PAT` or `_CREDENTIALS`
            // that is assigned to: what an environment calls a secret
            // (`STRIPE_KEY=`). Upper case and `=` only, so `cache_key=` and
            // `primary_key: id` in ordinary output are left alone.
            rule(
                &format!(r"\b([A-Z][A-Z0-9_]*_(?:KEY|PAT|CREDENTIALS?))={VALUE}"),
                "$1=[REDACTED]",
            ),
            // `--password value`: a flag named for a secret, and its value as
            // the next word. A next word that is itself a flag is not a value
            // (`--no-token --verbose`), and `--password-stdin` and
            // `--token-file` are not such flags.
            rule(
                &format!(
                    r#"(?i)(^|\s)(--?[a-z0-9-]*(?:{SECRET_NAMES}))\s+(?:"[^"]*"|'[^']*'|[^\s-]\S*)"#
                ),
                "${1}${2} [REDACTED]",
            ),
            // `-u user:password` (curl, wget). All digits after the colon is
            // a uid:gid (`docker run -u 1000:1000`), not a password.
            rule(
                r#"(^|\s)(-u|--user)(\s+|=)([^\s:@"']+):[^\s"']*[^\s0-9"'][^\s"']*"#,
                "${1}${2}${3}${4}:[REDACTED]",
            ),
            // A password inside a URL: `scheme://user:password@host`. A user
            // name alone (`ssh://git@host`) is not one.
            rule(
                r"([a-zA-Z][a-zA-Z0-9+.-]*://[^\s/:@]+):[^\s/]+@",
                "${1}:[REDACTED]@",
            ),
            rule(r"\bAKIA[0-9A-Z]{16}\b", REDACTION_PLACEHOLDER),
            rule(r"\bgh[pousr]_[A-Za-z0-9]{20,}\b", REDACTION_PLACEHOLDER),
            // `sk-` provider keys. The inner class must include `-` and `_`
            // so modern segmented keys (`sk-ant-api03-…`, `sk-proj-…`) are
            // caught — the old `[A-Za-z0-9]` class stopped at the first `-`
            // and only ever redacted the 3-char `ant`/`proj` fragment.
            rule(r"\bsk-[A-Za-z0-9][A-Za-z0-9_-]{15,}", REDACTION_PLACEHOLDER),
            // A JSON Web Token: two base64url JSON objects and a signature.
            rule(
                r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}(?:\.[A-Za-z0-9_-]*)?",
                REDACTION_PLACEHOLDER,
            ),
            // Tokens other services issue with a prefix of their own: Slack,
            // GitLab, Google, GitHub fine-grained, Stripe, Hugging Face, npm,
            // Groq.
            rule(
                r"\b(?:xox[abeprs]-[A-Za-z0-9-]{10,}|glpat-[A-Za-z0-9_-]{20,}|AIza[0-9A-Za-z_-]{35,}|github_pat_[A-Za-z0-9_]{20,}|[sr]k_(?:live|test)_[A-Za-z0-9]{16,}|hf_[A-Za-z0-9]{30,}|npm_[A-Za-z0-9]{36,}|gsk_[A-Za-z0-9]{20,})",
                REDACTION_PLACEHOLDER,
            ),
        ]
    })
}

/// Prefilter over all redaction rules: one combined scan decides whether a
/// line needs redaction at all, so the common clean line costs a single
/// `RegexSet` pass and zero allocations.
fn redaction_prefilter() -> &'static RegexSet {
    static SET: OnceLock<RegexSet> = OnceLock::new();
    SET.get_or_init(|| {
        RegexSet::new(
            redaction_rules()
                .iter()
                .map(|(pattern, _)| pattern.as_str()),
        )
        .expect("redaction prefilter set must compile")
    })
}

/// Cow-returning core of [`redact_sensitive_line`]: borrows the input when no
/// rule matches, and only allocates when a replacement actually fires.
fn redact_line_cow(line: &str) -> Cow<'_, str> {
    if !redaction_prefilter().is_match(line) {
        return Cow::Borrowed(line);
    }
    // Something matched: run every rule in order (a rule's replacement text can
    // interact with later rules), allocating only when a rule rewrites.
    let mut redacted = Cow::Borrowed(line);
    for (pattern, replacement) in redaction_rules() {
        if let Cow::Owned(rewritten) = pattern.replace_all(&redacted, *replacement) {
            redacted = Cow::Owned(rewritten);
        }
    }
    redacted
}

/// Redact common secret/token patterns from a single output line.
pub fn redact_sensitive_line(line: &str) -> String {
    redact_line_cow(line).into_owned()
}

/// Redact common secret/token patterns from multi-line output.
///
/// Each line is redacted on its own, so a rule sees one line. A value that
/// spans lines is covered only on the line that names it: of a PEM private
/// key printed across lines, the `BEGIN` line is removed and the base64 lines
/// under it are not.
pub fn redact_sensitive_text(text: &str) -> String {
    text.split('\n')
        .map(redact_line_cow)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Text ahma did not write, made safe for one log line (root SPEC R-LOG.10):
/// on one line, through [`redact_sensitive_line`], then clipped to `max_chars`
/// characters with a note of how much was cut.
///
/// It is for text whose length and content are someone else's choice: a line
/// a worker printed where a frame was expected, the request line a sandboxed
/// command sent to the egress proxy, the body a remote server answered an
/// error with. Control characters, line breaks included, become spaces first,
/// because the redaction rules work on a line and a log entry must stay one
/// line. The text is redacted before it is clipped, so a secret cut in two by
/// the limit cannot leave its first half behind.
pub fn safe_log_text(raw: &str, max_chars: usize) -> String {
    let one_line: String = raw
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let redacted = redact_sensitive_line(&one_line);
    // Byte offset of the first character past the limit, if there is one.
    let cut = redacted.char_indices().nth(max_chars).map(|(at, _)| at);
    match cut {
        None => redacted,
        Some(cut) => {
            let dropped = redacted[cut..].chars().count();
            format!(
                "{}… [{dropped} more characters not shown]",
                &redacted[..cut]
            )
        }
    }
}

// ---------------------------------------------------------------------------
// LogLevel
// ---------------------------------------------------------------------------

/// Standard log severity levels, matching Rust's `tracing` / `log` conventions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    /// Only match error-level messages.
    Error,
    /// Match warn and error messages.
    Warn,
    /// Match info, warn, and error messages.
    Info,
    /// Match debug and above.
    Debug,
    /// Match everything (trace and above).
    Trace,
}

impl LogLevel {
    /// Returns `true` if `detected` is severe enough to trigger at this monitor level.
    ///
    /// A monitor set to `Warn` triggers on both `Warn` and `Error`.
    /// A monitor set to `Error` triggers only on `Error`.
    pub fn should_trigger(self, detected: LogLevel) -> bool {
        // Lower ordinal = more severe (Error < Warn < Info < Debug < Trace).
        detected <= self
    }
}

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LogLevel::Error => write!(f, "error"),
            LogLevel::Warn => write!(f, "warn"),
            LogLevel::Info => write!(f, "info"),
            LogLevel::Debug => write!(f, "debug"),
            LogLevel::Trace => write!(f, "trace"),
        }
    }
}

impl std::str::FromStr for LogLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "error" => Ok(LogLevel::Error),
            "warn" | "warning" => Ok(LogLevel::Warn),
            "info" => Ok(LogLevel::Info),
            "debug" => Ok(LogLevel::Debug),
            "trace" => Ok(LogLevel::Trace),
            other => Err(format!(
                "Unknown log level '{}'. Expected: error, warn, info, debug, trace",
                other
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// MonitorStream
// ---------------------------------------------------------------------------

/// Which output stream(s) to scan for log-level trigger patterns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum MonitorStream {
    /// Only scan stderr for triggers (default for most CLI tools).
    #[default]
    Stderr,
    /// Only scan stdout for triggers (e.g., Android logcat writes to stdout).
    Stdout,
    /// Scan both streams.
    Both,
}

impl fmt::Display for MonitorStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MonitorStream::Stderr => write!(f, "stderr"),
            MonitorStream::Stdout => write!(f, "stdout"),
            MonitorStream::Both => write!(f, "both"),
        }
    }
}

impl std::str::FromStr for MonitorStream {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "stderr" => Ok(MonitorStream::Stderr),
            "stdout" => Ok(MonitorStream::Stdout),
            "both" => Ok(MonitorStream::Both),
            other => Err(format!(
                "Unknown monitor stream '{}'. Expected: stderr, stdout, both",
                other
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// LogMonitorConfig
// ---------------------------------------------------------------------------

/// Configuration for a log monitoring session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogMonitorConfig {
    /// Minimum severity level that triggers an alert.
    pub monitor_level: LogLevel,
    /// Which stream(s) to scan for trigger patterns.
    pub monitor_stream: MonitorStream,
    /// Minimum seconds between successive alerts for the same operation.
    pub rate_limit_seconds: u64,
}

impl Default for LogMonitorConfig {
    fn default() -> Self {
        Self {
            monitor_level: LogLevel::Error,
            monitor_stream: MonitorStream::Stderr,
            rate_limit_seconds: DEFAULT_RATE_LIMIT_SECONDS,
        }
    }
}

// ---------------------------------------------------------------------------
// LogSnapshot
// ---------------------------------------------------------------------------

/// A point-in-time snapshot of recent output captured when a trigger fires.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogSnapshot {
    /// The line that triggered the alert.
    pub trigger_line: String,
    /// The detected severity of the trigger line.
    pub trigger_level: LogLevel,
    /// Whether the trigger came from stderr (`true`) or stdout (`false`).
    pub trigger_is_stderr: bool,
    /// Recent stdout lines (up to [`LOG_CONTEXT_LINES`]).
    pub stdout_context: Vec<String>,
    /// Recent stderr lines (up to [`LOG_CONTEXT_LINES`]).
    pub stderr_context: Vec<String>,
}

impl LogSnapshot {
    /// Format the snapshot as a multi-section string suitable for progress notification messages.
    pub fn format_for_notification(&self) -> String {
        let source = if self.trigger_is_stderr {
            "stderr"
        } else {
            "stdout"
        };

        let mut sections = Vec::new();

        sections.push(format!(
            "=== LOG ALERT ({}: {}) ===",
            self.trigger_level, source
        ));
        sections.push(format!(
            "Trigger: {}",
            redact_sensitive_line(&self.trigger_line)
        ));

        if !self.stderr_context.is_empty() {
            sections.push(format!(
                "\n--- stderr (last {} lines) ---",
                self.stderr_context.len()
            ));
            sections.push(
                self.stderr_context
                    .iter()
                    .map(|line| redact_sensitive_line(line))
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }

        if !self.stdout_context.is_empty() {
            sections.push(format!(
                "\n--- stdout (last {} lines) ---",
                self.stdout_context.len()
            ));
            sections.push(
                self.stdout_context
                    .iter()
                    .map(|line| redact_sensitive_line(line))
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }

        sections.join("\n")
    }
}

// ---------------------------------------------------------------------------
// LogRingBuffer
// ---------------------------------------------------------------------------

/// Fixed-capacity ring buffers for recent stdout and stderr lines.
///
/// Each buffer holds at most [`LOG_CONTEXT_LINES`] entries. Older lines are
/// evicted in FIFO order when the buffer is full.
#[derive(Debug, Clone)]
pub struct LogRingBuffer {
    stdout: VecDeque<String>,
    stderr: VecDeque<String>,
}

impl LogRingBuffer {
    /// Create a new empty ring buffer pair.
    pub fn new() -> Self {
        Self {
            stdout: VecDeque::with_capacity(LOG_CONTEXT_LINES),
            stderr: VecDeque::with_capacity(LOG_CONTEXT_LINES),
        }
    }

    /// Push a line to the stdout buffer.
    pub fn push_stdout(&mut self, line: String) {
        if self.stdout.len() >= LOG_CONTEXT_LINES {
            self.stdout.pop_front();
        }
        self.stdout.push_back(line);
    }

    /// Push a line to the stderr buffer.
    pub fn push_stderr(&mut self, line: String) {
        if self.stderr.len() >= LOG_CONTEXT_LINES {
            self.stderr.pop_front();
        }
        self.stderr.push_back(line);
    }

    /// Push a line to the appropriate buffer.
    pub fn push(&mut self, line: String, is_stderr: bool) {
        if is_stderr {
            self.push_stderr(line);
        } else {
            self.push_stdout(line);
        }
    }

    /// Take a snapshot of both buffers (clones the current contents).
    pub fn snapshot(
        &self,
        trigger_line: String,
        trigger_level: LogLevel,
        trigger_is_stderr: bool,
    ) -> LogSnapshot {
        LogSnapshot {
            trigger_line,
            trigger_level,
            trigger_is_stderr,
            stdout_context: self.stdout.iter().cloned().collect(),
            stderr_context: self.stderr.iter().cloned().collect(),
        }
    }

    /// Number of stdout lines currently buffered.
    pub fn stdout_len(&self) -> usize {
        self.stdout.len()
    }

    /// Number of stderr lines currently buffered.
    pub fn stderr_len(&self) -> usize {
        self.stderr.len()
    }

    /// Clear both buffers.
    pub fn clear(&mut self) {
        self.stdout.clear();
        self.stderr.clear();
    }
}

impl Default for LogRingBuffer {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// LogLevelDetector
// ---------------------------------------------------------------------------

/// Detects log severity levels in output lines using compiled regex patterns.
///
/// Patterns are grouped by severity. A line is tested against progressively less
/// severe pattern sets until a match is found or all sets are exhausted.
///
/// Pattern groups:
/// - **Error**: `error[E0308]:`, `[ERROR]`, `ERROR:`, `E/` (logcat), `FATAL`, `panic`, `panicked`
/// - **Warn**: `warning[...]:`, `[WARN]`, `[WARNING]`, `WARN:`, `WARNING:`, `W/` (logcat)
/// - **Info**: `[INFO]`, `INFO:`, `I/` (logcat)
/// - **Debug**: `[DEBUG]`, `DEBUG:`, `D/` (logcat)
/// - **Trace**: `[TRACE]`, `TRACE:`, `V/` (logcat — verbose)
pub struct LogLevelDetector {
    error_patterns: RegexSet,
    warn_patterns: RegexSet,
    info_patterns: RegexSet,
    debug_patterns: RegexSet,
    trace_patterns: RegexSet,
}

impl LogLevelDetector {
    /// Build a new detector with the default pattern sets.
    pub fn new() -> Self {
        let error_patterns = RegexSet::new([
            // Rust compiler errors: error[E0308]: ...
            r"(?i)^error(\[E\d+\])?:",
            // Bracketed log format: [ERROR] ...
            r"(?i)^\[ERROR\]",
            // Prefixed log format: ERROR: ...
            r"(?i)^ERROR:",
            // Android logcat: E/Tag: ...
            r"^E/",
            // Fatal errors
            r"(?i)^FATAL",
            // Rust panics
            r"(?i)^thread '.+' panicked",
            // Generic panic
            r"(?i)^panicked at",
        ])
        .expect("Error regex patterns must compile");

        let warn_patterns = RegexSet::new([
            // Rust compiler warnings: warning[unused]: ... or warning: ...
            r"(?i)^warning(\[.+\])?:",
            // Bracketed: [WARN] or [WARNING]
            r"(?i)^\[WARN(ING)?\]",
            // Prefixed: WARN: or WARNING:
            r"(?i)^WARN(ING)?:",
            // Android logcat: W/Tag: ...
            r"^W/",
        ])
        .expect("Warn regex patterns must compile");

        let info_patterns = RegexSet::new([
            r"(?i)^\[INFO\]",
            r"(?i)^INFO:",
            // Android logcat: I/Tag: ...
            r"^I/",
        ])
        .expect("Info regex patterns must compile");

        let debug_patterns = RegexSet::new([
            r"(?i)^\[DEBUG\]",
            r"(?i)^DEBUG:",
            // Android logcat: D/Tag: ...
            r"^D/",
        ])
        .expect("Debug regex patterns must compile");

        let trace_patterns = RegexSet::new([
            r"(?i)^\[TRACE\]",
            r"(?i)^TRACE:",
            // Android logcat verbose: V/Tag: ...
            r"^V/",
        ])
        .expect("Trace regex patterns must compile");

        Self {
            error_patterns,
            warn_patterns,
            info_patterns,
            debug_patterns,
            trace_patterns,
        }
    }

    /// Detect the log level of a line, if any recognized pattern matches.
    ///
    /// Returns the most severe matching level. Checks error first, then warn, etc.
    pub fn detect(&self, line: &str) -> Option<LogLevel> {
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            return None;
        }

        if self.error_patterns.is_match(trimmed) {
            return Some(LogLevel::Error);
        }
        if self.warn_patterns.is_match(trimmed) {
            return Some(LogLevel::Warn);
        }
        if self.info_patterns.is_match(trimmed) {
            return Some(LogLevel::Info);
        }
        if self.debug_patterns.is_match(trimmed) {
            return Some(LogLevel::Debug);
        }
        if self.trace_patterns.is_match(trimmed) {
            return Some(LogLevel::Trace);
        }
        None
    }
}

impl Default for LogLevelDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for LogLevelDetector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogLevelDetector")
            .field("error_patterns", &self.error_patterns.len())
            .field("warn_patterns", &self.warn_patterns.len())
            .field("info_patterns", &self.info_patterns.len())
            .field("debug_patterns", &self.debug_patterns.len())
            .field("trace_patterns", &self.trace_patterns.len())
            .finish()
    }
}

// ---------------------------------------------------------------------------
// LogMonitor
// ---------------------------------------------------------------------------

/// Orchestrates log-level detection, ring-buffer management, and rate limiting.
///
/// Feed output lines via [`LogMonitor::process_line`]. When a trigger fires (detected
/// level is severe enough AND rate limit has elapsed), a [`LogSnapshot`] is returned
/// containing recent context for both streams.
pub struct LogMonitor {
    config: LogMonitorConfig,
    buffer: LogRingBuffer,
    detector: LogLevelDetector,
    last_alert_time: Option<Instant>,
}

impl LogMonitor {
    /// Create a new monitor with the given configuration.
    pub fn new(config: LogMonitorConfig) -> Self {
        Self {
            config,
            buffer: LogRingBuffer::new(),
            detector: LogLevelDetector::new(),
            last_alert_time: None,
        }
    }

    /// Process a single output line from the monitored process.
    ///
    /// The line is always added to the ring buffer regardless of whether an alert fires.
    ///
    /// # Returns
    ///
    /// `Some(LogSnapshot)` if the line triggers an alert (severity meets threshold AND
    /// rate limit has elapsed), otherwise `None`.
    pub fn process_line(&mut self, line: &str, is_stderr: bool) -> Option<LogSnapshot> {
        // Always buffer the line first
        self.buffer.push(line.to_owned(), is_stderr);

        // Check if this stream is being monitored for triggers
        if !self.is_stream_monitored(is_stderr) {
            return None;
        }

        // Detect log level
        let detected_level = self.detector.detect(line)?;

        // Check if the detected level meets the configured threshold
        if !self.config.monitor_level.should_trigger(detected_level) {
            return None;
        }

        // Rate limiting
        if let Some(last) = self.last_alert_time
            && last.elapsed().as_secs() < self.config.rate_limit_seconds
        {
            return None;
        }

        // Fire the alert
        self.last_alert_time = Some(Instant::now());
        Some(
            self.buffer
                .snapshot(line.to_owned(), detected_level, is_stderr),
        )
    }

    /// Returns the current configuration.
    pub fn config(&self) -> &LogMonitorConfig {
        &self.config
    }

    /// Returns a reference to the ring buffer.
    pub fn buffer(&self) -> &LogRingBuffer {
        &self.buffer
    }

    /// Check whether the given stream is monitored for triggers.
    fn is_stream_monitored(&self, is_stderr: bool) -> bool {
        match self.config.monitor_stream {
            MonitorStream::Stderr => is_stderr,
            MonitorStream::Stdout => !is_stderr,
            MonitorStream::Both => true,
        }
    }

    /// Manually reset the rate limiter (useful for testing).
    #[cfg(test)]
    pub fn reset_rate_limit(&mut self) {
        self.last_alert_time = None;
    }
}

impl fmt::Debug for LogMonitor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogMonitor")
            .field("config", &self.config)
            .field("buffer_stdout_len", &self.buffer.stdout_len())
            .field("buffer_stderr_len", &self.buffer.stderr_len())
            .field("last_alert_time", &self.last_alert_time)
            .finish()
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // LogLevel tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_log_level_ordering() {
        assert!(LogLevel::Error < LogLevel::Warn);
        assert!(LogLevel::Warn < LogLevel::Info);
        assert!(LogLevel::Info < LogLevel::Debug);
        assert!(LogLevel::Debug < LogLevel::Trace);
    }

    #[test]
    fn test_log_level_should_trigger() {
        // Error monitor: only triggers on Error
        assert!(LogLevel::Error.should_trigger(LogLevel::Error));
        assert!(!LogLevel::Error.should_trigger(LogLevel::Warn));
        assert!(!LogLevel::Error.should_trigger(LogLevel::Info));

        // Warn monitor: triggers on Error and Warn
        assert!(LogLevel::Warn.should_trigger(LogLevel::Error));
        assert!(LogLevel::Warn.should_trigger(LogLevel::Warn));
        assert!(!LogLevel::Warn.should_trigger(LogLevel::Info));

        // Trace monitor: triggers on everything
        assert!(LogLevel::Trace.should_trigger(LogLevel::Error));
        assert!(LogLevel::Trace.should_trigger(LogLevel::Warn));
        assert!(LogLevel::Trace.should_trigger(LogLevel::Info));
        assert!(LogLevel::Trace.should_trigger(LogLevel::Debug));
        assert!(LogLevel::Trace.should_trigger(LogLevel::Trace));
    }

    #[test]
    fn test_log_level_display_and_parse() {
        for level in [
            LogLevel::Error,
            LogLevel::Warn,
            LogLevel::Info,
            LogLevel::Debug,
            LogLevel::Trace,
        ] {
            let s = level.to_string();
            let parsed: LogLevel = s.parse().unwrap();
            assert_eq!(parsed, level);
        }
        // "warning" alias
        assert_eq!("warning".parse::<LogLevel>().unwrap(), LogLevel::Warn);
        // unknown
        assert!("unknown".parse::<LogLevel>().is_err());
    }

    // -----------------------------------------------------------------------
    // MonitorStream tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_monitor_stream_default() {
        assert_eq!(MonitorStream::default(), MonitorStream::Stderr);
    }

    #[test]
    fn test_monitor_stream_parse() {
        assert_eq!(
            "stderr".parse::<MonitorStream>().unwrap(),
            MonitorStream::Stderr
        );
        assert_eq!(
            "stdout".parse::<MonitorStream>().unwrap(),
            MonitorStream::Stdout
        );
        assert_eq!(
            "both".parse::<MonitorStream>().unwrap(),
            MonitorStream::Both
        );
        assert!("invalid".parse::<MonitorStream>().is_err());
    }

    // -----------------------------------------------------------------------
    // LogRingBuffer tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_ring_buffer_empty() {
        let buf = LogRingBuffer::new();
        assert_eq!(buf.stdout_len(), 0);
        assert_eq!(buf.stderr_len(), 0);
        let snap = buf.snapshot("trigger".into(), LogLevel::Error, true);
        assert!(snap.stdout_context.is_empty());
        assert!(snap.stderr_context.is_empty());
    }

    #[test]
    fn test_ring_buffer_push_and_snapshot() {
        let mut buf = LogRingBuffer::new();
        buf.push_stdout("line1".into());
        buf.push_stdout("line2".into());
        buf.push_stderr("err1".into());
        assert_eq!(buf.stdout_len(), 2);
        assert_eq!(buf.stderr_len(), 1);

        let snap = buf.snapshot("trigger".into(), LogLevel::Error, true);
        assert_eq!(snap.stdout_context, vec!["line1", "line2"]);
        assert_eq!(snap.stderr_context, vec!["err1"]);
        assert_eq!(snap.trigger_line, "trigger");
    }

    #[test]
    fn test_ring_buffer_capacity_eviction() {
        let mut buf = LogRingBuffer::new();
        for i in 0..150 {
            buf.push_stdout(format!("line{}", i));
        }
        assert_eq!(buf.stdout_len(), LOG_CONTEXT_LINES);
        let snap = buf.snapshot("trigger".into(), LogLevel::Error, false);
        // Should contain lines 50-149 (the most recent 100)
        assert_eq!(snap.stdout_context.first().unwrap(), "line50");
        assert_eq!(snap.stdout_context.last().unwrap(), "line149");
    }

    #[test]
    fn test_ring_buffer_push_dispatches_by_stream() {
        let mut buf = LogRingBuffer::new();
        buf.push("stderr_line".into(), true);
        buf.push("stdout_line".into(), false);
        assert_eq!(buf.stdout_len(), 1);
        assert_eq!(buf.stderr_len(), 1);
    }

    #[test]
    fn test_ring_buffer_clear() {
        let mut buf = LogRingBuffer::new();
        buf.push_stdout("a".into());
        buf.push_stderr("b".into());
        buf.clear();
        assert_eq!(buf.stdout_len(), 0);
        assert_eq!(buf.stderr_len(), 0);
    }

    // -----------------------------------------------------------------------
    // LogLevelDetector tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_detect_rust_compiler_errors() {
        let det = LogLevelDetector::new();
        assert_eq!(
            det.detect("error[E0308]: mismatched types"),
            Some(LogLevel::Error)
        );
        assert_eq!(
            det.detect("error: could not compile `myproject`"),
            Some(LogLevel::Error)
        );
    }

    #[test]
    fn test_detect_rust_compiler_warnings() {
        let det = LogLevelDetector::new();
        assert_eq!(
            det.detect("warning: unused variable: `x`"),
            Some(LogLevel::Warn)
        );
        assert_eq!(
            det.detect("warning[unused]: unused import"),
            Some(LogLevel::Warn)
        );
    }

    #[test]
    fn test_detect_bracketed_format() {
        let det = LogLevelDetector::new();
        assert_eq!(det.detect("[ERROR] something bad"), Some(LogLevel::Error));
        assert_eq!(det.detect("[WARN] something iffy"), Some(LogLevel::Warn));
        assert_eq!(det.detect("[WARNING] something iffy"), Some(LogLevel::Warn));
        assert_eq!(det.detect("[INFO] something normal"), Some(LogLevel::Info));
        assert_eq!(det.detect("[DEBUG] detailed info"), Some(LogLevel::Debug));
        assert_eq!(det.detect("[TRACE] very detailed"), Some(LogLevel::Trace));
    }

    #[test]
    fn test_detect_prefixed_format() {
        let det = LogLevelDetector::new();
        assert_eq!(det.detect("ERROR: disk full"), Some(LogLevel::Error));
        assert_eq!(det.detect("WARN: low memory"), Some(LogLevel::Warn));
        assert_eq!(det.detect("WARNING: low memory"), Some(LogLevel::Warn));
        assert_eq!(det.detect("INFO: started"), Some(LogLevel::Info));
        assert_eq!(det.detect("DEBUG: checking"), Some(LogLevel::Debug));
        assert_eq!(det.detect("TRACE: entering fn"), Some(LogLevel::Trace));
    }

    #[test]
    fn test_detect_android_logcat() {
        let det = LogLevelDetector::new();
        assert_eq!(
            det.detect("E/ActivityManager: Process crashed"),
            Some(LogLevel::Error)
        );
        assert_eq!(det.detect("W/System: Slow operation"), Some(LogLevel::Warn));
        assert_eq!(
            det.detect("I/ActivityManager: Displayed activity"),
            Some(LogLevel::Info)
        );
        assert_eq!(
            det.detect("D/dalvikvm: GC_CONCURRENT"),
            Some(LogLevel::Debug)
        );
        assert_eq!(
            det.detect("V/SomeTag: verbose output"),
            Some(LogLevel::Trace)
        );
    }

    #[test]
    fn test_detect_panic() {
        let det = LogLevelDetector::new();
        assert_eq!(
            det.detect("thread 'main' panicked at 'assertion failed'"),
            Some(LogLevel::Error)
        );
        assert_eq!(
            det.detect("panicked at 'index out of bounds'"),
            Some(LogLevel::Error)
        );
        assert_eq!(det.detect("FATAL: cannot continue"), Some(LogLevel::Error));
    }

    #[test]
    fn test_detect_case_insensitive() {
        let det = LogLevelDetector::new();
        assert_eq!(det.detect("Error: something"), Some(LogLevel::Error));
        assert_eq!(det.detect("ERROR: something"), Some(LogLevel::Error));
        assert_eq!(det.detect("Warning: something"), Some(LogLevel::Warn));
    }

    #[test]
    fn test_detect_no_match() {
        let det = LogLevelDetector::new();
        assert_eq!(det.detect(""), None);
        assert_eq!(det.detect("   "), None);
        assert_eq!(det.detect("Compiling myproject v0.1.0"), None);
        assert_eq!(det.detect("Finished dev [unoptimized + debuginfo]"), None);
        assert_eq!(det.detect("Running `target/debug/myproject`"), None);
    }

    #[test]
    fn test_detect_false_positive_avoidance() {
        let det = LogLevelDetector::new();
        // "0 errors" should NOT match — it doesn't start with "error"
        assert_eq!(det.detect("0 errors, 0 warnings"), None);
        // "error_count = 0" — doesn't match "error:" pattern
        assert_eq!(det.detect("error_count = 0"), None);
        // Midline "error" without the right prefix — no match
        assert_eq!(det.detect("found 0 error(s) in code"), None);
    }

    #[test]
    fn test_detect_leading_whitespace() {
        let det = LogLevelDetector::new();
        // Lines with leading whitespace should still match after trimming
        assert_eq!(det.detect("  error: something"), Some(LogLevel::Error));
        assert_eq!(det.detect("\t[WARN] something"), Some(LogLevel::Warn));
    }

    // -----------------------------------------------------------------------
    // LogMonitor tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_monitor_triggers_on_error() {
        let config = LogMonitorConfig {
            monitor_level: LogLevel::Error,
            monitor_stream: MonitorStream::Stderr,
            rate_limit_seconds: 0, // No rate limiting for test
        };
        let mut monitor = LogMonitor::new(config);

        // Non-error line: no trigger
        assert!(monitor.process_line("Compiling myproject", true).is_none());

        // Error line on stderr: triggers
        let snap = monitor
            .process_line("error[E0308]: mismatched types", true)
            .expect("should trigger");
        assert_eq!(snap.trigger_level, LogLevel::Error);
        assert!(snap.trigger_is_stderr);
    }

    #[test]
    fn test_monitor_warns_at_error_level_no_trigger() {
        let config = LogMonitorConfig {
            monitor_level: LogLevel::Error,
            monitor_stream: MonitorStream::Stderr,
            rate_limit_seconds: 0,
        };
        let mut monitor = LogMonitor::new(config);

        // Warning on error-level monitor: no trigger
        assert!(
            monitor
                .process_line("warning: unused variable", true)
                .is_none()
        );
    }

    #[test]
    fn test_monitor_warns_at_warn_level_triggers() {
        let config = LogMonitorConfig {
            monitor_level: LogLevel::Warn,
            monitor_stream: MonitorStream::Stderr,
            rate_limit_seconds: 0,
        };
        let mut monitor = LogMonitor::new(config);

        let snap = monitor
            .process_line("warning: unused variable", true)
            .expect("should trigger");
        assert_eq!(snap.trigger_level, LogLevel::Warn);
    }

    #[test]
    fn test_monitor_stream_filter_stderr_only() {
        let config = LogMonitorConfig {
            monitor_level: LogLevel::Error,
            monitor_stream: MonitorStream::Stderr,
            rate_limit_seconds: 0,
        };
        let mut monitor = LogMonitor::new(config);

        // Error on stdout: not monitored
        assert!(
            monitor
                .process_line("error: something bad", false)
                .is_none()
        );

        // Error on stderr: monitored
        assert!(monitor.process_line("error: something bad", true).is_some());
    }

    #[test]
    fn test_monitor_stream_filter_stdout_only() {
        let config = LogMonitorConfig {
            monitor_level: LogLevel::Error,
            monitor_stream: MonitorStream::Stdout,
            rate_limit_seconds: 0,
        };
        let mut monitor = LogMonitor::new(config);

        // Error on stderr: not monitored
        assert!(monitor.process_line("error: something bad", true).is_none());

        // Error on stdout: monitored
        assert!(
            monitor
                .process_line("error: something bad", false)
                .is_some()
        );
    }

    #[test]
    fn test_monitor_stream_filter_both() {
        let config = LogMonitorConfig {
            monitor_level: LogLevel::Error,
            monitor_stream: MonitorStream::Both,
            rate_limit_seconds: 0,
        };
        let mut monitor = LogMonitor::new(config);

        assert!(monitor.process_line("error: from stderr", true).is_some());
        // Reset rate limit for next check
        monitor.reset_rate_limit();
        assert!(monitor.process_line("error: from stdout", false).is_some());
    }

    #[test]
    fn test_monitor_rate_limiting() {
        let config = LogMonitorConfig {
            monitor_level: LogLevel::Error,
            monitor_stream: MonitorStream::Stderr,
            rate_limit_seconds: 3600, // 1 hour — effectively infinite for this test
        };
        let mut monitor = LogMonitor::new(config);

        // First error: triggers
        assert!(monitor.process_line("error: first", true).is_some());

        // Second error within rate limit: suppressed
        assert!(monitor.process_line("error: second", true).is_none());

        // Third error within rate limit: still suppressed
        assert!(monitor.process_line("error: third", true).is_none());
    }

    #[test]
    fn test_monitor_buffers_even_when_not_triggering() {
        let config = LogMonitorConfig {
            monitor_level: LogLevel::Error,
            monitor_stream: MonitorStream::Stderr,
            rate_limit_seconds: 0,
        };
        let mut monitor = LogMonitor::new(config);

        // Non-error lines are still buffered
        for i in 0..5 {
            monitor.process_line(&format!("info line {}", i), false);
            monitor.process_line(&format!("stderr line {}", i), true);
        }

        assert_eq!(monitor.buffer().stdout_len(), 5);
        assert_eq!(monitor.buffer().stderr_len(), 5);

        // When an error triggers, the context includes all buffered lines
        let snap = monitor
            .process_line("error: kaboom", true)
            .expect("should trigger");
        assert_eq!(snap.stdout_context.len(), 5);
        // 5 previous stderr lines + the trigger line itself
        assert_eq!(snap.stderr_context.len(), 6);
    }

    #[test]
    fn test_monitor_snapshot_context() {
        let config = LogMonitorConfig {
            monitor_level: LogLevel::Error,
            monitor_stream: MonitorStream::Stderr,
            rate_limit_seconds: 0,
        };
        let mut monitor = LogMonitor::new(config);

        // Fill context
        for i in 0..3 {
            monitor.process_line(&format!("stdout_{}", i), false);
            monitor.process_line(&format!("stderr_{}", i), true);
        }

        let snap = monitor
            .process_line("error: the problem", true)
            .expect("should trigger");

        assert_eq!(snap.trigger_line, "error: the problem");
        assert_eq!(snap.trigger_level, LogLevel::Error);
        assert!(snap.trigger_is_stderr);
        assert_eq!(
            snap.stdout_context,
            vec!["stdout_0", "stdout_1", "stdout_2"]
        );
        // stderr has the 3 previous lines + the trigger line
        assert_eq!(
            snap.stderr_context,
            vec!["stderr_0", "stderr_1", "stderr_2", "error: the problem"]
        );
    }

    // -----------------------------------------------------------------------
    // LogSnapshot formatting tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_snapshot_format_for_notification() {
        let snap = LogSnapshot {
            trigger_line: "error: test failure".into(),
            trigger_level: LogLevel::Error,
            trigger_is_stderr: true,
            stdout_context: vec!["Compiling...".into(), "Running tests...".into()],
            stderr_context: vec!["error: test failure".into()],
        };

        let formatted = snap.format_for_notification();
        assert!(formatted.contains("LOG ALERT (error: stderr)"));
        assert!(formatted.contains("Trigger: error: test failure"));
        assert!(formatted.contains("stderr (last 1 lines)"));
        assert!(formatted.contains("stdout (last 2 lines)"));
    }

    #[test]
    fn test_redact_sensitive_line() {
        let line = "Authorization: Bearer abcdef1234567890 token=supersecret sk-1234567890ABCDEF";
        let redacted = redact_sensitive_line(line);
        assert!(!redacted.contains("abcdef1234567890"));
        assert!(!redacted.contains("supersecret"));
        assert!(!redacted.contains("sk-1234567890ABCDEF"));
        assert!(redacted.contains("Authorization: [REDACTED]"));
        assert!(redacted.contains("token=[REDACTED]"));
    }

    #[test]
    fn test_redact_sensitive_text() {
        let text = "line1 token=secret1\nline2 token=secret2";
        let redacted = redact_sensitive_text(text);
        assert!(!redacted.contains("secret1"));
        assert!(!redacted.contains("secret2"));
        assert_eq!(redacted.lines().count(), 2);
    }

    #[test]
    fn test_redact_env_var_style_secret_keys() {
        // Regression: env-var-style names end in a sensitive word but are
        // preceded by a word character (`_`), so the old `\b(api_key)` rule
        // never fired. These are the formats this tool most needs to redact.
        for (line, secret) in [
            (
                "ANTHROPIC_API_KEY=sk-ant-api03-abcdefABCDEF0123456789",
                "sk-ant-api03",
            ),
            ("OPENAI_API_KEY=sk-proj-abcdefABCDEF0123456789", "sk-proj"),
            ("MY_SECRET=supersecretvalue123", "supersecretvalue123"),
            (
                "AWS_SECRET_ACCESS_KEY: wJalrXUtnFEMI0K7MDENGbPxRfiCY",
                "wJalrXUtnFEMI0K7MDENGbPxRfiCY",
            ),
        ] {
            // A failure names the case by its key, not by what should have
            // been hidden: a test's output is a log too.
            let key = line.split(['=', ':']).next().unwrap_or_default();
            let redacted = redact_sensitive_line(line);
            assert!(
                !redacted.contains(secret),
                "the value of `{key}` was not redacted"
            );
            assert!(
                redacted.contains("[REDACTED]"),
                "no redaction marker for `{key}`"
            );
        }
    }

    #[test]
    fn test_redact_segmented_sk_keys() {
        // Regression: modern `sk-ant-…`/`sk-proj-…` keys contain hyphens; the
        // old `[A-Za-z0-9]` class stopped at the first `-`.
        for key in [
            "sk-ant-api03-abcdefABCDEF0123456789ghijkl",
            "sk-proj-abcdefABCDEF0123456789ghijkl",
        ] {
            let redacted = redact_sensitive_line(&format!("using key {key} now"));
            assert!(
                !redacted.contains(key),
                "expected `{key}` redacted, got `{redacted}`"
            );
        }
    }

    #[test]
    fn test_redaction_does_not_overmatch_benign_identifiers() {
        // `tokenizer` contains `token` but is not a secret assignment.
        let line = "tokenizer=gpt2 model=large";
        let redacted = redact_sensitive_line(line);
        assert_eq!(redacted, line, "benign identifier must not be redacted");
    }

    /// A value that no rule should let through, in each shape a command
    /// line, a tool's JSON arguments or a program's output carries one.
    /// Fixtures are assembled here so that no line of this file is itself a
    /// token a secret scanner would stop. A failure names the case, never the
    /// value: a test's output is a log too.
    #[test]
    fn a_secret_is_redacted_in_every_shape_it_arrives_in() {
        let jwt = [
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
            "eyJzdWIiOiJDQU5BUllqd3QwMDAwMDAwMCJ9",
            "CANARYjwtsig0123456789abcdef",
        ]
        .join(".");
        let cases: Vec<(&str, String, Vec<String>)> = vec![
            // A key in quotes, as serialised JSON arguments have it.
            (
                "json key",
                r#"{"llm_api_key":"CANARYq1value","model":"m"}"#.into(),
                vec!["CANARYq1value".into()],
            ),
            (
                "json key, value with spaces",
                r#"{"password": "CANARYq2 two words", "user": "u"}"#.into(),
                vec!["CANARYq2".into(), "two words".into()],
            ),
            (
                "single-quoted key",
                "{'token': 'CANARYq3value'}".into(),
                vec!["CANARYq3value".into()],
            ),
            (
                "json inside a json string",
                r#"{"command":"curl -d '{\"password\":\"CANARYq4value\"}' https://example.com"}"#
                    .into(),
                vec!["CANARYq4value".into()],
            ),
            (
                "json authorization that is not Bearer",
                r#"{"Authorization":"Basic CANARYq5dXNlcjpw"}"#.into(),
                vec!["CANARYq5dXNlcjpw".into()],
            ),
            (
                "json key with a number",
                r#"{"secret": 90210902109021}"#.into(),
                vec!["90210902109021".into()],
            ),
            (
                "quoted value with spaces",
                r#"password="CANARYq6 two words" next"#.into(),
                vec!["CANARYq6".into(), "two words".into()],
            ),
            // A flag and its value as two words.
            (
                "--password value",
                "mysql --password CANARYf1value -h db".into(),
                vec!["CANARYf1value".into()],
            ),
            (
                "--api-key value",
                "tool --api-key CANARYf2value run".into(),
                vec!["CANARYf2value".into()],
            ),
            (
                "--token value",
                "deploy --token CANARYf3value".into(),
                vec!["CANARYf3value".into()],
            ),
            (
                "-u user:password",
                "curl -u alice:CANARYf4value https://example.com".into(),
                vec!["CANARYf4value".into()],
            ),
            (
                "--user user:password",
                "curl --user alice:CANARYf5value https://example.com".into(),
                vec!["CANARYf5value".into()],
            ),
            // A password inside a URL.
            (
                "url userinfo",
                "git clone https://alice:CANARYu1value@example.com/repo.git".into(),
                vec!["CANARYu1value".into()],
            ),
            (
                "database url",
                "DATABASE_URL=postgres://app:CANARYu2value@db.internal:5432/app".into(),
                vec!["CANARYu2value".into()],
            ),
            // Cookies.
            (
                "cookie header in a command",
                r#"curl -H "Cookie: session=CANARYh1value; theme=CANARYh1other" https://example.com"#
                    .into(),
                vec!["CANARYh1value".into(), "CANARYh1other".into()],
            ),
            (
                "set-cookie header",
                "Set-Cookie: sid=CANARYh2value; Path=/; HttpOnly".into(),
                vec!["CANARYh2value".into()],
            ),
            // Tokens known by their own shape.
            ("jwt", format!("id_token is {jwt} ok"), vec![jwt.clone()]),
            (
                "slack token",
                format!("using {}{} now", "xox", "b-CANARY0123456789-abcdefghij"),
                vec!["CANARY0123456789-abcdefghij".into()],
            ),
            (
                "gitlab token",
                format!("using {}{} now", "glp", "at-CANARY0123456789abcdefgh"),
                vec!["CANARY0123456789abcdefgh".into()],
            ),
            (
                "google api key",
                format!(
                    "https://maps.example/api?key={}{}",
                    "AI", "zaCANARY0123456789abcdefghijklmnopqrstu"
                ),
                vec!["CANARY0123456789abcdefghijklmnopqrstu".into()],
            ),
            (
                "github fine-grained token",
                format!("using {}{} now", "github_", "pat_CANARY0123456789abcdefghij"),
                vec!["CANARY0123456789abcdefghij".into()],
            ),
            (
                "stripe key",
                format!("using {}{} now", "sk_", "live_CANARY0123456789abcdef"),
                vec!["CANARY0123456789abcdef".into()],
            ),
            // Names an environment gives a secret that end in none of the
            // words the first rule knew.
            (
                "secret key",
                "AWS_SECRET_KEY=CANARYk1value".into(),
                vec!["CANARYk1value".into()],
            ),
            (
                "private key",
                "SSH_PRIVATE_KEY=CANARYk2value".into(),
                vec!["CANARYk2value".into()],
            ),
            (
                "personal access token",
                "GH_PAT=CANARYk3value".into(),
                vec!["CANARYk3value".into()],
            ),
            (
                "credentials",
                "DB_CREDENTIALS=CANARYk4value".into(),
                vec!["CANARYk4value".into()],
            ),
            (
                "passphrase",
                "GPG_PASSPHRASE=CANARYk5value".into(),
                vec!["CANARYk5value".into()],
            ),
            (
                "an upper-case name ending in KEY",
                "STRIPE_KEY=CANARYk6value cargo run".into(),
                vec!["CANARYk6value".into()],
            ),
            // A private key, flattened to one line as the audit log has it.
            (
                "pem block on one line",
                "-----BEGIN OPENSSH PRIVATE KEY----- CANARYp1line CANARYp1more \
                 -----END OPENSSH PRIVATE KEY----- after"
                    .into(),
                vec!["CANARYp1line".into(), "CANARYp1more".into()],
            ),
        ];
        // Every case is tried, so one failure names all that are open.
        let mut open = Vec::new();
        for (case, line, secrets) in &cases {
            let redacted = redact_sensitive_line(line);
            let left = secrets
                .iter()
                .any(|secret| redacted.contains(secret.as_str()));
            if left || !redacted.contains("[REDACTED]") {
                open.push(*case);
            }
        }
        assert!(open.is_empty(), "not redacted: {open:?}");
    }

    /// What is beside a secret stays: the record is still useful, and one
    /// redaction does not swallow the rest of the line.
    #[test]
    fn what_is_beside_a_secret_is_kept() {
        for (line, kept) in [
            (
                r#"{"llm_api_key":"CANARYvalue","model":"m1"}"#,
                r#""model":"m1""#,
            ),
            (
                r#"{"llm_api_key":"CANARYvalue","model":"m1"}"#,
                "llm_api_key",
            ),
            ("mysql --password CANARYvalue -h db1", "-h db1"),
            ("mysql --password CANARYvalue -h db1", "--password"),
            (
                "git clone https://alice:CANARYvalue@example.com/repo.git",
                "https://alice:",
            ),
            (
                "git clone https://alice:CANARYvalue@example.com/repo.git",
                "@example.com/repo.git",
            ),
            (
                r#"curl -H "Cookie: s=CANARYvalue" https://example.com/path"#,
                "https://example.com/path",
            ),
            ("curl -u alice:CANARYvalue https://example.com", "-u alice:"),
            ("STRIPE_KEY=CANARYvalue cargo run", "cargo run"),
            (
                "-----BEGIN RSA PRIVATE KEY----- CANARYvalue -----END RSA PRIVATE KEY----- after",
                "after",
            ),
        ] {
            let redacted = redact_sensitive_line(line);
            assert!(!redacted.contains("CANARYvalue"), "{redacted}");
            assert!(redacted.contains(kept), "`{kept}` is kept: {redacted}");
        }
    }

    /// Lines that hold no secret come back as they went in. Each is a shape
    /// one of the rules could be widened into by mistake.
    #[test]
    fn a_line_with_no_secret_is_not_touched() {
        for line in [
            "tokenizer=gpt2 model=large",
            "llm --max-tokens 100 --temperature 0",
            r#"{"input_tokens": 1500, "output_tokens": 20}"#,
            r#"{"path":"/work/x","count":3}"#,
            "git push -u origin main",
            "docker run -u 1000:1000 image",
            "sort -u file.txt",
            "git clone ssh://git@github.com/org/repo.git",
            "curl https://example.com/path?page=2",
            "curl http://localhost:8080/a@b",
            "docker login --password-stdin",
            "tool --token-file /run/secrets/t",
            "tool --no-token --verbose",
            "primary_key: id",
            "cache_key=abc123",
            "alice@example.com: permission denied",
            "Compiling secretary v1.0.0",
            "-----BEGIN CERTIFICATE-----",
            "error[E0425]: cannot find value `key` in this scope",
        ] {
            assert_eq!(redact_sensitive_line(line), line);
        }
    }

    #[test]
    fn test_snapshot_format_redacts_secrets() {
        let snap = LogSnapshot {
            trigger_line: "error: token=abc123def456".into(),
            trigger_level: LogLevel::Error,
            trigger_is_stderr: true,
            stdout_context: vec!["api_key: my-real-key".into()],
            stderr_context: vec!["Authorization: Bearer secret-token-value".into()],
        };

        let formatted = snap.format_for_notification();
        assert!(!formatted.contains("abc123def456"));
        assert!(!formatted.contains("my-real-key"));
        assert!(!formatted.contains("secret-token-value"));
        assert!(formatted.contains("[REDACTED]"));
    }

    // -----------------------------------------------------------------------
    // safe_log_text (root SPEC R-LOG.10)
    // -----------------------------------------------------------------------

    /// A made-up value, long enough for the bearer rule.
    const LOG_TEXT_CANARY: &str = "CANARYvalue0123456789";

    #[test]
    fn safe_log_text_leaves_a_short_clean_line_alone() {
        assert_eq!(
            safe_log_text("  short and clean \n", 200),
            "short and clean"
        );
    }

    /// The limit counts characters, not bytes: a cut never lands inside one.
    #[test]
    fn safe_log_text_clips_by_characters_and_says_how_much_was_cut() {
        let note = "… [50 more characters not shown]";
        let text = safe_log_text(&"é".repeat(250), 200);
        assert!(text.starts_with(&"é".repeat(200)));
        assert!(text.ends_with(note), "the cut is not noted");
        assert_eq!(text.chars().count(), 200 + note.chars().count());
    }

    /// Redaction runs before the clip. Clipped first, a secret that straddles
    /// the limit would keep its first characters and no longer match a rule.
    #[test]
    fn safe_log_text_redacts_before_it_clips() {
        // 185 + " Bearer " puts the first seven characters of the value inside
        // the limit: one fewer than the bearer rule needs to match.
        let raw = format!("{} Bearer {LOG_TEXT_CANARY} trailing", "a".repeat(185));
        let text = safe_log_text(&raw, 200);
        assert!(
            !text.contains("CANARY"),
            "the part of the value inside the limit was kept"
        );
    }

    /// A rule cannot be dodged by a line break between a header and its value,
    /// and no control character reaches the log.
    #[test]
    fn safe_log_text_is_one_line_without_control_characters() {
        let raw = format!("Authorization:\r\nBearer {LOG_TEXT_CANARY}\x1b[0m\ttail");
        let text = safe_log_text(&raw, 200);
        assert!(
            !text.contains("CANARY"),
            "the value survived the line break"
        );
        assert!(
            !text.chars().any(char::is_control),
            "a control character was kept"
        );
        assert!(text.ends_with("tail"), "text after the value was lost");
    }
}
