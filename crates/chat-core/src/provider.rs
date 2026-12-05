//! Provider boundary. L4 is enforced by the `ConnectedToken` capability: its
//! constructor is private to this crate, the only issuer checks `AuthState`, and
//! `ChatProvider::send_text` cannot be called without one. The token borrows the
//! issuing `PlatformSlot`, so it cannot be held across a `reduce()` that
//! disconnects the platform.

use std::fmt;
use std::marker::PhantomData;

use crate::model::{Platform, RoomId};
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

    fn send_text(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        text: &str,
    ) -> Result<(), CoreError>;
}
