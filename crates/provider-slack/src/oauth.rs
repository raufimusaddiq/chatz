//! Slack OAuth v2 sign-in through the system browser, plus encrypted token
//! storage.
//!
//! The flow is a small state machine (laws `oauth_*` in `spec/LAWS.bend`):
//! `Idle -> AwaitingBrowser -> Exchanging -> Connected | Error`. A one-shot
//! loopback listener waits on `127.0.0.1:<random port>/callback`, the random
//! `state` is compared before the code is touched, and the listener closes on
//! the first request or the timeout. The code is exchanged with PKCE (S256 is
//! unavailable without an extra dependency, so the spec's `plain` method is
//! used; Slack also requires the client secret for confidential apps, so both
//! are sent when configured).
//!
//! Tokens are stored with `session-crypto` under their own [`MAGIC`] and
//! keyring entry, are Debug-redacted, and are never logged.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use slack_morphism::prelude::*;
use url::Url;

use crate::app::SlackAppConfig;

/// Marks an encrypted Slack token file, distinct from the Telegram session and
/// the Instagram cookies.
pub const MAGIC: &[u8] = b"CHMXSLT1";

/// Keychain entry used on Linux/macOS. The value is a 32-byte key as hex.
const KEYRING_USER: &str = "slack-tokens";

/// How long the loopback listener waits for the browser redirect.
pub const CALLBACK_TIMEOUT: Duration = Duration::from_secs(120);

/// Bot scopes the provider needs, matching `provider-slack/README.md`.
/// Slack's OAuth v2 `scope` parameter is comma-separated.
const SCOPES: &str = "channels:read,groups:read,im:read,mpim:read,\
channels:history,groups:history,im:history,mpim:history,chat:write";

/// OAuth sign-in state. Rust mirror of `OAuthState` in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthState {
    Idle,
    AwaitingBrowser,
    Exchanging,
    Connected,
    Error,
}

/// Inputs to the OAuth state machine. Rust mirror of `OAuthEvent` in
/// `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthEvent {
    Begin,
    CallbackOk,
    StateMismatch,
    Denied,
    Timeout,
    ExchangeOk,
    ExchangeFail,
    SignOut,
}

/// One-to-one Rust mirror of `oauth_advance` in `spec/LAWS.bend`.
///
/// LAW: oauth_begin_awaits_browser
/// LAW: oauth_callback_exchanges
/// LAW: oauth_exchange_connects
/// LAW: oauth_state_mismatch_errors
/// LAW: oauth_timeout_errors
/// LAW: oauth_denied_errors
/// LAW: oauth_callback_without_pending_errors
/// LAW: oauth_exchange_fail_errors
/// LAW: oauth_connected_ignores
/// LAW: oauth_signout_returns_idle
/// LAW: oauth_error_retries
pub fn oauth_advance(state: OAuthState, event: OAuthEvent) -> OAuthState {
    match state {
        OAuthState::Idle => match event {
            OAuthEvent::Begin => OAuthState::AwaitingBrowser,
            OAuthEvent::SignOut => OAuthState::Idle,
            _ => OAuthState::Error,
        },
        OAuthState::AwaitingBrowser => match event {
            OAuthEvent::CallbackOk => OAuthState::Exchanging,
            OAuthEvent::StateMismatch
            | OAuthEvent::Denied
            | OAuthEvent::Timeout => OAuthState::Error,
            OAuthEvent::SignOut => OAuthState::Idle,
            _ => state,
        },
        OAuthState::Exchanging => match event {
            OAuthEvent::ExchangeOk => OAuthState::Connected,
            OAuthEvent::ExchangeFail | OAuthEvent::Timeout => OAuthState::Error,
            OAuthEvent::SignOut => OAuthState::Idle,
            _ => state,
        },
        OAuthState::Connected => match event {
            OAuthEvent::SignOut => OAuthState::Idle,
            _ => OAuthState::Connected,
        },
        OAuthState::Error => match event {
            OAuthEvent::Begin => OAuthState::AwaitingBrowser,
            OAuthEvent::SignOut => OAuthState::Idle,
            _ => OAuthState::Error,
        },
    }
}

/// One-shot listener rule: close after one request or the timeout.
///
/// LAW: oauth_listener_stops_after_one
/// LAW: oauth_listener_stops_on_timeout
/// LAW: oauth_listener_waits
pub fn listener_should_stop(served: bool, timed_out: bool) -> bool {
    served || timed_out
}

/// One-to-one Rust mirror of `oauth_state_ok` in `spec/LAWS.bend`. The state
/// parameter is random per attempt, so a callback for another attempt (or a
/// forged one) can never be exchanged.
///
/// LAW: oauth_state_match_accepts
/// LAW: oauth_state_mismatch_rejects
pub fn oauth_state_matches(expected: &str, received: &str) -> bool {
    expected == received
}

/// Failures during sign-in and token storage. No variant carries a token.
#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    #[error("slack sign-in is not configured: {0}")]
    Config(String),
    #[error("could not open the system browser: {0}")]
    Browser(String),
    #[error("slack sign-in timed out")]
    Timeout,
    #[error("slack sign-in was cancelled")]
    Denied,
    #[error("slack sign-in state did not match")]
    StateMismatch,
    #[error("slack token exchange failed: {0}")]
    Exchange(String),
    #[error("slack token file io: {0}")]
    Io(String),
    #[error("slack token file format: {0}")]
    Format(String),
    #[error("slack token file crypto: {0}")]
    Crypto(String),
}

impl From<session_crypto::AtRestError> for OAuthError {
    fn from(error: session_crypto::AtRestError) -> Self {
        match error {
            session_crypto::AtRestError::Io(message) => Self::Io(message),
            session_crypto::AtRestError::Format(message) => Self::Format(message),
            session_crypto::AtRestError::Crypto(message) => Self::Crypto(message),
            session_crypto::AtRestError::KeyStore(message) => Self::Crypto(message),
        }
    }
}

/// The tokens returned by the exchange. Debug never prints them.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredTokens {
    pub access_token: String,
    pub user_token: Option<String>,
}

impl std::fmt::Debug for StoredTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredTokens")
            .field("access_token", &"<redacted>")
            .field("user_token", &self.user_token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl StoredTokens {
    fn from_response(response: &SlackOAuthV2AccessTokenResponse) -> Self {
        let user_token = response.authed_user.access_token.clone().map(|token| token.0);
        Self {
            access_token: response.access_token.0.clone(),
            user_token,
        }
    }
}

/// Run the whole sign-in flow and persist the result on success.
///
/// `opener` is injected so the smoke can act as the system browser without
/// launching a real one. On a state mismatch or timeout nothing is written.
pub async fn run_flow(
    app: &SlackAppConfig,
    tokens_path: &Path,
    opener: &(dyn Fn(&str) -> Result<(), OAuthError> + Send + Sync),
) -> Result<StoredTokens, OAuthError> {
    let listener =
        TcpListener::bind(("127.0.0.1", 0)).map_err(|error| OAuthError::Io(error.to_string()))?;
    let port = listener
        .local_addr()
        .map_err(|error| OAuthError::Io(error.to_string()))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let state = random_hex(16)?;
    // PKCE `plain`: the verifier is the challenge. Slack's token endpoint only
    // accepts the client secret today, so the verifier is sent too and ignored
    // by servers that do not support it.
    let verifier = random_hex(32)?;
    let authorize = authorize_url(app, &redirect_uri, &state, &verifier)?;

    let mut phase = oauth_advance(OAuthState::Idle, OAuthEvent::Begin);
    if phase != OAuthState::AwaitingBrowser {
        return Err(OAuthError::Config(String::from(
            "oauth state machine: begin did not await the browser",
        )));
    }
    // The loopback listener must already be accepting before the browser is
    // opened, so the redirect cannot race it.
    let listening = tokio::task::spawn_blocking(move || await_callback(listener, CALLBACK_TIMEOUT));
    opener(&authorize)?;

    let joined = listening
        .await
        .map_err(|error| OAuthError::Config(format!("callback listener: {error}")))?;
    let callback = match joined {
        Ok(callback) => callback,
        Err(OAuthError::Timeout) => {
            let failed = oauth_advance(phase, OAuthEvent::Timeout);
            if failed == OAuthState::Error {
                return Err(OAuthError::Timeout);
            }
            return Err(OAuthError::Config(String::from(
                "oauth state machine: timeout did not error",
            )));
        }
        Err(error) => return Err(error),
    };

    if callback.error.is_some() {
        let failed = oauth_advance(phase, OAuthEvent::Denied);
        if failed != OAuthState::Error {
            return Err(OAuthError::Config(String::from(
                "oauth state machine: denial did not error",
            )));
        }
        return Err(OAuthError::Denied);
    }

    if !oauth_state_matches(&state, callback.state.as_deref().unwrap_or_default()) {
        let failed = oauth_advance(phase, OAuthEvent::StateMismatch);
        if failed != OAuthState::Error {
            return Err(OAuthError::Config(String::from(
                "oauth state machine: a state mismatch did not error",
            )));
        }
        return Err(OAuthError::StateMismatch);
    }

    phase = oauth_advance(phase, OAuthEvent::CallbackOk);
    if phase != OAuthState::Exchanging {
        return Err(OAuthError::Config(String::from(
            "oauth state machine: callback did not enter the exchange",
        )));
    }
    let code = callback
        .code
        .ok_or_else(|| OAuthError::Config(String::from("slack callback has no code")))?;

    match exchange_code(app, &code, &redirect_uri, &verifier).await {
        Ok(response) => {
            let connected = oauth_advance(phase, OAuthEvent::ExchangeOk);
            if connected != OAuthState::Connected {
                return Err(OAuthError::Config(String::from(
                    "oauth state machine: exchange did not connect",
                )));
            }
            let tokens = StoredTokens::from_response(&response);
            save_tokens(tokens_path, &tokens)?;
            Ok(tokens)
        }
        Err(error) => {
            let failed = oauth_advance(phase, OAuthEvent::ExchangeFail);
            if failed == OAuthState::Error {
                Err(error)
            } else {
                Err(OAuthError::Config(String::from(
                    "oauth state machine: exchange failure did not error",
                )))
            }
        }
    }
}

/// Open `url` in the user's default browser, without a WebView.
pub fn open_in_browser(url: &str) -> Result<(), OAuthError> {
    browser_command(url)
        .spawn()
        .map(|_| ())
        .map_err(|error| OAuthError::Browser(error.to_string()))
}

#[cfg(windows)]
fn browser_command(url: &str) -> std::process::Command {
    // No shell: a `cmd /C start` would split the query string on `&`.
    let mut command = std::process::Command::new("rundll32.exe");
    command.args(["url.dll,FileProtocolHandler", url]);
    command
}

#[cfg(target_os = "macos")]
fn browser_command(url: &str) -> std::process::Command {
    let mut command = std::process::Command::new("open");
    command.arg(url);
    command
}

#[cfg(all(unix, not(target_os = "macos")))]
fn browser_command(url: &str) -> std::process::Command {
    let mut command = std::process::Command::new("xdg-open");
    command.arg(url);
    command
}

/// Encrypt and atomically persist the OAuth result. Writing is the only path
/// that creates the token file.
pub fn save_tokens(path: &Path, tokens: &StoredTokens) -> Result<(), OAuthError> {
    let value = serde_json::json!({
        "access_token": tokens.access_token,
        "user_token": tokens.user_token,
    });
    let plain = serde_json::to_vec(&value)
        .map_err(|error| OAuthError::Format(format!("slack tokens: {error}")))?;
    let header = aad();
    let mut file_bytes = Vec::with_capacity(header.len().saturating_add(plain.len() + 64));
    file_bytes.extend_from_slice(&header);
    file_bytes.extend_from_slice(&session_crypto::encrypt(&plain, KEYRING_USER, &header)?);
    session_crypto::write_atomic(path, &file_bytes)?;
    Ok(())
}

/// Read and decrypt the OAuth result. `None` only when the file is absent. A
/// corrupt or foreign file is a loud error and is never rewritten.
pub fn load_tokens(path: &Path) -> Result<Option<StoredTokens>, OAuthError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(OAuthError::Io(error.to_string())),
    };
    let payload = bytes.strip_prefix(MAGIC).ok_or_else(|| {
        OAuthError::Format(String::from(
            "slack token file is not encrypted by this app; refusing to overwrite it",
        ))
    })?;
    let plain = session_crypto::decrypt(payload, KEYRING_USER, &aad())?;
    let value: serde_json::Value = serde_json::from_slice(&plain)
        .map_err(|error| OAuthError::Format(format!("slack tokens: {error}")))?;
    let access_token = value
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| OAuthError::Format(String::from("slack token file has no access token")))?;
    let user_token = value
        .get("user_token")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Ok(Some(StoredTokens {
        access_token,
        user_token,
    }))
}

/// Remove the stored token file. Sign-out and a revoked token both call this.
pub fn delete_tokens(path: &Path) -> Result<(), OAuthError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(OAuthError::Io(error.to_string())),
    }
}

fn aad() -> Vec<u8> {
    let mut header = Vec::with_capacity(MAGIC.len().saturating_add(1));
    header.extend_from_slice(MAGIC);
    header.push(session_crypto::BACKEND);
    header
}

fn authorize_url(
    app: &SlackAppConfig,
    redirect_uri: &str,
    state: &str,
    verifier: &str,
) -> Result<String, OAuthError> {
    let base = Url::parse(&app.authorize_url)
        .map_err(|error| OAuthError::Config(format!("authorize url: {error}")))?;
    let url = Url::parse_with_params(
        base.as_str(),
        &[
            ("client_id", app.client_id.as_str()),
            ("redirect_uri", redirect_uri),
            ("scope", SCOPES),
            ("state", state),
            ("code_challenge", verifier),
            ("code_challenge_method", "plain"),
        ],
    )
    .map_err(|error| OAuthError::Config(format!("authorize url: {error}")))?;
    Ok(url.to_string())
}

async fn exchange_code(
    app: &SlackAppConfig,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
) -> Result<SlackOAuthV2AccessTokenResponse, OAuthError> {
    // The smoke points the exchange at a plain-HTTP loopback server. The real
    // Slack client is HTTPS-only, so this test seam bypasses hyper for it.
    if let Some(base) = app.api_base_url.as_deref()
        && base.starts_with("http://")
    {
        let url = token_url(base, code, redirect_uri, verifier)?;
        return tokio::task::spawn_blocking(move || http_exchange(&url))
            .await
            .map_err(|error| OAuthError::Exchange(format!("token task: {error}")))?;
    }

    let connector = SlackClientHyperConnector::new()
        .map_err(|error| OAuthError::Exchange(error.to_string()))?;
    let connector = match app.api_base_url.as_deref() {
        Some(base) => connector.with_slack_api_url(base),
        None => connector,
    };
    let client = SlackClient::new(connector);
    let base = client
        .http_api
        .connector
        .create_method_uri_path("oauth.v2.access")
        .map_err(|error| OAuthError::Exchange(error.to_string()))?;
    let url = SlackClientHttpApiUri::create_url_with_params(
        base,
        &[
            ("code", Some(code)),
            ("redirect_uri", Some(redirect_uri)),
            ("code_verifier", Some(verifier)),
        ],
    )
    .map_err(|error| OAuthError::Exchange(error.to_string()))?;
    let client_id = SlackClientId(app.client_id.clone());
    let client_secret = SlackClientSecret(app.client_secret.clone().unwrap_or_default());
    let response: SlackOAuthV2AccessTokenResponse = client
        .http_api
        .connector
        .http_get_with_client_secret(url, &client_id, &client_secret)
        .await
        .map_err(|error| OAuthError::Exchange(error.to_string()))?;
    Ok(response)
}

fn token_url(
    base: &str,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
) -> Result<String, OAuthError> {
    let base = Url::parse(&format!(
        "{}/oauth.v2.access",
        base.trim_end_matches('/')
    ))
    .map_err(|error| OAuthError::Exchange(format!("token url: {error}")))?;
    let url = Url::parse_with_params(
        base.as_str(),
        &[
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", verifier),
        ],
    )
    .map_err(|error| OAuthError::Exchange(format!("token url: {error}")))?;
    Ok(url.to_string())
}

/// Plain-HTTP token exchange for the offline smoke only. Production traffic
/// always goes through slack-morphism's HTTPS connector above.
fn http_exchange(url: &str) -> Result<SlackOAuthV2AccessTokenResponse, OAuthError> {
    let parsed = Url::parse(url).map_err(|error| OAuthError::Exchange(error.to_string()))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| OAuthError::Exchange(String::from("token url has no host")))?;
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| OAuthError::Exchange(String::from("token url has no port")))?;
    let target = match parsed.query() {
        Some(query) => format!("{}?{}", parsed.path(), query),
        None => parsed.path().to_owned(),
    };
    let mut stream = TcpStream::connect((host, port))
        .map_err(|error| OAuthError::Exchange(error.to_string()))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    write!(
        stream,
        "GET {target} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
    )
    .map_err(|error| OAuthError::Exchange(error.to_string()))?;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .map_err(|error| OAuthError::Exchange(error.to_string()))?;
    let body = match response.windows(4).position(|window| window == b"\r\n\r\n") {
        Some(at) => response.get(at + 4..),
        None => response.get(..),
    }
    .ok_or_else(|| OAuthError::Exchange(String::from("token response is truncated")))?;
    serde_json::from_slice(body).map_err(|error| OAuthError::Exchange(error.to_string()))
}

struct CallbackParams {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

fn await_callback(listener: TcpListener, timeout: Duration) -> Result<CallbackParams, OAuthError> {
    let _ = listener.set_nonblocking(true);
    let start = Instant::now();
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let callback = serve_callback(&mut stream)?;
                if listener_should_stop(true, false) {
                    return Ok(callback);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if listener_should_stop(false, start.elapsed() >= timeout) {
                    return Err(OAuthError::Timeout);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => return Err(OAuthError::Io(error.to_string())),
        }
    }
}

fn serve_callback(stream: &mut TcpStream) -> Result<CallbackParams, OAuthError> {
    let _ = stream.set_nonblocking(false);
    let mut request = String::new();
    {
        let mut reader = BufReader::new(&*stream);
        let _ = reader.read_line(&mut request);
    }
    let response = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/html; charset=utf-8\r\n",
        "Content-Length: 68\r\n",
        "Connection: close\r\n\r\n",
        "<html><body>ChatMux signed in. You can close this tab.</body></html>"
    );
    let _ = stream.write_all(response.as_bytes());
    parse_callback(&request)
}

fn parse_callback(request: &str) -> Result<CallbackParams, OAuthError> {
    let target = request
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| OAuthError::Config(String::from("slack callback has no request target")))?;
    let query = target
        .split_once('?')
        .map(|(_, query)| query)
        .ok_or_else(|| OAuthError::Config(String::from("slack callback has no query")))?;
    let mut params = CallbackParams {
        code: None,
        state: None,
        error: None,
    };
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let value = percent_decode(value);
        match percent_decode(key).as_str() {
            "code" => params.code = Some(value),
            "state" => params.state = Some(value),
            "error" => params.error = Some(value),
            _ => {}
        }
    }
    Ok(params)
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(byte) = bytes.get(index).copied() {
        if byte == b'%' {
            let high = bytes.get(index + 1).copied().and_then(hex_nibble);
            let low = bytes.get(index + 2).copied().and_then(hex_nibble);
            match (high, low) {
                (Some(high), Some(low)) => {
                    out.push((high << 4) | low);
                    index += 3;
                }
                _ => {
                    out.push(byte);
                    index += 1;
                }
            }
        } else if byte == b'+' {
            out.push(b' ');
            index += 1;
        } else {
            out.push(byte);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn random_hex(bytes: usize) -> Result<String, OAuthError> {
    let mut buffer = vec![0_u8; bytes];
    getrandom::getrandom(&mut buffer)
        .map_err(|error| OAuthError::Config(format!("random: {error}")))?;
    let mut out = String::with_capacity(bytes.saturating_mul(2));
    for byte in buffer {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}
