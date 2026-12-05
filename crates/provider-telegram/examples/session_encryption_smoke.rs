//! Runtime check for encrypted session storage. Not a unit test: run with
//! `cargo run -p provider-telegram --example session_encryption_smoke`.
//!
//! Uses a temp dir and fake bytes only. Never touches %APPDATA%\ChatMux.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use provider_telegram::session::{load_session, save_session};

/// Fake MTProto auth key marker; must never appear in the file on disk.
const FAKE_SECRET: &str = "FAKE-MTPROTO-AUTH-KEY-DO-NOT-LEAK";
const FAKE_PLAINTEXT: &str = r#"{"home_dc":2,"dc_options":[{"id":2,"ip":"149.154.167.51","port":443,"secret":"FAKE-MTPROTO-AUTH-KEY-DO-NOT-LEAK"}],"peer_infos":[],"updates_state":{}}"#;
const FAKE_LEGACY: &str = r#"{"home_dc":4,"dc_options":[],"peer_infos":[],"updates_state":{}}"#;

fn check(condition: bool, message: &str) -> Result<(), Box<dyn Error>> {
    if condition {
        Ok(())
    } else {
        Err(message.to_owned().into())
    }
}

fn scratch_dir() -> Result<PathBuf, Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!(
        "chatz-tg-session-smoke-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|window| window == needle)
}

fn roundtrip(dir: &Path) -> Result<(), Box<dyn Error>> {
    let path = dir.join("telegram.session");
    save_session(&path, FAKE_PLAINTEXT.as_bytes())?;

    let raw = fs::read(&path)?;
    check(
        !contains(&raw, FAKE_PLAINTEXT.as_bytes()),
        "encrypted file must not contain the plaintext session",
    )?;
    check(
        !contains(&raw, FAKE_SECRET.as_bytes()),
        "encrypted file must not contain the auth key",
    )?;
    check(
        raw != FAKE_PLAINTEXT.as_bytes(),
        "encrypted file must differ from plaintext",
    )?;

    let loaded = load_session(&path)?.ok_or("saved session must load")?;
    check(
        loaded == FAKE_PLAINTEXT.as_bytes(),
        "loaded bytes must equal the original plaintext",
    )?;

    let tmp = path.with_extension("session.tmp");
    check(!tmp.exists(), "atomic write must not leave a temp file")?;
    Ok(())
}

fn migration(dir: &Path) -> Result<(), Box<dyn Error>> {
    let path = dir.join("legacy.session");
    fs::write(&path, FAKE_LEGACY.as_bytes())?;

    let loaded = load_session(&path)?.ok_or("legacy session must load")?;
    check(
        loaded == FAKE_LEGACY.as_bytes(),
        "migration must return the original bytes",
    )?;

    let raw = fs::read(&path)?;
    check(
        !contains(&raw, FAKE_LEGACY.as_bytes()),
        "migration must replace the plaintext file with ciphertext",
    )?;
    let again = load_session(&path)?.ok_or("migrated session must load")?;
    check(
        again == FAKE_LEGACY.as_bytes(),
        "migrated session must round-trip",
    )?;
    Ok(())
}

fn failures_are_safe(dir: &Path) -> Result<(), Box<dyn Error>> {
    // Corrupt ciphertext: load fails and the file is not modified.
    let path = dir.join("corrupt.session");
    save_session(&path, FAKE_PLAINTEXT.as_bytes())?;
    let mut raw = fs::read(&path)?;
    let middle = raw.len() / 2;
    if let Some(byte) = raw.get_mut(middle) {
        *byte ^= 0xff;
    } else {
        return Err("encrypted file must not be empty".into());
    }
    fs::write(&path, &raw)?;
    check(
        load_session(&path).is_err(),
        "corrupted ciphertext must fail loudly",
    )?;
    check(
        fs::read(&path)? == raw,
        "a decrypt failure must not wipe or rewrite the session",
    )?;

    // Tampered header: flip the first magic byte of an encrypted file. The
    // load must fail cleanly and leave the file alone on every OS path.
    let tampered = dir.join("header.session");
    save_session(&tampered, FAKE_PLAINTEXT.as_bytes())?;
    let mut raw = fs::read(&tampered)?;
    if let Some(byte) = raw.first_mut() {
        *byte ^= 0xff;
    } else {
        return Err("encrypted file must not be empty".into());
    }
    fs::write(&tampered, &raw)?;
    check(
        load_session(&tampered).is_err(),
        "a tampered header must fail cleanly",
    )?;
    check(
        fs::read(&tampered)? == raw,
        "a tampered header must not be rewritten",
    )?;

    // Unrecognized file: not encrypted, not legacy JSON. Must not be replaced.
    let foreign = dir.join("foreign.session");
    fs::write(&foreign, b"not a chatmux session")?;
    check(
        load_session(&foreign).is_err(),
        "an unrecognized file must fail loudly",
    )?;
    check(
        fs::read(&foreign)? == b"not a chatmux session",
        "an unrecognized file must be left untouched",
    )?;

    // Missing file is still a fresh login, not an error.
    check(
        load_session(&dir.join("missing.session"))?.is_none(),
        "a missing session must load as None",
    )?;
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let dir = scratch_dir()?;
    roundtrip(&dir)?;
    migration(&dir)?;
    failures_are_safe(&dir)?;
    let _ = fs::remove_dir_all(&dir);
    println!("session_encryption_smoke: OK");
    Ok(())
}