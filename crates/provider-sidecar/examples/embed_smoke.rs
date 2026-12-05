//! Runtime check for the embedded-sidecar extract/verify policy (T-16). Not a
//! unit test: run with `cargo run -p provider-sidecar --example embed_smoke`.
//!
//! Proves, on a fake image (no Go toolchain needed):
//!   * a missing file is extracted from the image,
//!   * a matching file is left alone,
//!   * a tampered file is NOT run; it is re-extracted and the tamper is gone,
//!   * without an image a missing binary is refused,
//!   * the pure decision matches every law branch.

use std::error::Error;
use std::fs;

use provider_sidecar::binary::{
    SidecarFileState, SidecarSource, SidecarSpawnAction, ensure_binary, sidecar_spawn_action,
};

fn check(condition: bool, message: &str) -> Result<(), Box<dyn Error>> {
    if condition {
        Ok(())
    } else {
        Err(message.to_owned().into())
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let temp = std::env::temp_dir().join(format!("chatmux-embed-smoke-{}", std::process::id()));
    fs::create_dir_all(&temp)?;
    let binary = temp.join("bin").join("wa-sidecar");

    let image = b"fake-sidecar-image-v1".as_slice();

    // 1) Missing -> extracted with exactly the image bytes.
    check(
        ensure_binary(&binary, Some(image)).is_ok(),
        "a missing binary must be extracted from the image",
    )?;
    check(
        fs::read(&binary)? == image,
        "the extracted file must equal the image bytes",
    )?;

    // 2) Matching -> untouched (same contents).
    check(
        ensure_binary(&binary, Some(image)).is_ok(),
        "a matching binary must run as-is",
    )?;
    check(
        fs::read(&binary)? == image,
        "a matching binary must not be rewritten",
    )?;

    // 3) Tampered -> re-extracted before it could run; the tamper is gone.
    fs::write(&binary, b"tampered")?;
    check(
        ensure_binary(&binary, Some(image)).is_ok(),
        "a tampered binary must be re-extracted, not refused at this layer",
    )?;
    check(
        fs::read(&binary)? == image,
        "a tampered binary must be replaced by the image, never run",
    )?;

    // 4) No image and no file -> refused (release has no override).
    let absent = temp.join("bin").join("absent-sidecar");
    check(
        ensure_binary(&absent, None).is_err(),
        "without an image a missing binary must be refused",
    )?;

    // 5) No image but a developer-built file -> the debug override runs it.
    check(
        ensure_binary(&binary, None).is_ok(),
        "a debug override file must run as-is",
    )?;

    // 6) Pure decision mirrors every law branch.
    check(
        sidecar_spawn_action(SidecarSource::Embedded, SidecarFileState::Matches)
            == SidecarSpawnAction::RunExisting,
        "matching embedded file must run",
    )?;
    check(
        sidecar_spawn_action(SidecarSource::Embedded, SidecarFileState::Differs)
            == SidecarSpawnAction::ExtractThenRun,
        "tampered embedded file must be re-extracted",
    )?;
    check(
        sidecar_spawn_action(SidecarSource::Embedded, SidecarFileState::Missing)
            == SidecarSpawnAction::ExtractThenRun,
        "missing embedded file must be extracted",
    )?;
    check(
        sidecar_spawn_action(SidecarSource::Override, SidecarFileState::Differs)
            == SidecarSpawnAction::RunExisting,
        "the debug override must run as-is",
    )?;
    check(
        sidecar_spawn_action(SidecarSource::None, SidecarFileState::Missing)
            == SidecarSpawnAction::Refuse,
        "no source must refuse a spawn",
    )?;

    let _ = fs::remove_dir_all(&temp);
    println!("embed_smoke: OK");
    Ok(())
}
