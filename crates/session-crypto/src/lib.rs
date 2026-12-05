#![forbid(unsafe_code)]

//! Shared at-rest encryption for secrets this app keeps on disk: the Telegram
//! MTProto session (T-8) and the Instagram session cookies (T-14).
//!
//! - Windows: Windows DPAPI (`CryptProtectData`, user scope) through the safe
//!   `windows-dpapi` crate. No FFI in this crate.
//! - Linux/macOS: a random 256-bit key lives in the OS keychain (the `keyring`
//!   crate) and encrypts the payload with XChaCha20-Poly1305. One key per
//!   `key_name`, so the session and the cookies never share a key.
//!
//! On-disk layout is owned by the caller: `MAGIC` + [`BACKEND`] + [`encrypt`]
//! output. [`decrypt`] expects the backend byte first, so a payload from
//! another OS store is rejected instead of misread. Writes are atomic (sibling
//! temp file + `sync_all` + rename) and no key material is ever formatted.

use std::io::Write;
use std::path::Path;

/// Backend marker written after the caller's magic. A file from another OS
/// store gets a clear error instead of being misread.
#[cfg(windows)]
pub const BACKEND: u8 = b'D';
#[cfg(not(windows))]
pub const BACKEND: u8 = b'K';

/// Keychain service used on Linux/macOS.
#[cfg(not(windows))]
const KEYRING_SERVICE: &str = "ChatMux";

/// Nonce length for XChaCha20-Poly1305.
#[cfg(not(windows))]
const NONCE_LEN: usize = 24;

/// Errors from the at-rest layer. No variant carries plaintext or key material.
#[derive(Debug, thiserror::Error)]
pub enum AtRestError {
    #[error("at-rest io: {0}")]
    Io(String),
    #[error("at-rest format: {0}")]
    Format(String),
    #[error("at-rest crypto: {0}")]
    Crypto(String),
    #[error("at-rest key store: {0}")]
    KeyStore(String),
}

/// Encrypt `plaintext`. `aad` is caller-owned associated data (usually the
/// magic + backend header) authenticated alongside the ciphertext.
pub fn encrypt(plaintext: &[u8], key_name: &str, aad: &[u8]) -> Result<Vec<u8>, AtRestError> {
    encrypt_platform(plaintext, key_name, aad)
}

/// Decrypt a payload that starts with [`BACKEND`].
pub fn decrypt(payload: &[u8], key_name: &str, aad: &[u8]) -> Result<Vec<u8>, AtRestError> {
    decrypt_platform(payload, key_name, aad)
}

/// Crash-safe replace: write a sibling temp file, fsync it, then rename over
/// the target. A crash leaves either the old file or the new one, never a
/// truncated secret.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<(), AtRestError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| AtRestError::Io(error.to_string()))?;
    }
    let tmp = path.with_extension("secret.tmp");
    {
        let mut file =
            std::fs::File::create(&tmp).map_err(|error| AtRestError::Io(error.to_string()))?;
        file.write_all(data)
            .map_err(|error| AtRestError::Io(error.to_string()))?;
        file.sync_all()
            .map_err(|error| AtRestError::Io(error.to_string()))?;
    }
    std::fs::rename(&tmp, path).map_err(|error| AtRestError::Io(error.to_string()))
}

#[cfg(windows)]
fn encrypt_platform(
    plaintext: &[u8],
    _key_name: &str,
    _aad: &[u8],
) -> Result<Vec<u8>, AtRestError> {
    windows_dpapi::encrypt_data(plaintext, windows_dpapi::Scope::User, None)
        .map_err(|error| AtRestError::Crypto(format!("DPAPI encrypt failed: {error}")))
}

#[cfg(windows)]
fn decrypt_platform(payload: &[u8], _key_name: &str, _aad: &[u8]) -> Result<Vec<u8>, AtRestError> {
    let (backend, protected) = payload
        .split_first()
        .ok_or_else(|| AtRestError::Format(String::from("encrypted payload is truncated")))?;
    if *backend != BACKEND {
        return Err(AtRestError::Format(String::from(
            "secret was encrypted with a different OS key store; refusing to overwrite it",
        )));
    }
    windows_dpapi::decrypt_data(protected, windows_dpapi::Scope::User, None).map_err(|error| {
        AtRestError::Crypto(format!(
            "DPAPI decrypt failed (wrong Windows user/machine or corrupted file): {error}"
        ))
    })
}

#[cfg(not(windows))]
fn encrypt_platform(plaintext: &[u8], key_name: &str, aad: &[u8]) -> Result<Vec<u8>, AtRestError> {
    use chacha20poly1305::aead::{Aead, Payload};
    use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};

    let key = keyring_key(key_name)?;
    let cipher = XChaCha20Poly1305::new(&key.into());
    let mut nonce = [0_u8; NONCE_LEN];
    getrandom::getrandom(&mut nonce)
        .map_err(|error| AtRestError::Crypto(format!("secret nonce: {error}")))?;
    let ciphertext = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| AtRestError::Crypto(String::from("secret encryption failed")))?;

    let mut payload = Vec::with_capacity(NONCE_LEN.saturating_add(ciphertext.len()));
    payload.extend_from_slice(&nonce);
    payload.extend_from_slice(&ciphertext);
    Ok(payload)
}

#[cfg(not(windows))]
fn decrypt_platform(payload: &[u8], key_name: &str, aad: &[u8]) -> Result<Vec<u8>, AtRestError> {
    use chacha20poly1305::aead::{Aead, Payload};
    use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};

    let (backend, rest) = payload
        .split_first()
        .ok_or_else(|| AtRestError::Format(String::from("encrypted payload is truncated")))?;
    if *backend != BACKEND {
        return Err(AtRestError::Format(String::from(
            "secret was encrypted with a different OS key store; refusing to overwrite it",
        )));
    }
    let nonce = rest
        .get(..NONCE_LEN)
        .ok_or_else(|| AtRestError::Format(String::from("encrypted payload is truncated")))?;
    let ciphertext = rest
        .get(NONCE_LEN..)
        .ok_or_else(|| AtRestError::Format(String::from("encrypted payload is truncated")))?;
    let key = keyring_key(key_name)?;
    let cipher = XChaCha20Poly1305::new(&key.into());
    cipher
        .decrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| {
            AtRestError::Crypto(String::from(
                "secret decrypt failed (wrong OS keychain key or corrupted file); refusing to overwrite it",
            ))
        })
}

#[cfg(not(windows))]
fn keyring_key(key_name: &str) -> Result<[u8; 32], AtRestError> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, key_name)
        .map_err(|error| AtRestError::KeyStore(format!("open OS keychain: {error}")))?;
    match entry.get_password() {
        Ok(hex) => decode_key(&hex),
        Err(keyring::Error::NoEntry) => {
            let mut key = [0_u8; 32];
            getrandom::getrandom(&mut key)
                .map_err(|error| AtRestError::KeyStore(format!("secret key: {error}")))?;
            entry
                .set_password(&encode_hex(&key))
                .map_err(|error| AtRestError::KeyStore(format!("store secret key: {error}")))?;
            Ok(key)
        }
        Err(error) => Err(AtRestError::KeyStore(format!(
            "read OS keychain key: {error}"
        ))),
    }
}

#[cfg(not(windows))]
fn encode_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(not(windows))]
fn decode_key(hex: &str) -> Result<[u8; 32], AtRestError> {
    let raw = hex.as_bytes();
    if raw.len() != 64 {
        return Err(AtRestError::KeyStore(String::from(
            "OS keychain key is not 32 bytes",
        )));
    }
    let mut key = Vec::with_capacity(32);
    for pair in raw.chunks(2) {
        let (high, low) = match pair {
            [high, low] => (*high, *low),
            _ => {
                return Err(AtRestError::KeyStore(String::from(
                    "OS keychain key is malformed",
                )));
            }
        };
        key.push((hex_nibble(high)? << 4) | hex_nibble(low)?);
    }
    key.try_into()
        .map_err(|_| AtRestError::KeyStore(String::from("OS keychain key is not 32 bytes")))
}

#[cfg(not(windows))]
fn hex_nibble(byte: u8) -> Result<u8, AtRestError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(AtRestError::KeyStore(String::from(
            "OS keychain key is not hex",
        ))),
    }
}
