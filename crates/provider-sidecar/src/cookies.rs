//! Encrypted at-rest storage for the Instagram session cookies.
//!
//! The cookie string equals full Instagram account access, so it follows the
//! T-8 session scheme: [`MAGIC`] + [`session_crypto::BACKEND`] + an encrypted
//! payload (DPAPI on Windows, keyring + XChaCha20-Poly1305 elsewhere). Writes
//! are atomic, and a decrypt failure leaves the file untouched. The raw value
//! is never logged; the caller's `CookieJar` only exposes a redacted Debug.

use std::path::Path;

use session_crypto::AtRestError;

const MAGIC: &[u8] = b"CHMXIGC1";
const KEYRING_USER: &str = "instagram-cookies";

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

fn aad() -> Vec<u8> {
    let mut header = Vec::with_capacity(MAGIC.len().saturating_add(1));
    header.extend_from_slice(MAGIC);
    header.push(session_crypto::BACKEND);
    header
}

/// Encrypt and atomically persist one cookie string.
pub fn save_cookies(path: &Path, raw: &str) -> Result<(), CookieError> {
    let header = aad();
    let mut file_bytes = Vec::with_capacity(header.len().saturating_add(raw.len() + 64));
    file_bytes.extend_from_slice(&header);
    file_bytes.extend_from_slice(&session_crypto::encrypt(
        raw.as_bytes(),
        KEYRING_USER,
        &header,
    )?);
    session_crypto::write_atomic(path, &file_bytes).map_err(CookieError::from)
}

/// Read and decrypt the cookie string. `None` only when the file does not
/// exist. A corrupt or foreign file is a loud error and is never rewritten.
pub fn load_cookies(path: &Path) -> Result<Option<String>, CookieError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(CookieError::Io(error.to_string())),
    };
    let payload = bytes.strip_prefix(MAGIC).ok_or_else(|| {
        CookieError::Format(String::from(
            "cookie file is not encrypted by this app; refusing to overwrite it",
        ))
    })?;
    let plain = session_crypto::decrypt(payload, KEYRING_USER, &aad())?;
    String::from_utf8(plain)
        .map(Some)
        .map_err(|_| CookieError::Format(String::from("decrypted cookie file is not UTF-8")))
}
