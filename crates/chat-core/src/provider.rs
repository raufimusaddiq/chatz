//! Provider boundary. L4 is enforced by the `ConnectedToken` capability: its
//! constructor is private to this crate, the only issuer checks `AuthState`, and
//! `ChatProvider::send_text` cannot be called without one.

use std::fmt;
use std::marker::PhantomData;

use crate::model::{Platform, RoomId};

/// Proof that `platform` is currently connected. The type parameter `P` lets a
/// provider pin the token to its own marker type, so a token minted for one
/// provider is not interchangeable with another at the call site.
pub struct ConnectedToken<P> {
    platform: Platform,
    _marker: PhantomData<fn() -> P>,
}

impl<P> ConnectedToken<P> {
    /// Sole constructor. `pub(crate)` so external crates cannot forge a token;
    /// [`crate::state::AppState::connected`] is the only gate and it checks the
    /// slot's auth state first.
    pub(crate) fn grant(platform: Platform) -> Self {
        Self {
            platform,
            _marker: PhantomData,
        }
    }

    pub fn platform(&self) -> Platform {
        self.platform
    }
}

impl<P> fmt::Debug for ConnectedToken<P> {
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
}

/// Implemented by each platform provider. Sending is impossible without a
/// [`ConnectedToken`], which cannot be constructed outside this crate.
pub trait ChatProvider {
    type Platform;

    fn send_text(
        &self,
        token: &ConnectedToken<Self::Platform>,
        room: &RoomId,
        text: &str,
    ) -> Result<(), CoreError>;
}
