//! HTTP MCP transport implementation.
//!
//! This module provides the `HttpMcpTransport`, which implements the MCP transport
//! over HTTP and manages optional OAuth2 authentication for Atlassian-compatible
//! providers.

use crate::error::{McpHttpError, Result};
use crate::oauth_http::OAuthHttpClient;
use ahma_common::state_machine::StateMachine;
use oauth2::{
    AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, PkceCodeChallenge,
    PkceCodeVerifier, RedirectUrl, Scope, TokenResponse, TokenUrl, basic::BasicClient,
};
use rmcp::{
    RoleClient,
    service::{RxJsonRpcMessage, TxJsonRpcMessage},
    transport::Transport,
};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::{BufReader, BufWriter, Write},
    path::PathBuf,
    sync::Arc,
};
use tokio::sync::{Mutex, Notify, mpsc};
use tracing::{error, info};
use url::Url;

type ConfiguredOAuthClient = oauth2::Client<
    oauth2::StandardErrorResponse<oauth2::basic::BasicErrorResponseType>,
    oauth2::StandardTokenResponse<oauth2::EmptyExtraTokenFields, oauth2::basic::BasicTokenType>,
    oauth2::StandardTokenIntrospectionResponse<
        oauth2::EmptyExtraTokenFields,
        oauth2::basic::BasicTokenType,
    >,
    oauth2::StandardRevocableToken,
    oauth2::StandardErrorResponse<oauth2::RevocationErrorResponseType>,
    oauth2::EndpointSet,
    oauth2::EndpointNotSet,
    oauth2::EndpointNotSet,
    oauth2::EndpointNotSet,
    oauth2::EndpointSet,
>;

/// The loopback port the OAuth provider redirects back to.
///
/// Fixed rather than ephemeral because it is baked into the redirect URI
/// registered with the provider: an ephemeral port would not match, and the
/// provider would refuse the redirect. One constant so the URI advertised in
/// `set_redirect_uri` and the address actually bound cannot drift apart.
const OAUTH_CALLBACK_PORT: u16 = 8080;

/// The address [`OAUTH_CALLBACK_PORT`] is bound on. Loopback only: the callback
/// carries an authorization code, and there is no reason for any other host to
/// be able to reach it.
const OAUTH_CALLBACK_ADDR: &str = "127.0.0.1:8080";

const TOKEN_FILE_NAME: &str = "mcp_http_token.json";
/// Test seam redirecting the token file. Read only in debug builds
/// (`cfg!(debug_assertions)`, like `AHMA_TEST_HOME`), so no release binary
/// honours it; the former `AHMA_HTTP_CLIENT_TOKEN_PATH` is retired (R-CFG1.2).
const TOKEN_PATH_ENV: &str = "AHMA_TEST_HTTP_CLIENT_TOKEN_PATH";

/// HTTP Transport implementation for the Model Context Protocol (MCP).
///
/// This transport sends JSON-RPC messages over HTTP POST requests and supports
/// receiving responses. It handles OAuth2 authentication with Atlassian-compatible
/// providers, managing the token lifecycle (storage, loading).
///
/// # Token Storage
///
/// Tokens are stored in `~/.ahma/mcp_http_token.json` (file mode `0600`, directory `0700`
/// on Unix), outside every sandbox scope.
pub struct HttpMcpTransport {
    client: reqwest::Client,
    mcp_url: Url,

    auth_state: Arc<StateMachine<AuthState>>,
    oauth_client: Option<ConfiguredOAuthClient>,
    receiver: Arc<Mutex<mpsc::Receiver<RxJsonRpcMessage<RoleClient>>>>,
    sender: mpsc::Sender<RxJsonRpcMessage<RoleClient>>,
}

#[derive(Debug)]
enum AuthState {
    Unauthenticated,
    Authenticating(Arc<Notify>),
    Authenticated(StoredToken),
}

impl HttpMcpTransport {
    /// Creates a new `HttpMcpTransport`.
    ///
    /// The `url` should point to the MCP server's endpoint.
    /// If OAuth2 authentication is required (e.g. for Atlassian), provide `atlassian_client_id`
    /// and `atlassian_client_secret`.
    ///
    /// # Arguments
    ///
    /// * `url` - The URL of the MCP server.
    /// * `atlassian_client_id` - Optional OAuth2 Client ID.
    /// * `atlassian_client_secret` - Optional OAuth2 Client Secret.
    ///
    /// # Example
    ///
    /// ```
    /// # use ahma_http_mcp_client::client::HttpMcpTransport;
    /// # use url::Url;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let url = Url::parse("http://localhost:8000/mcp")?;
    /// let transport = HttpMcpTransport::new(url, None, None)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn new(
        url: Url,
        atlassian_client_id: Option<String>,
        atlassian_client_secret: Option<String>,
    ) -> Result<Self> {
        let oauth_client = if let (Some(atlassian_client_id), Some(atlassian_client_secret)) =
            (atlassian_client_id, atlassian_client_secret)
        {
            let mut client = BasicClient::new(ClientId::new(atlassian_client_id))
                .set_client_secret(ClientSecret::new(atlassian_client_secret))
                .set_auth_uri(AuthUrl::new(
                    "https://auth.atlassian.com/authorize".to_string(),
                )?)
                .set_token_uri(TokenUrl::new(
                    "https://auth.atlassian.com/oauth/token".to_string(),
                )?);
            client = client.set_redirect_uri(RedirectUrl::new(format!(
                "http://localhost:{OAUTH_CALLBACK_PORT}"
            ))?);
            Some(client)
        } else {
            None
        };
        let (sender, receiver) = mpsc::channel(100);
        let initial_state = match load_token()? {
            Some(token) => AuthState::Authenticated(token),
            None => AuthState::Unauthenticated,
        };

        // Build HTTP client preferring HTTP/3 (QUIC) when the server supports it.
        // reqwest with the `http3` feature automatically upgrades via Alt-Svc headers.
        // An MCP server is a host the user chose: honour their TLS 1.2 list
        // (SPEC R-CRYPTO.5).
        let http_client = ahma_common::tls_profile::http_client_builder()
            .build()
            .map_err(|e| McpHttpError::Custom(format!("Failed to build HTTP client: {e}")))?;

        Ok(Self {
            client: http_client,
            mcp_url: url,
            auth_state: Arc::new(StateMachine::new(initial_state)),
            oauth_client,
            receiver: Arc::new(Mutex::new(receiver)),
            sender,
        })
    }

    /// Checks if a valid token exists, and if not, initiates the OAuth2 flow.
    ///
    /// If an OAuth2 client was configured during creation (via `atlassian_client_id` and secret),
    /// this method will:
    /// 1. Check if a token is already loaded in memory.
    /// 2. (Future) Check for token expiration and refresh if needed.
    /// 3. If no token is present, start the interactive OAuth2 flow, prompting the user
    ///    to open a URL in their browser.
    /// 4. Wait for the callback on `localhost:8080`, exchange the code for a token,
    ///    and save it locally.
    ///
    /// If no OAuth2 client is configured, this returns an error if no token is present.
    pub async fn ensure_authenticated(&self) -> Result<()> {
        enum Action {
            PerformAuth(Arc<Notify>),
            Wait(Arc<Notify>),
            Ok,
        }

        loop {
            let action = self.auth_state.transition(|state| match state {
                AuthState::Authenticated(_) => Action::Ok,
                AuthState::Authenticating(notify) => Action::Wait(notify.clone()),
                AuthState::Unauthenticated => {
                    let notify = Arc::new(Notify::new());
                    *state = AuthState::Authenticating(notify.clone());
                    Action::PerformAuth(notify)
                }
            });

            match action {
                Action::Ok => return Ok(()),
                Action::Wait(notify) => notify.notified().await,
                Action::PerformAuth(notify) => return self.finish_authentication(notify).await,
            }
        }
    }

    async fn finish_authentication(&self, notify: Arc<Notify>) -> Result<()> {
        let result = match &self.oauth_client {
            Some(oauth_client) => {
                info!("No token found, starting authentication flow.");
                self.perform_oauth_flow(oauth_client).await
            }
            None => Err(McpHttpError::Auth(
                "OAuth client not configured, but authentication is required.".to_string(),
            )),
        };

        // One transition+notify+return for both outcomes, rather
        // than duplicating that sequence per error source.
        let (new_state, outcome) = match result {
            Ok(new_token) => {
                info!("Authentication successful.");
                (AuthState::Authenticated(new_token), Ok(()))
            }
            Err(e) => (AuthState::Unauthenticated, Err(e)),
        };
        self.auth_state.transition(|state| *state = new_state);
        notify.notify_waiters();
        outcome
    }

    async fn perform_oauth_flow(
        &self,
        oauth_client: &ConfiguredOAuthClient,
    ) -> Result<StoredToken> {
        let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();

        let scopes = vec![
            "read:me",
            "read:confluence-content.summary",
            "read:confluence-space.summary",
            "read:confluence-props",
            "read:confluence-content.all",
            "read:confluence-user",
            "read:jira-user",
            "read:jira-work",
            "write:jira-work",
            "read:confluence-content.permission",
            "offline_access",
        ]
        .into_iter()
        .map(|s| Scope::new(s.to_string()));

        let (auth_url, csrf_token) = oauth_client
            .authorize_url(CsrfToken::new_random)
            .set_pkce_challenge(pkce_challenge)
            .add_scopes(scopes)
            .url();

        info!("{}", authorize_url_log_text(&auth_url));
        // The person's copy of the URL. A failed write is not fatal: the
        // browser may still open.
        let _ = show_authorize_url(&mut std::io::stderr().lock(), &auth_url);

        if webbrowser::open(auth_url.as_str()).is_err() {
            error!(
                "Failed to open web browser automatically. Copy the URL from standard error and open it manually."
            );
        }

        let (code, state) = self.listen_for_callback_async().await?;

        if state.secret() != csrf_token.secret() {
            return Err(McpHttpError::Auth("CSRF token mismatch".to_string()));
        }

        let stored_token = self
            .exchange_authorization_code(oauth_client, code, pkce_verifier)
            .await?;

        save_token(&stored_token)?;

        Ok(stored_token)
    }

    /// Redeem an authorization code at the provider's token endpoint.
    ///
    /// The request goes out through this transport's own `reqwest::Client`
    /// (via [`OAuthHttpClient`]) rather than a client bundled with `oauth2`, so
    /// the token exchange shares the MCP traffic's TLS/HTTP configuration and
    /// no second HTTP stack is linked in. Split from the interactive flow so
    /// the one network hop that needs no browser can be tested against a mock
    /// token endpoint.
    async fn exchange_authorization_code(
        &self,
        oauth_client: &ConfiguredOAuthClient,
        code: String,
        pkce_verifier: PkceCodeVerifier,
    ) -> Result<StoredToken> {
        let http_client = OAuthHttpClient::from(self.client.clone());
        let token_result = oauth_client
            .exchange_code(AuthorizationCode::new(code))
            .set_pkce_verifier(pkce_verifier)
            .request_async(&http_client)
            .await
            .map_err(|e| McpHttpError::OAuth2(format!("{:?}", e)))?;

        Ok(StoredToken {
            access_token: token_result.access_token().secret().to_string(),
            refresh_token: token_result
                .refresh_token()
                .map(|rt| rt.secret().to_string()),
            expires_in: token_result.expires_in().map(|d| d.as_secs()),
            scopes: token_result
                .scopes()
                .map(|s| s.iter().map(|sc| sc.to_string()).collect()),
        })
    }

    /// Bind the registered callback address and wait for the provider's redirect.
    ///
    /// The port is fixed because it is part of the redirect URI registered with
    /// the OAuth provider (see [`OAUTH_CALLBACK_ADDR`]) — it cannot be ephemeral
    /// in production. The bind is therefore the one step that can fail for a
    /// reason entirely outside ahma, so it says so: `Address already in use` on
    /// its own gives a user no way to connect the failure to whatever else is
    /// holding 8080.
    async fn listen_for_callback_async(&self) -> Result<(String, CsrfToken)> {
        let listener = tokio::net::TcpListener::bind(OAUTH_CALLBACK_ADDR)
            .await
            .map_err(|e| {
                McpHttpError::Auth(format!(
                    "cannot listen on http://{OAUTH_CALLBACK_ADDR} for the OAuth callback: {e}. \
                     This address is fixed because it is the redirect URI registered with the \
                     provider. Stop whatever is using the port and retry."
                ))
            })?;
        info!("Listening on http://{OAUTH_CALLBACK_ADDR} for OAuth callback.");
        Self::accept_callback(listener).await
    }

    /// The callback protocol itself, on an already-bound listener.
    ///
    /// Split from [`Self::listen_for_callback_async`] so it can be exercised on
    /// an ephemeral port. Its test used to drive the real
    /// `listen_for_callback_async`, and therefore the real 8080: on any machine
    /// where something else held that port the test did not fail, it *hung* —
    /// the client half blocked in `read_to_end` against a stranger's socket
    /// until nextest killed the process at 120s. That is a test which reports
    /// "timed out" for a condition that has nothing to do with the code under
    /// test, and it would have made the new `--run-ignored all` workflow flaky
    /// on any runner with a busy 8080.
    async fn accept_callback(listener: tokio::net::TcpListener) -> Result<(String, CsrfToken)> {
        let (mut stream, _) = listener.accept().await?;

        let (reader, mut writer) = tokio::io::split(&mut stream);
        let mut reader = tokio::io::BufReader::new(reader);

        let mut request_line = String::new();
        tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut request_line).await?;

        let redirect_url = request_line.split_whitespace().nth(1).unwrap_or("/");
        let url = Url::parse(&("http://localhost".to_string() + redirect_url))?;

        let code = url
            .query_pairs()
            .find(|(key, _)| key == "code")
            .map(|(_, value)| value.into_owned())
            .ok_or_else(|| McpHttpError::Auth("Missing auth code in callback".to_string()))?;

        let state = url
            .query_pairs()
            .find(|(key, _)| key == "state")
            .map(|(_, value)| CsrfToken::new(value.into_owned()))
            .ok_or_else(|| McpHttpError::Auth("Missing state in callback".to_string()))?;

        let message = "Authentication successful! You can close this tab.";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
            message.len(),
            message
        );
        use tokio::io::AsyncWriteExt;
        writer.write_all(response.as_bytes()).await?;
        writer.flush().await?;

        Ok((code, state))
    }
}

/// Longest part of a server's error body kept in an error and written to the
/// log, in characters (root SPEC R-LOG.10).
const ERROR_BODY_MAX_CHARS: usize = 300;

/// Longest part of a response body that is not JSON-RPC written to the log,
/// in characters (root SPEC R-LOG.10).
const BODY_PREVIEW_MAX_CHARS: usize = 100;

/// The log line that says where the person is sent to sign in (root SPEC
/// R-LOG.10): the authorization endpoint, without its query.
///
/// The query holds this sign-in's `state` and PKCE challenge. Whoever reads
/// `state` while the sign-in is open can answer the loopback callback in the
/// person's place, and the log can be read by every sandboxed command and by
/// the model. The whole URL goes to the person through [`show_authorize_url`].
fn authorize_url_log_text(auth_url: &Url) -> String {
    let mut shown = auth_url.clone();
    shown.set_query(None);
    shown.set_fragment(None);
    // Each of these fails only for a URL that cannot hold credentials.
    let _ = shown.set_username("");
    let _ = shown.set_password(None);
    format!(
        "Opening the browser to sign in at {shown} (query not shown). \
         The whole URL is on standard error."
    )
}

/// Give the person the URL to open, on `out` (root SPEC R-LOG.10).
///
/// The caller passes standard error. That is not the log, which sandboxed
/// commands can read, and it is not standard output, which is the MCP stream
/// in `ahma serve stdio`.
fn show_authorize_url(out: &mut impl Write, auth_url: &Url) -> std::io::Result<()> {
    writeln!(out, "Open this URL in your browser to sign in:\n{auth_url}")
}

/// The text of the error for a response that is not a success (root SPEC
/// R-LOG.10): the status and the start of the body, on one line, redacted and
/// clipped.
///
/// The body is a remote server's, or a gateway's in front of it, and can echo
/// the request with its `Authorization` header. This text is logged at
/// `error` and is the message of the error the caller gets, which is logged
/// and shown again further up. It held the whole body.
fn http_error_text(status: reqwest::StatusCode, body: &str) -> String {
    format!(
        "HTTP Error: {status} - {}",
        ahma_log_monitor::safe_log_text(body, ERROR_BODY_MAX_CHARS)
    )
}

async fn read_success_response_bytes(res: reqwest::Response) -> Result<bytes::Bytes> {
    if !res.status().is_success() {
        let status = res.status();
        let text = res.text().await.unwrap_or_default();
        let err_msg = http_error_text(status, &text);
        error!("{}", err_msg);
        return Err(McpHttpError::Custom(err_msg));
    }
    Ok(res.bytes().await?)
}

async fn forward_response_body(
    body_bytes: &[u8],
    sender: &mpsc::Sender<RxJsonRpcMessage<RoleClient>>,
) -> Result<()> {
    if body_bytes.is_empty() {
        return Ok(());
    }
    let msg = serde_json::from_slice::<RxJsonRpcMessage<RoleClient>>(body_bytes).map_err(|e| {
        error!("Failed to parse response body: {}", e);
        // Start of the body for debugging context, redacted and clipped
        // (root SPEC R-LOG.10).
        error!(
            "Response body start: {}",
            ahma_log_monitor::safe_log_text(
                &String::from_utf8_lossy(body_bytes),
                BODY_PREVIEW_MAX_CHARS
            )
        );
        McpHttpError::Json(e)
    })?;
    sender.send(msg).await.map_err(|e| {
        error!("Failed to send response to channel: {}", e);
        McpHttpError::Custom(format!("Channel error: {}", e))
    })
}

impl Transport<RoleClient> for HttpMcpTransport {
    type Error = McpHttpError;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl std::future::Future<Output = std::result::Result<(), Self::Error>> + Send + 'static
    {
        let client = self.client.clone();
        let auth_state = self.auth_state.clone();
        let mcp_url = self.mcp_url.clone();
        let sender = self.sender.clone();

        async move {
            // Ensure authenticated
            let access_token = auth_state.transition(|state| match state {
                AuthState::Authenticated(token) => Ok(token.access_token.clone()),
                _ => Err(McpHttpError::MissingAccessToken),
            })?;

            let res = client
                .post(mcp_url)
                .bearer_auth(access_token)
                .json(&item)
                .send()
                .await?;

            // Note: Notifications might not return a body, or return empty body
            // We read the full body bytes to determine if it's empty, rather than relying on
            // Content-Length header which might be missing or unreliable in some environments (e.g. CI).
            let body_bytes = read_success_response_bytes(res).await?;
            forward_response_body(&body_bytes, &sender).await
        }
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        let mut receiver = self.receiver.lock().await;
        receiver.recv().await
    }

    async fn close(&mut self) -> std::result::Result<(), Self::Error> {
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredToken {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    scopes: Option<Vec<String>>,
}

fn load_token() -> Result<Option<StoredToken>> {
    let path = token_file_path()?;
    if !path.exists() {
        return Ok(None);
    }

    let file = fs::File::open(path)?;
    let reader = BufReader::new(file);
    let token = serde_json::from_reader(reader)?;
    Ok(Some(token))
}

fn save_token(token: &StoredToken) -> Result<()> {
    let path = token_file_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }

    let mut options = fs::OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&path)?;
    let mut writer = BufWriter::new(file);
    serde_json::to_writer_pretty(&mut writer, token)?;
    writer.flush()?;
    Ok(())
}

fn token_file_path() -> Result<PathBuf> {
    if cfg!(debug_assertions)
        && let Some(path) = env::var_os(TOKEN_PATH_ENV)
    {
        return Ok(PathBuf::from(path));
    }
    ahma_common::config::warn_retired_env("AHMA_HTTP_CLIENT_TOKEN_PATH");
    let home = ahma_common::config::ahma_home_dir()
        .ok_or_else(|| McpHttpError::Custom("Could not determine home directory".to_string()))?;
    Ok(home.join(".ahma").join(TOKEN_FILE_NAME))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ahma_common::timeouts::TestTimeouts;
    use std::sync::{Mutex as StdMutex, OnceLock};
    use tempfile::tempdir;

    fn token_env_guard() -> &'static StdMutex<()> {
        static GUARD: OnceLock<StdMutex<()>> = OnceLock::new();
        GUARD.get_or_init(|| StdMutex::new(()))
    }

    #[test]
    fn load_token_returns_none_when_override_missing() {
        let _guard = token_env_guard().lock();
        let tmp = tempdir().unwrap();
        let token_path = tmp.path().join("custom_token.json");
        unsafe {
            env::set_var(TOKEN_PATH_ENV, token_path.to_str().unwrap());
        }

        let loaded = load_token().unwrap();
        assert!(loaded.is_none());

        unsafe {
            env::remove_var(TOKEN_PATH_ENV);
        }
    }

    #[test]
    fn save_token_round_trips_via_override_path() {
        let _guard = token_env_guard().lock();
        let tmp = tempdir().unwrap();
        let token_path = tmp.path().join("custom_token.json");
        unsafe {
            env::set_var(TOKEN_PATH_ENV, token_path.to_str().unwrap());
        }

        let token = StoredToken {
            access_token: "abc123".to_string(),
            refresh_token: Some("ref-456".to_string()),
            expires_in: Some(3600),
            scopes: Some(vec!["scope1".to_string(), "scope2".to_string()]),
        };

        save_token(&token).unwrap();
        let loaded = load_token().unwrap().expect("token to exist");
        assert_eq!(loaded.access_token, token.access_token);
        assert_eq!(loaded.refresh_token, token.refresh_token);
        assert_eq!(loaded.expires_in, token.expires_in);
        assert_eq!(loaded.scopes, token.scopes);

        unsafe {
            env::remove_var(TOKEN_PATH_ENV);
        }
    }

    #[test]
    fn token_file_path_uses_env_override() {
        let _guard = token_env_guard().lock();
        let custom_path = "/custom/path/token.json";
        unsafe {
            env::set_var(TOKEN_PATH_ENV, custom_path);
        }

        let path = token_file_path().unwrap();
        assert_eq!(path.to_str().unwrap(), custom_path);

        unsafe {
            env::remove_var(TOKEN_PATH_ENV);
        }
    }

    /// SPEC R-CFG1.2: `AHMA_HTTP_CLIENT_TOKEN_PATH` is retired — setting it
    /// must not move where OAuth tokens are read or written.
    #[test]
    fn token_file_path_ignores_retired_env_var() {
        let _guard = token_env_guard().lock();
        unsafe {
            env::set_var("AHMA_HTTP_CLIENT_TOKEN_PATH", "/retired/token.json");
        }

        let path = token_file_path().unwrap();

        unsafe {
            env::remove_var("AHMA_HTTP_CLIENT_TOKEN_PATH");
        }
        assert_ne!(path.to_str().unwrap(), "/retired/token.json");
        assert!(path.ends_with(TOKEN_FILE_NAME));
    }

    #[test]
    fn token_file_path_uses_home_dir_default() {
        let _guard = token_env_guard().lock();
        unsafe {
            env::remove_var(TOKEN_PATH_ENV);
        }

        let path = token_file_path().unwrap();
        assert!(path.ends_with(TOKEN_FILE_NAME));
        assert!(path.starts_with(ahma_common::config::ahma_home_dir().unwrap().join(".ahma")));
    }

    #[test]
    fn save_token_creates_parent_directories() {
        let _guard = token_env_guard().lock();
        let tmp = tempdir().unwrap();
        let token_path = tmp.path().join("nested/deep/token.json");
        unsafe {
            env::set_var(TOKEN_PATH_ENV, token_path.to_str().unwrap());
        }

        let token = StoredToken {
            access_token: "test".to_string(),
            refresh_token: None,
            expires_in: None,
            scopes: None,
        };

        save_token(&token).unwrap();
        assert!(token_path.exists());

        unsafe {
            env::remove_var(TOKEN_PATH_ENV);
        }
    }

    #[test]
    fn stored_token_minimal_fields() {
        let token = StoredToken {
            access_token: "test_token".to_string(),
            refresh_token: None,
            expires_in: None,
            scopes: None,
        };

        let json = serde_json::to_string(&token).unwrap();
        assert!(json.contains("test_token"));

        let parsed: StoredToken = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.access_token, "test_token");
        assert!(parsed.refresh_token.is_none());
    }

    #[test]
    fn stored_token_debug_display() {
        let token = StoredToken {
            access_token: "secret".to_string(),
            refresh_token: Some("refresh".to_string()),
            expires_in: Some(3600),
            scopes: Some(vec!["scope1".to_string()]),
        };

        let debug = format!("{:?}", token);
        assert!(debug.contains("StoredToken"));
        assert!(debug.contains("secret")); // Note: in real impl might want to redact
    }

    #[test]
    fn stored_token_clone() {
        let token = StoredToken {
            access_token: "abc".to_string(),
            refresh_token: Some("ref".to_string()),
            expires_in: Some(1800),
            scopes: Some(vec!["s1".to_string(), "s2".to_string()]),
        };

        let cloned = token.clone();
        assert_eq!(cloned.access_token, token.access_token);
        assert_eq!(cloned.refresh_token, token.refresh_token);
        assert_eq!(cloned.expires_in, token.expires_in);
        assert_eq!(cloned.scopes, token.scopes);
    }

    /// The token endpoint is the only network hop in the OAuth flow that does
    /// not involve a browser, so it is the one that can be driven end to end
    /// against wiremock. It proves the exchange goes out through the
    /// transport's own reqwest client (no `oauth2::reqwest`), carries the
    /// authorization-code grant and PKCE verifier, and lands in a `StoredToken`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn exchange_authorization_code_posts_grant_through_transport_client() {
        use wiremock::matchers::{body_string_contains, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = token_env_guard().lock();
        let tmp = tempdir().unwrap();
        let transport = isolated_transport(&tmp.path().join("exchange.json"));

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(header("content-type", "application/x-www-form-urlencoded"))
            .and(body_string_contains("grant_type=authorization_code"))
            .and(body_string_contains("code=the_code"))
            .and(body_string_contains("code_verifier="))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "issued_access",
                "token_type": "bearer",
                "expires_in": 1234,
                "refresh_token": "issued_refresh",
                "scope": "read:me offline_access"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let oauth_client = BasicClient::new(ClientId::new("cid".into()))
            .set_client_secret(ClientSecret::new("secret".into()))
            .set_auth_uri(AuthUrl::new(format!("{}/authorize", server.uri())).unwrap())
            .set_token_uri(TokenUrl::new(format!("{}/oauth/token", server.uri())).unwrap())
            .set_redirect_uri(RedirectUrl::new("http://localhost:8080".into()).unwrap());

        let (_challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let token = transport
            .exchange_authorization_code(&oauth_client, "the_code".to_string(), verifier)
            .await
            .expect("token exchange succeeds against the mock endpoint");

        assert_eq!(token.access_token, "issued_access");
        assert_eq!(token.refresh_token.as_deref(), Some("issued_refresh"));
        assert_eq!(token.expires_in, Some(1234));
        assert_eq!(
            token.scopes,
            Some(vec!["read:me".to_string(), "offline_access".to_string()])
        );

        unsafe {
            env::remove_var(TOKEN_PATH_ENV);
        }
    }

    #[test]
    fn test_reqwest_http3_feature_is_available() {
        // Assert that reqwest has the http3 feature enabled.
        // If it is disabled, this will fail to compile.
        let _ = reqwest::Client::builder().http3_prior_knowledge();
    }

    // ── coverage batch: listen_for_callback_async + transport round-trips ──────
    fn isolated_transport(token_path: &std::path::Path) -> HttpMcpTransport {
        unsafe {
            env::set_var(TOKEN_PATH_ENV, token_path.to_str().unwrap());
        }
        let url = Url::parse("http://localhost:8080/mcp").unwrap();
        HttpMcpTransport::new(url, None, None).unwrap()
    }

    /// Send one HTTP request line to an already-bound loopback listener.
    ///
    /// Takes the port rather than assuming 8080: the listener under test is now
    /// bound on an ephemeral port, so there is a specific socket to talk to and
    /// no connect-retry loop is needed. The old version dialled the fixed 8080
    /// and retried for four seconds, which meant that on a machine where some
    /// other process held that port it connected to *that* and then blocked
    /// forever in `read_to_end`.
    async fn drive_callback_client(port: u16, request_line: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("the listener is already bound before this is called");
        stream.write_all(request_line.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// Bind an ephemeral loopback listener and report the port it actually got.
    async fn ephemeral_listener() -> (tokio::net::TcpListener, u16) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binding an ephemeral loopback port cannot fail");
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    /// Drive [`HttpMcpTransport::accept_callback`] against one ephemeral
    /// listener and return its verdict alongside the HTTP response the browser
    /// would have seen.
    async fn run_callback(request_line: &str) -> (Result<(String, CsrfToken)>, String) {
        let (listener, port) = ephemeral_listener().await;
        let server_fut = tokio::time::timeout(
            TestTimeouts::scale_secs(10),
            HttpMcpTransport::accept_callback(listener),
        );
        let (server_res, response) =
            tokio::join!(server_fut, drive_callback_client(port, request_line));
        (
            server_res.expect("the client half connects immediately; this cannot time out"),
            response,
        )
    }

    // These three scenarios each get their own ephemeral listener, so they no
    // longer contend for anything and no longer need to be one sequential test.
    // They are kept together only because they are three cases of one behaviour.
    //
    // Previously they drove the real `listen_for_callback_async`, which binds the
    // production port 127.0.0.1:8080. That made the test hostage to whatever else
    // was on the machine: with 8080 taken, the client half connected to the
    // stranger's socket and blocked in `read_to_end` until nextest killed the
    // process at 120 s. Not a failure — a hang, reported as a timeout, on a
    // condition unrelated to the code under test. Found by running the
    // `--run-ignored all` half of the Definition of Done, which nothing had.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn listen_for_callback_async_scenarios() {
        let _guard = token_env_guard().lock();

        // 1. Happy path: both code and state present.
        {
            let (result, response) = run_callback(
                "GET /?code=the_code&state=the_state HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await;
            let (code, state) = result.expect("listener should return Ok with code/state");
            assert_eq!(code, "the_code");
            assert_eq!(state.secret(), "the_state");
            assert!(response.contains("200 OK"), "response was: {response:?}");
            assert!(
                response.contains("Authentication successful"),
                "response was: {response:?}"
            );
        }

        // 2. Missing code → error.
        {
            let (result, _response) =
                run_callback("GET /?state=only_state HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
            let err = result.expect_err("listener should error when code is missing");
            assert!(
                err.to_string().contains("Missing auth code"),
                "unexpected error: {err}"
            );
        }

        // 3. Missing state → error.
        {
            let (result, _response) =
                run_callback("GET /?code=only_code HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
            let err = result.expect_err("listener should error when state is missing");
            assert!(
                err.to_string().contains("Missing state"),
                "unexpected error: {err}"
            );
        }

        unsafe {
            env::remove_var(TOKEN_PATH_ENV);
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn ensure_authenticated_short_circuits_with_stored_token() {
        let _guard = token_env_guard().lock();
        let tmp = tempdir().unwrap();
        let token_path = tmp.path().join("stored.json");
        unsafe {
            env::set_var(TOKEN_PATH_ENV, token_path.to_str().unwrap());
        }

        let token = StoredToken {
            access_token: "stored_access".to_string(),
            refresh_token: Some("r".to_string()),
            expires_in: Some(3600),
            scopes: Some(vec!["read:me".to_string()]),
        };
        save_token(&token).unwrap();

        let url = Url::parse("http://localhost:8080/mcp").unwrap();
        let transport = HttpMcpTransport::new(url, None, None).unwrap();

        let result = transport.ensure_authenticated().await;
        assert!(
            result.is_ok(),
            "ensure_authenticated should short-circuit with a stored token: {result:?}"
        );

        assert!(transport.ensure_authenticated().await.is_ok());

        unsafe {
            env::remove_var(TOKEN_PATH_ENV);
        }
    }

    async fn spawn_authenticated_mock_transport(
        token_path: &std::path::Path,
        access_token: &str,
        response: wiremock::ResponseTemplate,
    ) -> (wiremock::MockServer, HttpMcpTransport) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        unsafe {
            env::set_var(TOKEN_PATH_ENV, token_path.to_str().unwrap());
        }
        let token = StoredToken {
            access_token: access_token.to_string(),
            refresh_token: None,
            expires_in: Some(3600),
            scopes: None,
        };
        save_token(&token).unwrap();

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;

        let url = Url::parse(&format!("{}/mcp", server.uri())).unwrap();
        let transport = HttpMcpTransport::new(url, None, None).unwrap();
        (server, transport)
    }

    fn ping_rpc_request() -> rmcp::service::TxJsonRpcMessage<RoleClient> {
        serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "ping",
            "params": {}
        }))
        .unwrap()
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn send_receive_round_trip_with_stored_token() {
        use rmcp::transport::Transport;
        use wiremock::ResponseTemplate;

        let _guard = token_env_guard().lock();
        let tmp = tempdir().unwrap();
        let (_server, mut transport) = spawn_authenticated_mock_transport(
            &tmp.path().join("send_token.json"),
            "round_trip_token",
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": { "marker": "pong_42" }
            })),
        )
        .await;

        transport
            .send(ping_rpc_request())
            .await
            .expect("send should succeed");

        let received = tokio::time::timeout(TestTimeouts::scale_secs(5), transport.receive())
            .await
            .expect("receive should not time out")
            .expect("a response should be queued");
        let received_str = serde_json::to_string(&received).unwrap();
        assert!(
            received_str.contains("pong_42"),
            "received message did not match: {received_str}"
        );

        unsafe {
            env::remove_var(TOKEN_PATH_ENV);
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn send_without_token_yields_missing_access_token() {
        use rmcp::transport::Transport;

        let _guard = token_env_guard().lock();
        let tmp = tempdir().unwrap();
        let mut transport = isolated_transport(&tmp.path().join("absent.json"));

        let err = transport
            .send(ping_rpc_request())
            .await
            .expect_err("send must fail without an access token");
        assert!(
            err.to_string().contains("Missing access token"),
            "unexpected error: {err}"
        );

        unsafe {
            env::remove_var(TOKEN_PATH_ENV);
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn send_propagates_http_error_status() {
        use rmcp::transport::Transport;
        use wiremock::ResponseTemplate;

        let _guard = token_env_guard().lock();
        let tmp = tempdir().unwrap();
        let (_server, mut transport) = spawn_authenticated_mock_transport(
            &tmp.path().join("err_token.json"),
            "any",
            ResponseTemplate::new(500).set_body_string("boom"),
        )
        .await;

        let err = transport
            .send(ping_rpc_request())
            .await
            .expect_err("send must surface a non-2xx HTTP status");
        let msg = err.to_string();
        assert!(msg.contains("HTTP Error"), "unexpected error: {msg}");
        assert!(msg.contains("500"), "error should include status: {msg}");

        unsafe {
            env::remove_var(TOKEN_PATH_ENV);
        }
    }

    // ── What a sign-in and a server's error leave in the log (R-LOG.10) ──────

    /// A made-up value, long enough for the bearer rule.
    const CANARY: &str = "CANARYvalue0123456789";

    /// An authorization URL in the shape `oauth2` builds, with made-up values.
    fn fake_authorize_url() -> Url {
        Url::parse(&format!(
            "https://auth.example.test/authorize?response_type=code&client_id=abc\
             &state={CANARY}&code_challenge=CANARYchallenge0123456789\
             &code_challenge_method=S256"
        ))
        .unwrap()
    }

    /// The log names the endpoint. The `state` and the PKCE challenge stay out
    /// of it.
    #[test]
    fn the_authorize_url_is_logged_without_its_query() {
        let text = authorize_url_log_text(&fake_authorize_url());
        assert!(
            !text.contains("CANARY"),
            "the state or the PKCE challenge was logged"
        );
        assert!(!text.contains("client_id"), "part of the query was logged");
        assert!(
            text.contains("https://auth.example.test/authorize (query not shown)"),
            "the endpoint is not named"
        );
    }

    /// The person still gets the whole URL, on the stream the caller chose.
    #[test]
    fn the_person_is_shown_the_whole_authorize_url() {
        let url = fake_authorize_url();
        let mut out = Vec::new();
        show_authorize_url(&mut out, &url).unwrap();
        let shown = String::from_utf8(out).unwrap();
        assert!(
            shown.contains(url.as_str()),
            "the URL shown is not the URL to open"
        );
        assert!(shown.ends_with('\n'), "the URL does not end its line");
    }

    /// A server's error body is on one line, redacted and clipped.
    #[test]
    fn an_http_error_body_is_redacted_and_clipped() {
        let body = format!(
            "upstream said no\nAuthorization: Bearer {CANARY}\n{}",
            "x".repeat(5_000)
        );
        let text = http_error_text(reqwest::StatusCode::BAD_GATEWAY, &body);
        assert!(
            text.starts_with("HTTP Error: 502 Bad Gateway - upstream said no "),
            "the status and the start of the body are not shown"
        );
        assert!(!text.contains("CANARY"), "a secret in the body was kept");
        assert!(!text.contains('\n'), "the text is not on one line");
        assert!(
            text.ends_with(" more characters not shown]"),
            "the cut is not noted"
        );
        assert!(text.chars().count() < 400, "the text is not bounded");

        assert_eq!(
            http_error_text(reqwest::StatusCode::INTERNAL_SERVER_ERROR, "boom"),
            "HTTP Error: 500 Internal Server Error - boom"
        );
    }

    /// The same, through the transport: the error `send` returns for a failed
    /// request holds the status, and neither the secret nor the whole body.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn send_reports_an_error_body_redacted_and_clipped() {
        use rmcp::transport::Transport;
        use wiremock::ResponseTemplate;

        let _guard = token_env_guard().lock();
        let tmp = tempdir().unwrap();
        let body = format!("Authorization: Bearer {CANARY}\n{}", "x".repeat(5_000));
        let (_server, mut transport) = spawn_authenticated_mock_transport(
            &tmp.path().join("redacted_err_token.json"),
            "any",
            ResponseTemplate::new(502).set_body_string(body),
        )
        .await;

        let err = transport
            .send(ping_rpc_request())
            .await
            .expect_err("send must surface a non-2xx HTTP status");
        let msg = err.to_string();
        assert!(msg.contains("502"), "the status is not in the error");
        assert!(
            !msg.contains("CANARY"),
            "a secret in the body is in the error"
        );
        assert!(msg.chars().count() < 500, "the error holds the whole body");

        unsafe {
            env::remove_var(TOKEN_PATH_ENV);
        }
    }
}
