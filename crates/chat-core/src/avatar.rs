//! Avatar identity and fetch policy (T-45).
//!
//! An [`AvatarRef`] is what a platform reports for one owner (a room, a group,
//! a channel or a sender): a version id and where the small photo lives. The
//! download itself rides T-32's [`crate::media::MediaService`] as
//! [`crate::media::MediaVariant::Avatar`]; [`AvatarQueue`] is the fetch policy:
//! visible owners only, a per-tick budget, and a refetch only when the platform
//! reports a new version. The laws in `spec/LAWS.bend` (`avatar_version_refresh`,
//! `avatar_fetch_visible_only`, `avatar_fallback_initials`) are mirrored 1-to-1
//! by [`avatar_needs_fetch`], [`avatar_budget`] and [`avatar_face`].

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::media::{MediaKind, MediaRef, MediaSource, MAX_AVATAR_BYTES};
use crate::model::{MessageId, Platform, RoomId};

/// How many owners one tick may ask for. A big WhatsApp account has thousands;
/// only the visible list and the open room's senders ever ask.
pub const AVATAR_TICK_BUDGET: usize = 16;

/// What the avatar slot draws: the decoded image, or initials on a stable
/// colour. Mirrors `avatar_face` in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvatarFace {
    Image,
    Initials,
}

/// Whether one reported avatar version needs a fetch: an uncached owner always
/// does, a cached one only when the version changed. Mirrors
/// `avatar_needs_fetch` in `spec/LAWS.bend`.
///
/// LAW: avatar_version_refresh
pub fn avatar_needs_fetch(cached: Option<&str>, reported: &str) -> bool {
    cached.is_none_or(|version| version != reported)
}

/// How many owners one tick fetches: the visible set, capped by the budget.
/// Mirrors `avatar_budget` in `spec/LAWS.bend`.
///
/// LAW: avatar_fetch_visible_only
pub fn avatar_budget(visible: usize, budget: usize) -> usize {
    visible.min(budget)
}

/// The face the avatar slot draws. A missing or failed image never draws a
/// broken image. Mirrors `avatar_face` in `spec/LAWS.bend`.
///
/// LAW: avatar_fallback_initials
pub fn avatar_face(has_image: bool, failed: bool) -> AvatarFace {
    if has_image && !failed {
        AvatarFace::Image
    } else {
        AvatarFace::Initials
    }
}

/// One visible owner the UI asks the queue about, with the version the platform
/// currently reports. Owned ids so the queue outlives any one room's borrow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvatarOwner {
    pub platform: Platform,
    pub room: RoomId,
    pub version: String,
}

/// What a platform reports for one owner's avatar. `url` may carry a signed
/// token (WhatsApp/IG): [`fmt::Debug`] hides it when it does, so a log line
/// never echoes the signature.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvatarRef {
    pub platform: Platform,
    pub owner: RoomId,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl fmt::Debug for AvatarRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let url = match &self.url {
            Some(url) if url.contains('?') => String::from("<redacted>"),
            Some(url) => url.clone(),
            None => String::from("<none>"),
        };
        f.debug_struct("AvatarRef")
            .field("platform", &self.platform)
            .field("owner", &self.owner)
            .field("version", &self.version)
            .field("url", &url)
            .finish()
    }
}

impl AvatarRef {
    /// The media ref the download service and disk cache key on. The version is
    /// part of the message id, so a new version is a new cache key (the old one
    /// is evicted by the normal LRU) and the same version never refetches.
    pub fn media_ref(&self) -> MediaRef {
        MediaRef {
            platform: self.platform,
            room_id: self.owner.clone(),
            message_id: MessageId::new(format!("avatar:{}:{}", self.owner.as_str(), self.version)),
            kind: MediaKind::Image,
            mime: None,
            size_bytes: None,
            width: None,
            height: None,
            duration_ms: None,
            file_name: None,
            thumbnail: None,
            source: match &self.url {
                Some(url) => MediaSource::Url { url: url.clone() },
                None => MediaSource::Handle {
                    locator: format!("avatar:{}:{}", self.owner.as_str(), self.version),
                },
            },
        }
    }

    /// Whether a reported version differs from the cached one (or none cached).
    pub fn needs_fetch(&self, cached: Option<&str>) -> bool {
        avatar_needs_fetch(cached, &self.version)
    }
}

/// Stable version hash from an avatar URL, stripping any signed query string
/// (`?...`) so rotating CDN tokens on the same image never trigger a refetch
/// and query secrets never enter a version or log line.
pub fn url_path_version(url: &str) -> String {
    use sha2::{Digest, Sha256};
    let path = url.split('?').next().unwrap_or(url);
    let digest = Sha256::digest(path.as_bytes());
    let mut out = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Visible-only, budgeted, version-deduped avatar fetch planner.
///
/// `tick` is called with the owners visible in the room list (plus the open
/// room's senders) and returns the owners to fetch this tick: at most
/// [`AVATAR_TICK_BUDGET`], none already confirmed at the reported version, none
/// inside a failure backoff. A version becomes known only through [`confirm`],
/// so a failed fetch is retryable later; the known set is bounded by dropping
/// owners unseen for [`RETAIN_TICKS`] ticks. The returned refs are what the
/// integration ticket routes to the media service; [`confirm`] and
/// [`mark_failed`] are its report-backs.
#[derive(Debug)]
pub struct AvatarQueue {
    budget: usize,
    clock: u64,
    known: BTreeMap<(Platform, RoomId), Known>,
}

/// One owner's fetch state. `version` is the CONFIRMED version only.
#[derive(Debug)]
struct Known {
    version: Option<String>,
    last_seen: u64,
    fails: u32,
    retry_at: u64,
}

/// Ticks an owner may go unseen before its state is dropped.
const RETAIN_TICKS: u64 = 64;
/// Base backoff in ticks for a failed fetch; doubles per failure, capped.
const RETRY_BACKOFF: u64 = 8;

impl AvatarQueue {
    pub fn new() -> Self {
        Self {
            budget: AVATAR_TICK_BUDGET,
            clock: 0,
            known: BTreeMap::new(),
        }
    }

    fn entry(&mut self, key: (Platform, RoomId)) -> &mut Known {
        let clock = self.clock;
        self.known
            .entry(key)
            .or_insert_with(move || Known {
                version: None,
                last_seen: clock,
                fails: 0,
                retry_at: 0,
            })
    }

    /// The owners to fetch this tick, in the given (visible) order.
    pub fn tick(&mut self, visible: &[AvatarOwner]) -> Vec<AvatarOwner> {
        self.clock = self.clock.saturating_add(1);
        let cutoff = self.clock.saturating_sub(RETAIN_TICKS);
        self.known.retain(|_, entry| entry.last_seen >= cutoff);
        let stale: Vec<&AvatarOwner> = visible
            .iter()
            .filter(|owner| {
                let clock = self.clock;
                let entry = self.entry((owner.platform, owner.room.clone()));
                entry.last_seen = clock;
                if clock < entry.retry_at {
                    return false;
                }
                avatar_needs_fetch(entry.version.as_deref(), &owner.version)
            })
            .collect();
        let count = avatar_budget(stale.len(), self.budget);
        stale.into_iter().take(count).cloned().collect()
    }

    /// The consumer reports a successful fetch: the version becomes known and
    /// the failure counter resets.
    pub fn confirm(&mut self, owner: &AvatarOwner) {
        let clock = self.clock;
        let entry = self.entry((owner.platform, owner.room.clone()));
        entry.version = Some(owner.version.clone());
        entry.fails = 0;
        entry.retry_at = 0;
        entry.last_seen = clock;
    }

    /// The consumer reports a failed fetch: retryable later, with backoff.
    pub fn mark_failed(&mut self, owner: &AvatarOwner) {
        let clock = self.clock;
        let entry = self.entry((owner.platform, owner.room.clone()));
        entry.fails = entry.fails.saturating_add(1);
        let step = 1u64 << entry.fails.min(4);
        entry.retry_at = clock.saturating_add(RETRY_BACKOFF * step);
        entry.last_seen = clock;
    }

    /// The version an owner's avatar is confirmed at, if any.
    pub fn known_version(&self, platform: Platform, room: &RoomId) -> Option<&str> {
        self.known
            .get(&(platform, room.clone()))
            .and_then(|entry| entry.version.as_deref())
    }

    /// The per-download byte cap the avatar variant rides at.
    pub fn cap_bytes(&self) -> u64 {
        MAX_AVATAR_BYTES
    }
}

impl Default for AvatarQueue {
    fn default() -> Self {
        Self::new()
    }
}