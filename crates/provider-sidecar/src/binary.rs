//! Embedded-sidecar extraction and hash verification (T-16, BLUEPRINT 8C.4).
//!
//! Release builds carry the per-OS Go binary inside the app. Before every
//! spawn the on-disk file is hashed; only a sha256 match runs as-is. A missing
//! or tampered file is rewritten from the image with an atomic tmp+rename, so a
//! tampered binary is never executed. Debug builds may instead run a
//! developer-built sidecar found by [`crate::find_binary`].

use std::fs;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::SidecarError;

/// Mirrors `SidecarSource` in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidecarSource {
    Embedded,
    Override,
    None,
}

/// Mirrors `SidecarFileState` in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidecarFileState {
    Missing,
    Matches,
    Differs,
}

/// Mirrors `SidecarSpawnAction` in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidecarSpawnAction {
    RunExisting,
    ExtractThenRun,
    Refuse,
}

/// The spawn policy. A tampered embedded file is re-extracted, never run; a
/// debug override is trusted; no source at all refuses to spawn.
///
/// LAW: sidecar_spawn_runs_only_matching
/// LAW: sidecar_spawn_reextracts_on_mismatch
/// LAW: sidecar_spawn_extracts_when_missing
/// LAW: sidecar_spawn_override_runs
/// LAW: sidecar_spawn_refuses_without_source
pub fn sidecar_spawn_action(
    source: SidecarSource,
    file: SidecarFileState,
) -> SidecarSpawnAction {
    match source {
        SidecarSource::Embedded => match file {
            SidecarFileState::Matches => SidecarSpawnAction::RunExisting,
            SidecarFileState::Missing | SidecarFileState::Differs => {
                SidecarSpawnAction::ExtractThenRun
            }
        },
        SidecarSource::Override => SidecarSpawnAction::RunExisting,
        SidecarSource::None => SidecarSpawnAction::Refuse,
    }
}

/// Ensures `binary` is safe to run: verifies the sha256 against `image` and
/// re-extracts on a miss. Called before every spawn.
pub fn ensure_binary(binary: &Path, image: Option<&[u8]>) -> Result<(), SidecarError> {
    let source = match image {
        Some(_) => SidecarSource::Embedded,
        None if binary.is_file() => SidecarSource::Override,
        None => SidecarSource::None,
    };
    let file = match image {
        Some(bytes) => file_state(binary, bytes),
        None => SidecarFileState::Missing,
    };
    match sidecar_spawn_action(source, file) {
        SidecarSpawnAction::RunExisting => Ok(()),
        SidecarSpawnAction::ExtractThenRun => match image {
            Some(bytes) => write_atomic(binary, bytes),
            None => Err(SidecarError::BinaryNotFound),
        },
        SidecarSpawnAction::Refuse => Err(SidecarError::BinaryNotFound),
    }
}

fn file_state(binary: &Path, image: &[u8]) -> SidecarFileState {
    let Ok(on_disk) = fs::read(binary) else {
        return SidecarFileState::Missing;
    };
    if digest(&on_disk) == digest(image) {
        SidecarFileState::Matches
    } else {
        SidecarFileState::Differs
    }
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn write_atomic(binary: &Path, bytes: &[u8]) -> Result<(), SidecarError> {
    if let Some(parent) = binary.parent() {
        fs::create_dir_all(parent).map_err(io)?;
    }
    let tmp = binary.with_extension("tmp");
    fs::write(&tmp, bytes).map_err(io)?;
    fs::rename(&tmp, binary).map_err(io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(binary, fs::Permissions::from_mode(0o755)).map_err(io)?;
    }
    Ok(())
}

fn io(error: std::io::Error) -> SidecarError {
    SidecarError::Io(error.to_string())
}
