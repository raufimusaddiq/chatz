//! Session storage for the Telegram provider.
//!
//! `FileSession` implements `grammers_session::Session` over a JSON snapshot.
//! The snapshot holds the MTProto auth key (inside `DcOption`), which equals
//! full account access, so the file is encrypted at rest before it reaches the
//! disk:
//!
//! - Windows: Windows DPAPI (`CryptProtectData`, user scope) through the safe
//!   `windows-dpapi` crate. No FFI in this crate.
//! - Linux/macOS: a random 256-bit key lives in the OS keychain (the `keyring`
//!   crate) and encrypts the file with XChaCha20-Poly1305.
//!
//! On-disk layout: `MAGIC` + backend byte + backend payload. A legacy plaintext
//! JSON session is read once, re-encrypted with the OS store, and replaced in
//! place. A decryption failure is a hard error: the file is never wiped.
//!
//! Writes are atomic (sibling temp file + `sync_all` + rename) and no key
//! material is ever formatted.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use grammers_client::session::types::{
    ChannelState, DcOption, PeerId, PeerInfo, UpdateState, UpdatesState,
};
use grammers_client::session::{BoxFuture, Session, SessionData};
use serde::{Deserialize, Serialize};
use session_crypto::AtRestError;

/// Marks an encrypted session and lets a legacy plaintext JSON file be detected
/// unambiguously.
const MAGIC: &[u8] = b"CHMXTGS1";

/// Backend marker written after [`MAGIC`]. A file from another OS store gets a
/// clear error instead of being misread.
const BACKEND: u8 = session_crypto::BACKEND;

/// Keychain entry used on Linux/macOS. The value is a 32-byte key as hex.
const KEYRING_USER: &str = "telegram-session";

/// Errors from the encrypted session file. No variant carries key material.
#[derive(Debug, thiserror::Error)]
pub enum SessionFileError {
    #[error("session lock poisoned")]
    Poisoned,
    #[error("session io: {0}")]
    Io(String),
    #[error("session json: {0}")]
    Json(String),
    #[error("session format: {0}")]
    Format(String),
    #[error("session crypto: {0}")]
    Crypto(String),
    #[error("session key store: {0}")]
    KeyStore(String),
}

impl From<AtRestError> for SessionFileError {
    fn from(error: AtRestError) -> Self {
        match error {
            AtRestError::Io(message) => Self::Io(message),
            AtRestError::Format(message) => Self::Format(message),
            AtRestError::Crypto(message) => Self::Crypto(message),
            AtRestError::KeyStore(message) => Self::KeyStore(message),
        }
    }
}

/// Serializable snapshot of everything grammers needs to resume a login.
#[derive(Serialize, Deserialize)]
pub(crate) struct SessionSnapshot {
    home_dc: i32,
    dc_options: Vec<DcOption>,
    peer_infos: Vec<PeerInfo>,
    updates_state: UpdatesState,
}

// DcOption carries the MTProto auth key. Never expose it through Debug.
impl std::fmt::Debug for SessionSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionSnapshot")
            .field("home_dc", &self.home_dc)
            .field("dc_options", &"<redacted>")
            .field("peer_infos", &self.peer_infos.len())
            .finish()
    }
}

impl Default for SessionSnapshot {
    fn default() -> Self {
        Self::from(SessionData::default())
    }
}

impl From<SessionData> for SessionSnapshot {
    fn from(data: SessionData) -> Self {
        Self {
            home_dc: data.home_dc,
            dc_options: data.dc_options.into_values().collect(),
            peer_infos: data.peer_infos.into_values().collect(),
            updates_state: data.updates_state,
        }
    }
}

/// At-rest state of the session file. Rust mirror of
/// `spec/LAWS.bend` `SessionFileState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionFileState {
    Missing,
    Plain,
    Encrypted,
    Corrupt,
}

/// Event applied to the session file. Rust mirror of
/// `spec/LAWS.bend` `SessionFileEvent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionFileEvent {
    Load,
    Save,
    LoadFails,
}

/// One-to-one Rust mirror of `next_session_file` in `spec/LAWS.bend`.
///
/// LAW: session_load_fails_keeps_file
/// LAW: session_plain_migrates
/// LAW: session_save_encrypts
pub(crate) fn next_session_file(
    state: SessionFileState,
    event: SessionFileEvent,
) -> SessionFileState {
    match state {
        SessionFileState::Missing => match event {
            SessionFileEvent::Load => SessionFileState::Missing,
            SessionFileEvent::Save => SessionFileState::Encrypted,
            SessionFileEvent::LoadFails => SessionFileState::Missing,
        },
        SessionFileState::Plain => match event {
            SessionFileEvent::Load => SessionFileState::Encrypted,
            SessionFileEvent::Save => SessionFileState::Encrypted,
            SessionFileEvent::LoadFails => SessionFileState::Plain,
        },
        SessionFileState::Encrypted => match event {
            SessionFileEvent::Load => SessionFileState::Encrypted,
            SessionFileEvent::Save => SessionFileState::Encrypted,
            SessionFileEvent::LoadFails => SessionFileState::Encrypted,
        },
        SessionFileState::Corrupt => match event {
            SessionFileEvent::Load => SessionFileState::Corrupt,
            SessionFileEvent::Save => SessionFileState::Encrypted,
            SessionFileEvent::LoadFails => SessionFileState::Corrupt,
        },
    }
}

/// `session_load_fails_keeps_file`: a failed load/decrypt must leave the stored
/// state exactly as observed. Returns that state only when it equals `observed`;
/// otherwise a state-machine error, so a failure can never silently rewrite it.
fn failed_load_state(observed: SessionFileState) -> Result<SessionFileState, SessionFileError> {
    let failed = next_session_file(observed, SessionFileEvent::LoadFails);
    if failed == observed {
        Ok(failed)
    } else {
        Err(SessionFileError::Format(String::from(
            "session state machine: a failed load changed the stored state",
        )))
    }
}

/// File-backed session. grammers' SQLite storage pulls a second bundled libsql
/// SQLite into the binary, which collides at link time with chat-core's
/// rusqlite. A JSON snapshot of the same `SessionData` avoids that and still
/// survives a restart; it lives beside the config and is gitignored.
#[derive(Debug)]
pub(crate) struct FileSession {
    path: PathBuf,
    data: Mutex<SessionSnapshot>,
}

impl FileSession {
    pub(crate) fn open(path: PathBuf) -> Result<Self, SessionFileError> {
        let data = match load_session(&path)? {
            Some(raw) => serde_json::from_slice(&raw)
                .map_err(|error| SessionFileError::Json(error.to_string()))?,
            // No file yet: a fresh login. `load_session` above already fails
            // loudly on any read error, so None cannot hide a permission or
            // lock problem that would let the next persist overwrite a real
            // session.
            None => SessionSnapshot::default(),
        };
        Ok(Self {
            path,
            data: Mutex::new(data),
        })
    }

    /// Crash-safe replace: write a sibling temp file, fsync it, then rename
    /// over the target. rename replaces atomically on Windows, so a crash
    /// leaves either the old session or the new one, never a truncated key.
    fn persist(&self, data: &SessionSnapshot) -> Result<(), SessionFileError> {
        let raw =
            serde_json::to_vec(data).map_err(|error| SessionFileError::Json(error.to_string()))?;
        // `session_save_encrypts`: Save yields Encrypted for every prior state.
        // A FileSession only persists after open, whose successful state is
        // Encrypted; the result of the transition decides whether to write.
        let next = next_session_file(SessionFileState::Encrypted, SessionFileEvent::Save);
        match next {
            SessionFileState::Encrypted => save_session(&self.path, &raw),
            _ => Err(SessionFileError::Format(String::from(
                "session state machine: a save did not yield an encrypted file",
            ))),
        }
    }
}

impl Session for FileSession {
    type Error = SessionFileError;

    fn home_dc_id(&self) -> Result<i32, SessionFileError> {
        Ok(self
            .data
            .lock()
            .map_err(|_| SessionFileError::Poisoned)?
            .home_dc)
    }

    fn set_home_dc_id(&self, dc_id: i32) -> BoxFuture<'_, Result<(), SessionFileError>> {
        Box::pin(async move {
            let mut data = self.data.lock().map_err(|_| SessionFileError::Poisoned)?;
            data.home_dc = dc_id;
            self.persist(&data)
        })
    }

    fn dc_option(&self, dc_id: i32) -> Result<Option<DcOption>, SessionFileError> {
        Ok(self
            .data
            .lock()
            .map_err(|_| SessionFileError::Poisoned)?
            .dc_options
            .iter()
            .find(|option| option.id == dc_id)
            .cloned())
    }

    fn set_dc_option(&self, dc_option: &DcOption) -> BoxFuture<'_, Result<(), SessionFileError>> {
        let option = dc_option.clone();
        Box::pin(async move {
            let mut data = self.data.lock().map_err(|_| SessionFileError::Poisoned)?;
            data.dc_options.retain(|known| known.id != option.id);
            data.dc_options.push(option);
            self.persist(&data)
        })
    }

    fn peer(&self, peer: PeerId) -> BoxFuture<'_, Result<Option<PeerInfo>, SessionFileError>> {
        Box::pin(async move {
            let data = self.data.lock().map_err(|_| SessionFileError::Poisoned)?;
            Ok(data
                .peer_infos
                .iter()
                .find(|info| info.id() == peer)
                .cloned())
        })
    }

    fn cache_peer(&self, peer: PeerInfo) -> BoxFuture<'_, Result<(), SessionFileError>> {
        Box::pin(async move {
            let mut data = self.data.lock().map_err(|_| SessionFileError::Poisoned)?;
            data.peer_infos.retain(|known| known.id() != peer.id());
            data.peer_infos.push(peer);
            self.persist(&data)
        })
    }

    fn updates_state(&self) -> BoxFuture<'_, Result<UpdatesState, SessionFileError>> {
        Box::pin(async move {
            Ok(self
                .data
                .lock()
                .map_err(|_| SessionFileError::Poisoned)?
                .updates_state
                .clone())
        })
    }

    fn set_update_state(&self, update: UpdateState) -> BoxFuture<'_, Result<(), SessionFileError>> {
        Box::pin(async move {
            let mut data = self.data.lock().map_err(|_| SessionFileError::Poisoned)?;
            match update {
                UpdateState::All(state) => data.updates_state = state,
                UpdateState::Primary { pts, date, seq } => {
                    data.updates_state.pts = pts;
                    data.updates_state.date = date;
                    data.updates_state.seq = seq;
                }
                UpdateState::Secondary { qts } => data.updates_state.qts = qts,
                UpdateState::Channel { id, pts } => {
                    data.updates_state.channels.retain(|state| state.id != id);
                    data.updates_state.channels.push(ChannelState { id, pts });
                }
            }
            self.persist(&data)
        })
    }
}

/// Encrypt `plaintext` and replace `path` atomically.
/// Mirrors `session_save_encrypts` in `spec/LAWS.bend`: the result is always
/// `SessionFileState::Encrypted`, never plaintext.
pub fn save_session(path: &Path, plaintext: &[u8]) -> Result<(), SessionFileError> {
    let header = aad();
    let mut file_bytes = Vec::with_capacity(header.len().saturating_add(plaintext.len() + 64));
    file_bytes.extend_from_slice(&header);
    file_bytes.extend_from_slice(&session_crypto::encrypt(plaintext, KEYRING_USER, &header)?);
    session_crypto::write_atomic(path, &file_bytes).map_err(SessionFileError::from)
}

/// Read and decrypt a session. Returns `None` only when the file does not
/// exist. A legacy plaintext JSON file is migrated in place.
///
/// The branch below is the Rust mirror of `next_session_file(_, Load)` and
/// `next_session_file(_, LoadFails)` in `spec/LAWS.bend`. Laws:
/// `session_load_fails_keeps_file`, `session_plain_migrates`.
pub fn load_session(path: &Path) -> Result<Option<Vec<u8>>, SessionFileError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return match next_session_file(SessionFileState::Missing, SessionFileEvent::Load) {
                SessionFileState::Missing => Ok(None),
                _ => Err(SessionFileError::Format(String::from(
                    "session state machine: missing load did not stay missing",
                ))),
            };
        }
        Err(error) => return Err(SessionFileError::Io(error.to_string())),
    };

    let observed = if bytes.strip_prefix(MAGIC).is_some() {
        SessionFileState::Encrypted
    } else if serde_json::from_slice::<serde_json::Value>(&bytes)
        .is_ok_and(|value| value.is_object())
    {
        SessionFileState::Plain
    } else {
        SessionFileState::Corrupt
    };

    let next = next_session_file(observed, SessionFileEvent::Load);

    match observed {
        SessionFileState::Missing => Err(SessionFileError::Format(String::from(
            "session state machine: a present file cannot load as missing",
        ))),
        SessionFileState::Encrypted => match next {
            SessionFileState::Encrypted => {
                let payload = bytes.strip_prefix(MAGIC).ok_or_else(|| {
                    SessionFileError::Format(String::from("encrypted session is truncated"))
                })?;
                match session_crypto::decrypt(payload, KEYRING_USER, &aad()) {
                    Ok(plain) => Ok(Some(plain)),
                    Err(error) => {
                        // `session_load_fails_keeps_file`: observe the same
                        // state and write nothing.
                        failed_load_state(observed)?;
                        Err(error.into())
                    }
                }
            }
            _ => Err(SessionFileError::Format(String::from(
                "session state machine: an encrypted load did not stay encrypted",
            ))),
        },
        SessionFileState::Plain => match next {
            // `session_plain_migrates`: migrate only because the Load
            // transition says the result is Encrypted.
            SessionFileState::Encrypted => match save_session(path, &bytes) {
                Ok(()) => Ok(Some(bytes)),
                Err(error) => {
                    // A failed migration leaves the original file in place.
                    failed_load_state(observed)?;
                    Err(error)
                }
            },
            _ => Err(SessionFileError::Format(String::from(
                "session state machine: a plaintext load did not migrate to encrypted",
            ))),
        },
        SessionFileState::Corrupt => {
            // `session_load_fails_keeps_file`: never overwrite a corrupt or
            // foreign file.
            failed_load_state(observed)?;
            Err(SessionFileError::Format(String::from(
                "session file is neither encrypted by this app nor legacy JSON; refusing to overwrite it",
            )))
        }
    }
}

/// Header bytes authenticated as AEAD associated data, so tampering with the
/// magic or backend byte makes decryption fail instead of being accepted.
fn aad() -> Vec<u8> {
    let mut header = Vec::with_capacity(MAGIC.len().saturating_add(1));
    header.extend_from_slice(MAGIC);
    header.push(BACKEND);
    header
}
