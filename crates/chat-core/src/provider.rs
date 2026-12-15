//! Provider boundary. L4 is enforced by the `ConnectedToken` capability: its
//! constructor is private to this crate, the only issuer checks `AuthState`, and
//! `ChatProvider::send_text` cannot be called without one. The token borrows the
//! issuing `PlatformSlot`, so it cannot be held across a `reduce()` that
//! disconnects the platform.

use std::fmt;
use std::marker::PhantomData;
use std::path::Path;

use crate::model::{MessageId, Platform, RoomId};
use crate::state::PlatformSlot;

/// Proof that `platform` is currently connected.
///
/// It borrows the slot it was issued from, so Rust rejects any attempt to keep
/// it alive across a `&mut AppState` call (including a disconnect). It is
/// deliberately not `Clone` or `Copy`: one token per borrow, no stale copies.
pub struct ConnectedToken<'a, P> {
    platform: Platform,
    _slot: &'a PlatformSlot,
    _marker: PhantomData<fn() -> P>,
}

impl<'a, P> ConnectedToken<'a, P> {
    /// Sole constructor. `pub(crate)` so external crates cannot forge a token;
    /// [`crate::state::AppState::connected`] is the only gate and it checks the
    /// slot's auth state first.
    pub(crate) fn grant(platform: Platform, slot: &'a PlatformSlot) -> Self {
        Self {
            platform,
            _slot: slot,
            _marker: PhantomData,
        }
    }

    pub fn platform(&self) -> Platform {
        self.platform
    }
}

impl<P> fmt::Debug for ConnectedToken<'_, P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectedToken")
            .field("platform", &self.platform)
            .finish()
    }
}

/// Failures at the provider/core boundary.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("provider is not connected for {0:?}")]
    NotConnected(Platform),
    #[error("unknown platform in storage: {0}")]
    UnknownPlatform(String),
    #[error("unknown message status in storage: {0}")]
    UnknownStatus(String),
    #[error("storage error: {0}")]
    Store(String),
    #[error("json error: {0}")]
    Json(String),
    #[error("provider error: {0}")]
    Provider(String),
}

/// Implemented by each platform provider. Sending is impossible without a
/// [`ConnectedToken`], which cannot be constructed outside this crate.
pub trait ChatProvider {
    type Platform;

    /// T-29: whether this platform can send files. Telegram, WhatsApp, Slack,
    /// Instagram and Messenger all can: the Meta platforms upload through
    /// messagix's Mercury endpoint (every media type the pinned library
    /// accepts: image, video, audio and document). The UI checks this before
    /// opening the file picker; `app_ui::platform_supports_files` is the
    /// per-platform gate that mirrors it.
    const SUPPORTS_FILES: bool = false;

    /// Enqueues one text send and returns the provider's request id, which
    /// routes the ack/failure back to the optimistic local row (T-29 send
    /// pipeline). `reply_to` is the message being replied to, when any.
    fn send_text(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        text: &str,
        reply_to: Option<&MessageId>,
    ) -> Result<MessageId, CoreError>;

    /// T-29: enqueues one file send (a document) and returns the request id.
    fn send_file(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        path: &Path,
    ) -> Result<MessageId, CoreError>;

    /// T-29: outbound typing presence. Providers without a typing concept
    /// keep the default no-op.
    fn send_typing(
        &self,
        _token: &ConnectedToken<'_, Self::Platform>,
        _room: &RoomId,
        _typing: bool,
    ) -> Result<(), CoreError> {
        Ok(())
    }

    /// Item 9: whether this platform can send/receive message emoji
    /// reactions. The UI checks this before dispatching a reaction, so an
    /// unsupported platform reports instead of silently doing nothing.
    const SUPPORTS_REACTIONS: bool = false;

    /// Item 9: set or clear one emoji reaction on a message. `present` is
    /// the target state (true adds, false removes); `sender` is the target
    /// message's author, which WhatsApp needs to key the reaction. Providers
    /// without a reaction primitive keep the default error, so the call can
    /// never be a silent no-op.
    fn set_reaction(
        &self,
        _token: &ConnectedToken<'_, Self::Platform>,
        _room: &RoomId,
        _message_id: &MessageId,
        _sender: Option<&RoomId>,
        _emoji: &str,
        _present: bool,
    ) -> Result<(), CoreError> {
        Err(CoreError::Provider(String::from(
            "emoji reactions are not supported",
        )))
    }
}
