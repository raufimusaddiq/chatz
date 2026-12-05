//! Developer Slack app identity: OAuth client id/secret and the app-level token
//! for Socket Mode. Nothing here is user-facing, and nothing is committed.
//!
//! Resolution order is runtime env, then `slack.json` in the app data dir, then
//! the pair baked into release builds with `option_env!`, exactly like the
//! Telegram credentials (T-9). End users never see these values: they click
//! "Sign in with Slack" and the OAuth code flow supplies their token.

use std::path::PathBuf;
#[cfg(debug_assertions)]
use std::path::Path;

use directories::ProjectDirs;

use crate::oauth::RedirectMode;

/// Runtime overrides for developers. Release builds bake the `CHATZ_*` values.
#[cfg(debug_assertions)]
const ENV_CLIENT_ID: &str = "SLACK_CLIENT_ID";
#[cfg(debug_assertions)]
const ENV_CLIENT_SECRET: &str = "SLACK_CLIENT_SECRET";
#[cfg(debug_assertions)]
const ENV_APP_TOKEN: &str = "SLACK_APP_TOKEN";

const BAKED_CLIENT_ID: Option<&str> = option_env!("CHATZ_SLACK_CLIENT_ID");
const BAKED_CLIENT_SECRET: Option<&str> = option_env!("CHATZ_SLACK_CLIENT_SECRET");
const BAKED_APP_TOKEN: Option<&str> = option_env!("CHATZ_SLACK_APP_TOKEN");

/// Slack's OAuth v2 authorize endpoint. The redirect is the HTTPS relay page,
/// which forwards to the loopback listener for exactly one request.
pub const AUTHORIZE_URL: &str = "https://slack.com/oauth/v2/authorize";

/// Failures resolving the developer app identity.
#[derive(Debug, thiserror::Error)]
pub enum SlackAppError {
    #[error("this build has no Slack app: set CHATZ_SLACK_CLIENT_ID when building, or override with SLACK_CLIENT_ID or slack.json")]
    MissingClientId,
    #[error("slack config io: {0}")]
    Io(String),
    #[error("slack config: {0}")]
    Config(String),
}

/// Which source a credential value came from. Rust mirror of `SlackCredSource`
/// in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlackCredSource {
    Env,
    File,
    Baked,
    Missing,
}

/// One-to-one Rust mirror of `slack_cred_source` in `spec/LAWS.bend`.
///
/// `debug` is `cfg!(debug_assertions)` at the real call site. Release builds
/// ignore the env and `slack.json` overrides, so only the baked identity is
/// used.
///
/// LAW: slack_cred_env_wins
/// LAW: slack_cred_file_beats_baked
/// LAW: slack_cred_baked_last_resort
/// LAW: slack_cred_none_missing
/// LAW: slack_release_ignores_overrides
/// LAW: slack_release_unbaked_missing
pub fn slack_cred_source(debug: bool, env: bool, file: bool, baked: bool) -> SlackCredSource {
    if !debug {
        return if baked {
            SlackCredSource::Baked
        } else {
            SlackCredSource::Missing
        };
    }
    if env {
        SlackCredSource::Env
    } else if file {
        SlackCredSource::File
    } else if baked {
        SlackCredSource::Baked
    } else {
        SlackCredSource::Missing
    }
}

/// Developer app identity plus where the OAuth result is stored.
#[derive(Clone)]
pub struct SlackAppConfig {
    pub(crate) client_id: String,
    pub(crate) client_secret: Option<String>,
    pub(crate) app_token: Option<String>,
    pub(crate) data_dir: PathBuf,
    pub(crate) authorize_url: String,
    /// Testing only: point the token exchange at a fake loopback server.
    pub(crate) api_base_url: Option<String>,
    /// Relay page (the default in every build) or direct loopback redirect
    /// (explicit dev opt-in for a separate app with loopback URLs registered).
    pub(crate) redirect_mode: RedirectMode,
}

impl std::fmt::Debug for SlackAppConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlackAppConfig")
            .field("client_id", &self.client_id)
            .field("client_secret", &self.client_secret.as_ref().map(|_| "<redacted>"))
            .field("app_token", &self.app_token.as_ref().map(|_| "<redacted>"))
            .field("data_dir", &self.data_dir)
            .finish()
    }
}

impl SlackAppConfig {
    /// Explicit identity (tests and embedders). The real app uses [`load`].
    pub fn new(
        client_id: impl Into<String>,
        client_secret: Option<String>,
        app_token: Option<String>,
        data_dir: PathBuf,
    ) -> Self {
        Self {
            client_id: client_id.into(),
            client_secret: clean(client_secret),
            app_token: clean(app_token),
            data_dir,
            authorize_url: AUTHORIZE_URL.to_owned(),
            api_base_url: None,
            redirect_mode: RedirectMode::default_for_build(),
        }
    }

    /// Point both halves of the OAuth flow at explicit endpoints. Used by the
    /// offline smoke; production keeps the defaults.
    pub fn with_endpoints(mut self, authorize_url: impl Into<String>, api_base_url: impl Into<String>) -> Self {
        self.authorize_url = authorize_url.into();
        self.api_base_url = Some(api_base_url.into());
        self
    }

    /// Override the redirect target (offline smoke; a dev-only loopback opt-in
    /// that needs a separate Slack app with loopback URLs registered). Never
    /// the default.
    pub fn with_redirect_mode(mut self, mode: RedirectMode) -> Self {
        self.redirect_mode = mode;
        self
    }

    /// Resolve the developer identity in debug builds (env > `slack.json` >
    /// baked). Release builds use the baked identity only.
    pub fn load() -> Result<Self, SlackAppError> {
        let data_dir = app_data_dir();
        let debug = cfg!(debug_assertions);

        #[cfg(debug_assertions)]
        let (env_id, env_secret, env_app, file) = {
            let env = |key: &str| std::env::var(key).ok();
            let env_id = env(ENV_CLIENT_ID);
            let env_secret = env(ENV_CLIENT_SECRET);
            let env_app = env(ENV_APP_TOKEN);
            // An env override must work even when the file is missing or broken.
            let all_env = [&env_id, &env_secret, &env_app]
                .iter()
                .all(|value| clean((*value).clone()).is_some());
            let file = if all_env {
                FileConfig::default()
            } else {
                read_file(&data_dir)?
            };
            (env_id, env_secret, env_app, file)
        };
        // Release builds ignore the env and slack.json overrides entirely.
        #[cfg(not(debug_assertions))]
        let (env_id, env_secret, env_app, file): (
            Option<String>,
            Option<String>,
            Option<String>,
            FileConfig,
        ) = {
            let _ = &data_dir;
            (None, None, None, FileConfig::default())
        };

        let client_id = pick_value(debug, env_id, file.client_id.clone(), BAKED_CLIENT_ID)
            .ok_or(SlackAppError::MissingClientId)?;
        let client_secret =
            pick_value(debug, env_secret, file.client_secret.clone(), BAKED_CLIENT_SECRET);
        let app_token = pick_value(debug, env_app, file.app_token.clone(), BAKED_APP_TOKEN);

        Ok(Self {
            client_id,
            client_secret,
            app_token,
            data_dir,
            authorize_url: AUTHORIZE_URL.to_owned(),
            api_base_url: None,
            redirect_mode: RedirectMode::default_for_build(),
        })
    }

    /// True when the binary carries a baked Slack client id, so end users never
    /// see developer setup text.
    pub fn has_baked_credentials() -> bool {
        BAKED_CLIENT_ID.is_some_and(|value| !value.trim().is_empty())
    }

    /// Encrypted OAuth result (user/bot tokens). Never committed.
    pub fn tokens_path(&self) -> PathBuf {
        self.data_dir.join("slack.tokens")
    }
}

/// Presence of one value in each source. The winning source is
/// [`slack_cred_source`]; inputs are explicit so the smoke proves the order
/// without touching the process environment.
fn pick_value(
    debug: bool,
    env: Option<String>,
    file: Option<String>,
    baked: Option<&str>,
) -> Option<String> {
    let env = clean(env);
    let file = clean(file);
    let baked = clean(baked.map(str::to_owned));
    match slack_cred_source(debug, env.is_some(), file.is_some(), baked.is_some()) {
        SlackCredSource::Env => env,
        SlackCredSource::File => file,
        SlackCredSource::Baked => baked,
        SlackCredSource::Missing => None,
    }
}

fn clean(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[derive(Default)]
struct FileConfig {
    client_id: Option<String>,
    client_secret: Option<String>,
    app_token: Option<String>,
}

#[cfg(debug_assertions)]
fn read_file(dir: &Path) -> Result<FileConfig, SlackAppError> {
    let path = dir.join("slack.json");
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(FileConfig::default()),
        Err(error) => return Err(SlackAppError::Io(error.to_string())),
    };
    let value: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|error| SlackAppError::Config(format!("slack.json: {error}")))?;
    Ok(FileConfig {
        client_id: string_field(&value, "client_id"),
        client_secret: string_field(&value, "client_secret"),
        app_token: string_field(&value, "app_token"),
    })
}

#[cfg(debug_assertions)]
fn string_field(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

fn app_data_dir() -> PathBuf {
    ProjectDirs::from("", "", "ChatMux")
        .map(|dirs| dirs.data_local_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".chatmux"))
}
