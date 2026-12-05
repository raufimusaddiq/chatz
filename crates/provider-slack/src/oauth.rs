//! Slack OAuth v2 sign-in through the system browser, plus encrypted token
//! storage.
//!
//! The flow is a small state machine (laws `oauth_*` in `spec/LAWS.bend`):
//! `Idle -> AwaitingBrowser -> Exchanging -> Connected | Error`. A one-shot
//! loopback listener waits on one of the developer-registered fixed ports,
//! `127.0.0.1:<port>/callback`. Every build points Slack at the static HTTPS
//! relay page (`RELAY_REDIRECT_URI`), which forwards the reply only to an
//! allow-listed loopback port carried in `state` as `<port>.<random>`; the
//! random part is compared before the code is touched. The direct loopback
//! redirect exists only as an explicit opt-in for a separate dev Slack app
//! with loopback URLs registered; it is never the default. Only a valid GET
//! callback counts as served
//! (probes get a 404 and the listener keeps waiting until the timeout). The
//! code is exchanged with PKCE S256 (`base64url(sha256(verifier))`, verifier
//! sent at exchange). Slack also requires the client secret for confidential
//! apps, so both are sent when configured.
//!
//! Tokens are stored with `session-crypto` under their own [`MAGIC`] and
//! keyring entry, are Debug-redacted, and are never logged.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};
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

/// Every accepted connection gets this read/write timeout, so a silent client
/// cannot hold the listener past the deadline.
pub const CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// A probe cannot make the listener buffer an unbounded request line.
const MAX_REQUEST_BYTES: u64 = 8 * 1024;

/// Fixed loopback ports. Slack matches the redirect URI byte-for-byte,
/// including the port, so every one of these must be registered as
/// `http://127.0.0.1:<port>/callback`. The first free one wins.
pub const LOOPBACK_PORTS: &[u16] = &[53682, 53683, 53684, 53685, 53686];

/// HTTPS relay page for Slack's public distribution. A static GitHub Pages
/// page forwards the OAuth reply to the local loopback listener, because Slack
/// requires HTTPS redirect URIs outside the loopback exception. The same value
/// is sent to authorize and exchange; `cargo xtask check` keeps its port
/// allow-list in sync with [`LOOPBACK_PORTS`].
pub const RELAY_REDIRECT_URI: &str = "https://raufimusaddiq.github.io/chatz/slack-callback/";

/// Where Slack sends the OAuth reply. Every build uses the HTTPS relay; the
/// direct loopback redirect is an explicit opt-in only, for a separate dev
/// Slack app with loopback URLs registered (the public app has none).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirectMode {
    Relay,
    Loopback,
}

impl RedirectMode {
    /// Every build defaults to the relay. Mirrors `redirect_default_relay`.
    pub fn default_for_build() -> Self {
        default_redirect_mode(cfg!(debug_assertions))
    }
}

/// The default redirect mode is the relay in debug and release alike. Rust
/// mirror of `redirect_default_relay`; the `debug` argument is accepted so the
/// smoke can prove both sides of the build flag, and is deliberately ignored.
///
/// LAW: redirect_default_relay
pub fn default_redirect_mode(debug: bool) -> RedirectMode {
    let _ = debug;
    RedirectMode::Relay
}

/// Only the fixed loopback ports may be a relay target. One-to-one Rust mirror
/// of `relay_port_allowed` in `spec/LAWS.bend`; the page's inline JS mirrors
/// the same list.
///
/// LAW: relay_port_allowed
pub fn relay_port_allowed(port: u16) -> bool {
    LOOPBACK_PORTS.contains(&port)
}

/// The only URL the relay may redirect to: `127.0.0.1` on an allow-listed
/// port. A disallowed port has no destination, so the relay never redirects
/// elsewhere. Rust mirror of `relay_never_redirects_elsewhere`.
///
/// LAW: relay_never_redirects_elsewhere
pub fn relay_destination(port: u16) -> Option<String> {
    relay_port_allowed(port).then(|| format!("http://127.0.0.1:{port}/callback"))
}

/// OAuth `state` value carrying the bound port: `"<port>.<random>"`. Rust
/// mirror of `state_carries_bound_port`; the listener compares the full value.
///
/// LAW: state_carries_bound_port
pub fn oauth_state_for(port: u16, random: &str) -> String {
    format!("{port}.{random}")
}

/// Recover the port from a state value. Strict digits only, and the port must
/// be an allow-listed loopback port; anything else is `None`.
pub fn oauth_state_port(state: &str) -> Option<u16> {
    let (head, rest) = state.split_once('.')?;
    if head.is_empty() || rest.is_empty() || !head.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let port = head.parse::<u16>().ok()?;
    relay_port_allowed(port).then_some(port)
}

/// The single redirect URI used by both halves of the flow. Rust mirror of
/// `redirect_uri_consistent`: authorize and exchange cannot drift.
///
/// LAW: redirect_uri_consistent
pub fn redirect_uri_for(mode: RedirectMode, port: u16) -> Result<String, OAuthError> {
    match mode {
        RedirectMode::Relay => relay_port_allowed(port)
            .then(|| RELAY_REDIRECT_URI.to_owned())
            .ok_or(OAuthError::NoLoopbackPort),
        RedirectMode::Loopback => relay_destination(port).ok_or(OAuthError::NoLoopbackPort),
    }
}

/// PKCE method. S256 is the only method used; `plain` would expose the
/// verifier in the authorize URL.
const PKCE_METHOD: &str = "S256";

/// Neutral browser page. The same text is shown on success, denial and state
/// mismatch; nothing from the request is reflected.
const RETURN_PAGE: &str = "You can return to ChatMux.";
/// Neutral page for probes (favicon, non-callback paths, malformed requests).
const NOT_FOUND_PAGE: &str = "Nothing to do here. You can return to ChatMux.";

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

/// One-shot listener rule: close after a valid callback or the timeout. Probes
/// (favicon, wrong path, wrong method, no code/error) are not `served`.
///
/// LAW: oauth_listener_stops_after_one
/// LAW: oauth_listener_stops_on_timeout
/// LAW: oauth_listener_waits
/// LAW: oauth_listener_probe_waits
pub fn listener_should_stop(served: bool, timed_out: bool) -> bool {
    served || timed_out
}

/// A request counts as the OAuth callback only when it is a GET to
/// `/callback` carrying `code` or `error`. One-to-one Rust mirror of
/// `callback_counts` in `spec/LAWS.bend`.
///
/// LAW: oauth_callback_counts_valid
/// LAW: oauth_callback_counts_probe
/// LAW: oauth_callback_counts_wrong_method
/// LAW: oauth_callback_counts_wrong_path
pub fn callback_counts(method_get: bool, path_callback: bool, has_code_or_error: bool) -> bool {
    method_get && path_callback && has_code_or_error
}

/// PKCE method. Rust mirror of `pkce_method_choice` in `spec/LAWS.bend`.
///
/// LAW: pkce_uses_s256
pub fn pkce_method() -> &'static str {
    PKCE_METHOD
}

/// The verifier must be 43-128 characters (RFC 7636). Rust mirror of
/// `pkce_len_ok` in `spec/LAWS.bend`.
///
/// LAW: pkce_len_accepts_min
/// LAW: pkce_len_accepts_max
/// LAW: pkce_len_rejects_short
/// LAW: pkce_len_rejects_long
pub fn pkce_verifier_len_ok(len: usize) -> bool {
    (43..=128).contains(&len)
}

/// `base64url_nopad(sha256(verifier))`, the S256 PKCE challenge.
pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// First free index in the fixed loopback list. Rust mirror of `pick_port` in
/// `spec/LAWS.bend`; `None` means every port is busy, which the caller turns
/// into a clear error.
///
/// LAW: oauth_port_first_when_free
/// LAW: oauth_port_first_free
/// LAW: oauth_port_none_errors
pub fn pick_loopback_port(free: &[bool]) -> Option<usize> {
    free.iter().position(|is_free| *is_free)
}

/// Bind the first free fixed loopback port, on `127.0.0.1` only. Every port is
/// probed first so the choice is exactly `pick_loopback_port`; the unselected
/// listeners are dropped.
fn bind_loopback() -> Result<(TcpListener, u16), OAuthError> {
    let mut listeners: Vec<Option<TcpListener>> = Vec::with_capacity(LOOPBACK_PORTS.len());
    for port in LOOPBACK_PORTS {
        listeners.push(TcpListener::bind(("127.0.0.1", *port)).ok());
    }
    let free: Vec<bool> = listeners.iter().map(Option::is_some).collect();
    let Some(index) = pick_loopback_port(&free) else {
        return Err(OAuthError::NoLoopbackPort);
    };
    let listener = listeners
        .get_mut(index)
        .and_then(Option::take)
        .ok_or(OAuthError::NoLoopbackPort)?;
    let port = LOOPBACK_PORTS.get(index).copied().ok_or(OAuthError::NoLoopbackPort)?;
    Ok((listener, port))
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
    #[error("all Slack loopback callback ports 53682-53686 are busy; close the app using one and retry")]
    NoLoopbackPort,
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
    let (listener, port) = bind_loopback()?;
    // One value for authorize and exchange, so Slack's byte-for-byte redirect
    // match holds. In release builds it is the HTTPS relay page; debug builds
    // may use the direct loopback redirect.
    let redirect_uri = redirect_uri_for(app.redirect_mode, port)?;
    let random = random_hex(16)?;
    let state = oauth_state_for(port, &random);
    if oauth_state_port(&state) != Some(port) {
        return Err(OAuthError::Config(String::from(
            "oauth state does not carry the bound port",
        )));
    }
    let verifier = random_hex(32)?;
    if !pkce_verifier_len_ok(verifier.len()) {
        return Err(OAuthError::Config(String::from(
            "pkce verifier length is outside 43..=128",
        )));
    }
    let challenge = pkce_challenge(&verifier);
    let authorize = authorize_url(app, &redirect_uri, &state, &challenge)?;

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
    challenge: &str,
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
            ("code_challenge", challenge),
            ("code_challenge_method", pkce_method()),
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
                // Probes (favicon, wrong path/method, silence) are answered and
                // dropped; only a valid callback counts as served.
                if let Some(callback) = handle_connection(&mut stream)
                    && listener_should_stop(true, false)
                {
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

fn handle_connection(stream: &mut TcpStream) -> Option<CallbackParams> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(CALLBACK_READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CALLBACK_READ_TIMEOUT));
    let mut request = String::new();
    let read = {
        let mut reader = BufReader::new(&*stream).take(MAX_REQUEST_BYTES);
        reader.read_line(&mut request)
    };
    // A silent or broken client is a probe: give up on this connection, keep
    // waiting for the real callback.
    if read.is_err() {
        return None;
    }
    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next()?;
    let path_callback = target
        .split_once('?')
        .map_or(target, |(path, _)| path)
        == "/callback";
    let params = callback_params(target);
    let has_code_or_error = params
        .as_ref()
        .is_some_and(|params| params.code.is_some() || params.error.is_some());
    if callback_counts(method == "GET", path_callback, has_code_or_error) {
        respond(stream, "200 OK", RETURN_PAGE);
        params
    } else {
        respond(stream, "404 Not Found", NOT_FOUND_PAGE);
        None
    }
}

fn callback_params(target: &str) -> Option<CallbackParams> {
    let (_, query) = target.split_once('?')?;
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
    if params.code.is_none() && params.error.is_none() {
        None
    } else {
        Some(params)
    }
}

fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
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
