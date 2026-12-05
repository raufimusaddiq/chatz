//! Encrypted at-rest storage plus guided-import parsing for Meta session
//! cookies (Instagram and Messenger).
//!
//! A cookie string equals full account access, so it follows the T-8 session
//! scheme: [`magic`] + [`session_crypto::BACKEND`] + an encrypted payload
//! (DPAPI on Windows, keyring + XChaCha20-Poly1305 elsewhere). Writes are
//! atomic, and a decrypt failure leaves the file untouched. Raw values are
//! never logged; the caller's `CookieJar` only exposes a redacted Debug.
//!
//! The parser accepts the four honest import formats: a whole Cookie header,
//! Netscape `cookies.txt`, a JSON export, or a `Copy as cURL` command. It never
//! reads a browser profile from disk.

use std::collections::BTreeMap;
use std::path::Path;

use chat_core::Platform;
use session_crypto::AtRestError;

#[derive(Debug, thiserror::Error)]
pub enum CookieError {
    #[error("cookie file io: {0}")]
    Io(String),
    #[error("cookie file format: {0}")]
    Format(String),
}

impl From<AtRestError> for CookieError {
    fn from(error: AtRestError) -> Self {
        match error {
            AtRestError::Io(message)
            | AtRestError::Crypto(message)
            | AtRestError::KeyStore(message) => Self::Io(message),
            AtRestError::Format(message) => Self::Format(message),
        }
    }
}

fn magic(platform: Platform) -> &'static [u8] {
    match platform {
        Platform::Messenger => b"CHMXMSC1",
        // Instagram keeps T-14's exact file format.
        _ => b"CHMXIGC1",
    }
}

fn keyring_user(platform: Platform) -> &'static str {
    match platform {
        Platform::Messenger => "messenger-cookies",
        _ => "instagram-cookies",
    }
}

fn aad(platform: Platform) -> Vec<u8> {
    let header = magic(platform);
    let mut out = Vec::with_capacity(header.len().saturating_add(1));
    out.extend_from_slice(header);
    out.push(session_crypto::BACKEND);
    out
}

/// Encrypt and atomically persist one canonical cookie string.
pub fn save_cookies(path: &Path, platform: Platform, raw: &str) -> Result<(), CookieError> {
    let header = aad(platform);
    let mut file_bytes = Vec::with_capacity(header.len().saturating_add(raw.len() + 64));
    file_bytes.extend_from_slice(&header);
    file_bytes.extend_from_slice(&session_crypto::encrypt(
        raw.as_bytes(),
        keyring_user(platform),
        &header,
    )?);
    session_crypto::write_atomic(path, &file_bytes).map_err(CookieError::from)
}

/// Read and decrypt a cookie string. `None` only when the file does not exist.
/// A corrupt or foreign file is a loud error and is never rewritten.
pub fn load_cookies(path: &Path, platform: Platform) -> Result<Option<String>, CookieError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(CookieError::Io(error.to_string())),
    };
    let payload = bytes.strip_prefix(magic(platform)).ok_or_else(|| {
        CookieError::Format(String::from(
            "cookie file is not encrypted by this app; refusing to overwrite it",
        ))
    })?;
    let plain = session_crypto::decrypt(payload, keyring_user(platform), &aad(platform))?;
    String::from_utf8(plain)
        .map(Some)
        .map_err(|_| CookieError::Format(String::from("decrypted cookie file is not UTF-8")))
}

/// Instagram's required set: sessionid, csrftoken, ds_user_id. Mirrors
/// `ig_cookie_ok` in spec/LAWS.bend.
///
/// LAW: ig_cookie_missing_session
/// LAW: ig_cookie_missing_csrf
/// LAW: ig_cookie_missing_user
/// LAW: ig_cookie_complete
pub fn ig_cookie_ok(has_session: bool, has_csrf: bool, has_user: bool) -> bool {
    has_session && has_csrf && has_user
}

/// Messenger's required set: xs, c_user, datr. Mirrors `messenger_cookie_ok`.
///
/// LAW: messenger_cookie_missing_xs
/// LAW: messenger_cookie_missing_user
/// LAW: messenger_cookie_missing_datr
/// LAW: messenger_cookie_complete
pub fn messenger_cookie_ok(has_xs: bool, has_user: bool, has_datr: bool) -> bool {
    has_xs && has_user && has_datr
}

fn required_present(platform: Platform, pairs: &BTreeMap<String, String>) -> bool {
    match platform {
        Platform::Messenger => messenger_cookie_ok(
            pairs.contains_key("xs"),
            pairs.contains_key("c_user"),
            pairs.contains_key("datr"),
        ),
        _ => ig_cookie_ok(
            pairs.contains_key("sessionid"),
            pairs.contains_key("csrftoken"),
            pairs.contains_key("ds_user_id"),
        ),
    }
}

/// Parse any supported import format, drop empty pairs, and validate the
/// platform's required cookies. Returns the canonical `name=value; ...` form.
/// Import limits: a browser cookie header is small. Rejecting early keeps a
/// paste or a malicious export from allocating an unbounded map.
pub const MAX_COOKIE_INPUT_BYTES: usize = 64 * 1024;
pub const MAX_COOKIE_COUNT: usize = 200;
pub const MAX_COOKIE_VALUE_BYTES: usize = 4096;
pub const MAX_COOKIE_NAME_BYTES: usize = 256;

pub fn parse_cookie_input(platform: Platform, raw: &str) -> Result<String, CookieError> {
    if raw.len() > MAX_COOKIE_INPUT_BYTES {
        return Err(CookieError::Format(format!(
            "cookie import is larger than {MAX_COOKIE_INPUT_BYTES} bytes"
        )));
    }
    let trimmed = raw.trim();
    let trimmed = match trimmed.get(..7) {
        Some(prefix) if prefix.eq_ignore_ascii_case("cookie:") => {
            trimmed.get(7..).unwrap_or("").trim_start()
        }
        _ => trimmed,
    };
    if trimmed.is_empty() {
        return Err(CookieError::Format(String::from("cookie import is empty")));
    }
    let mut pairs = BTreeMap::new();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        parse_json(trimmed, &mut pairs)?;
    } else if looks_like_curl(trimmed) {
        parse_curl(trimmed, &mut pairs)?;
    } else if trimmed.contains('\t') {
        parse_cookies_txt(trimmed, &mut pairs)?;
    } else {
        parse_header(trimmed, &mut pairs)?;
    }
    if pairs.len() > MAX_COOKIE_COUNT {
        return Err(CookieError::Format(format!(
            "cookie import has more than {MAX_COOKIE_COUNT} cookies"
        )));
    }
    if pairs.is_empty() {
        return Err(CookieError::Format(String::from(
            "no cookies found in the pasted input",
        )));
    }
    if !required_present(platform, &pairs) {
        return Err(CookieError::Format(match platform {
            Platform::Messenger => {
                String::from("missing required Messenger cookies: xs, c_user and datr")
            }
            _ => String::from(
                "missing required Instagram cookies: sessionid, csrftoken and ds_user_id",
            ),
        }));
    }
    let mut out = String::new();
    for (name, value) in pairs {
        if !out.is_empty() {
            out.push_str("; ");
        }
        out.push_str(&name);
        out.push('=');
        out.push_str(&value);
    }
    Ok(out)
}

fn looks_like_curl(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.starts_with("curl ") || lower.contains(" curl ") || lower.contains("--cookie")
}

fn push_pair(
    pairs: &mut BTreeMap<String, String>,
    name: &str,
    value: &str,
) -> Result<(), CookieError> {
    let name = name
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .to_ascii_lowercase();
    let value = value.trim().trim_matches('"').trim_matches('\'');
    if name.len() > MAX_COOKIE_NAME_BYTES || value.len() > MAX_COOKIE_VALUE_BYTES {
        return Err(CookieError::Format(String::from(
            "a cookie name or value exceeds the import limit",
        )));
    }
    if !name.is_empty() && !value.is_empty() {
        pairs.insert(name, value.to_owned());
    }
    Ok(())
}

fn parse_header(raw: &str, pairs: &mut BTreeMap<String, String>) -> Result<(), CookieError> {
    for field in raw.split([';', '\n', '\r']) {
        if let Some((name, value)) = field.split_once('=') {
            push_pair(pairs, name, value)?;
        }
    }
    Ok(())
}

fn parse_cookies_txt(raw: &str, pairs: &mut BTreeMap<String, String>) -> Result<(), CookieError> {
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split('\t');
        let name = fields.nth(5);
        let value = fields.next();
        if let (Some(name), Some(value)) = (name, value) {
            push_pair(pairs, name, value)?;
        }
    }
    Ok(())
}

fn parse_json(raw: &str, pairs: &mut BTreeMap<String, String>) -> Result<(), CookieError> {
    let value: serde_json::Value = serde_json::from_str(raw)
        .map_err(|error| CookieError::Format(format!("cookie JSON is invalid: {error}")))?;
    let array = match &value {
        serde_json::Value::Array(items) => items,
        serde_json::Value::Object(map) => match map.get("cookies") {
            Some(serde_json::Value::Array(items)) => items,
            _ => {
                for (name, value) in map {
                    if let Some(value) = value.as_str() {
                        push_pair(pairs, name, value)?;
                    }
                }
                return Ok(());
            }
        },
        _ => {
            return Err(CookieError::Format(String::from(
                "cookie JSON must be an object or array",
            )));
        }
    };
    for item in array {
        let name = item.get("name").and_then(serde_json::Value::as_str);
        let value = item.get("value").and_then(serde_json::Value::as_str);
        if let (Some(name), Some(value)) = (name, value) {
            push_pair(pairs, name, value)?;
        }
    }
    Ok(())
}

fn parse_curl(raw: &str, pairs: &mut BTreeMap<String, String>) -> Result<(), CookieError> {
    let lower = raw.to_ascii_lowercase();
    if let Some(at) = lower.find("cookie:")
        && let Some(header) = raw.get(at + "cookie:".len()..)
    {
        let end = header.find(['"', '\'', '\n']).unwrap_or(header.len());
        if let Some(value) = header.get(..end) {
            parse_header(value, pairs)?;
            return Ok(());
        }
    }
    for flag in ["-b", "--cookie"] {
        if let Some(at) = lower.find(flag)
            && let Some(rest) = raw.get(at + flag.len()..)
        {
            let rest = rest.trim_start();
            let rest = rest.strip_prefix('=').unwrap_or(rest);
            let rest = rest.trim_start();
            let end = rest.find(['"', '\'', '\n']).unwrap_or(rest.len());
            if let Some(value) = rest.get(..end) {
                parse_header(value, pairs)?;
                return Ok(());
            }
        }
    }
    Err(CookieError::Format(String::from(
        "cURL input has no Cookie header or -b/--cookie value",
    )))
}
