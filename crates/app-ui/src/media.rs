//! T-31: Chat media previews, lazy loading, inline playback, lightbox viewer,
//! context menu, and Save-as integration on top of `chat_core::media` and Rune.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chat_core::{
    DownloadEvent, DownloadState, MediaError, MediaKey, MediaKind, MediaRef, MediaVariant,
    MessageContent, MessageId, UnifiedMessage, auto_download_allowed, format_file_size,
    open_with_default_app, reveal_in_folder, transition_download,
};
use rune::{
    Color, Cx, Drag, El, FileDialogOptions, Icon as RuneIcon, Image, Key, KeyEvent, Phase,
    Player, PlayerState, PointerPress, SurfaceFit, Tx, col, el, icon, row, text,
};

static PLUS_GLYPH: RuneIcon = RuneIcon {
    name: "plus",
    view: 24.0,
    body: r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12h14"/><path d="M12 5v14"/></svg>"#,
};
use rune_kit::image_zoom::{self, ImageZoom, Preview};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, MenuItem, Progress,
    Loader, ProgressCircle, context_menu, file_icon,
};

use crate::design::controls::{self, Kind, Size};
use crate::design::feedback::{ToastKind, ToastSpec};
use crate::design::icons::Icon;
use crate::shell::AppTheme;
use crate::{Ui, WAKER};

/// Maximum number of items merged into one visual album grid.
const MAX_ALBUM_ITEMS: usize = 9;
/// Maximum timestamp distance between consecutive album items (ms).
const ALBUM_WINDOW_MS: i64 = 2_000;
/// Maximum width of inline image/video cards inside a bubble.
const MEDIA_MAX_W: f32 = 320.0;
/// Maximum height of an inline image/video box.
const MEDIA_MAX_H: f32 = 320.0;
/// Maximum side length of an unbubbled sticker.
const STICKER_MAX_SIDE: f32 = 164.0;
/// Cap on decoded image handles kept in UI state for the active room.
const MAX_CACHED_UI_IMAGES: usize = 128;

// ---------------------------------------------------------------------------
// Proven UI laws (spec/LAWS.bend)
// ---------------------------------------------------------------------------

/// Whether consecutive visual media messages from the same sender merge into
/// an album bubble: same sender, both visual media, within 2 seconds, and under
/// the 9-item cap. Mirrors `album_continues` in `spec/LAWS.bend`.
///
/// LAW: album_joins_within_window
/// LAW: album_stops_at_cap
/// LAW: album_non_visual_breaks
/// LAW: album_sender_change_breaks
/// LAW: album_over_window_breaks
pub fn album_continues(
    same_sender: bool,
    gap_ms: i64,
    both_visual: bool,
    count: usize,
) -> bool {
    same_sender
        && both_visual
        && (0..=ALBUM_WINDOW_MS).contains(&gap_ms)
        && count < MAX_ALBUM_ITEMS
}

/// Prev/next index navigation inside the image lightbox, clamped to `0..total`
/// without wrapping or underflowing. Mirrors `lightbox_step` in `spec/LAWS.bend`.
///
/// LAW: lightbox_prev_stops_at_zero
/// LAW: lightbox_prev_steps_back
/// LAW: lightbox_next_advances
/// LAW: lightbox_next_stops_at_end
pub fn lightbox_step(index: usize, total: usize, forward: bool) -> usize {
    if total == 0 {
        return 0;
    }
    if forward {
        index.saturating_add(1).min(total - 1)
    } else {
        index.saturating_sub(1)
    }
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct MediaTransfer {
    pub(crate) state: DownloadState,
    pub(crate) done: u64,
    pub(crate) total: u64,
    pub(crate) path: Option<PathBuf>,
    pub(crate) error: Option<String>,
}

impl Default for MediaTransfer {
    fn default() -> Self {
        Self {
            state: DownloadState::NotDownloaded,
            done: 0,
            total: 0,
            path: None,
            error: None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct LightboxItem {
    pub(crate) message_id: MessageId,
    pub(crate) media: Option<MediaRef>,
    pub(crate) key: Option<MediaKey>,
    pub(crate) display_name: String,
    pub(crate) caption: Option<String>,
}

#[derive(Clone)]
pub(crate) struct LightboxState {
    pub(crate) items: Vec<LightboxItem>,
    pub(crate) index: usize,
}

impl LightboxState {
    pub(crate) fn current(&self) -> Option<&LightboxItem> {
        self.items.get(self.index)
    }

    pub(crate) fn current_key(&self) -> Option<&MediaKey> {
        self.current().and_then(|item| item.key.as_ref())
    }
}

#[derive(Clone)]
pub(crate) struct MediaContextTarget {
    pub(crate) press: PointerPress,
    pub(crate) media: Option<MediaRef>,
    pub(crate) key: Option<MediaKey>,
    pub(crate) path: Option<PathBuf>,
    pub(crate) display_name: String,
    pub(crate) caption: Option<String>,
    pub(crate) message_id: MessageId,
}

#[derive(Default)]
pub(crate) struct MediaUiState {
    pub(crate) transfers: BTreeMap<MediaKey, MediaTransfer>,
    pub(crate) thumbs: BTreeMap<MediaKey, Image>,
    pub(crate) images: BTreeMap<MediaKey, Image>,
    pub(crate) players: BTreeMap<MediaKey, Player>,
    pub(crate) autoplay_on_ready: BTreeSet<MediaKey>,
    pub(crate) lightbox: Option<LightboxState>,
    pub(crate) lightbox_zoom: ImageZoom,
    pub(crate) context_menu: Option<MediaContextTarget>,
    #[cfg(debug_assertions)]
    pub(crate) demo_bytes: BTreeMap<MediaKey, Vec<u8>>,
}

impl MediaUiState {
    pub(crate) fn clear_cached_handles(&mut self) {
        self.images.clear();
        self.players.clear();
        for transfer in self.transfers.values_mut() {
            if transfer.state == DownloadState::Ready {
                transfer.state = DownloadState::NotDownloaded;
                transfer.path = None;
                transfer.done = 0;
            }
        }
    }

    pub(crate) fn reset_room_players(&mut self) {
        for player in self.players.values() {
            player.pause();
        }
        self.players.clear();
        self.context_menu = None;
    }

    fn bound_image_handles(&mut self) {
        while self.images.len() > MAX_CACHED_UI_IMAGES {
            let Some(first_key) = self.images.keys().next().cloned() else {
                break;
            };
            self.images.remove(&first_key);
        }
        while self.thumbs.len() > MAX_CACHED_UI_IMAGES {
            let Some(first_key) = self.thumbs.keys().next().cloned() else {
                break;
            };
            self.thumbs.remove(&first_key);
        }
    }
}

// ---------------------------------------------------------------------------
// Media classification & helpers
// ---------------------------------------------------------------------------

pub(crate) fn is_visual_media(message: &UnifiedMessage) -> bool {
    if let Some(media) = message.media() {
        return matches!(media.kind, MediaKind::Image);
    }
    matches!(message.content(), MessageContent::Image { .. })
}

pub(crate) fn is_sticker_message(message: &UnifiedMessage) -> bool {
    if let Some(media) = message.media() {
        return media.kind == MediaKind::Sticker;
    }
    matches!(message.content(), MessageContent::Sticker { .. })
}

pub(crate) fn message_media_caption(message: &UnifiedMessage) -> Option<&str> {
    message.media()?;
    match message.content() {
        MessageContent::Text(body) if !body.trim().is_empty() => Some(body.as_str()),
        _ => None,
    }
}

pub(crate) fn format_duration_ms(ms: u64) -> String {
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins}:{secs:02}")
    }
}

fn format_duration_secs(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return String::from("0:00");
    }
    format_duration_ms((secs * 1000.0).round() as u64)
}

fn display_name_for(media: Option<&MediaRef>, content: &MessageContent) -> String {
    if let Some(name) = media.and_then(|m| m.file_name.as_deref())
        && !name.trim().is_empty()
    {
        return name.to_owned();
    }
    match content {
        MessageContent::File { name, .. } | MessageContent::Voice { name, .. } => {
            if name.trim().is_empty() {
                String::from("Attachment")
            } else {
                name.clone()
            }
        }
        MessageContent::Image { url } | MessageContent::Sticker { url } => {
            let tail = url.rsplit('/').next().unwrap_or(url);
            if tail.is_empty() {
                String::from("image.png")
            } else {
                tail.to_owned()
            }
        }
        _ => match media.map(|m| m.kind) {
            Some(MediaKind::Image) => String::from("photo.jpg"),
            Some(MediaKind::Sticker) => String::from("sticker.webp"),
            Some(MediaKind::Video) => String::from("video.mp4"),
            Some(MediaKind::Voice) => String::from("voice.ogg"),
            Some(MediaKind::Audio) => String::from("audio.ogg"),
            Some(MediaKind::File) | None => String::from("attachment.bin"),
        },
    }
}

fn effective_kind(media: Option<&MediaRef>, content: &MessageContent) -> Option<MediaKind> {
    if let Some(media) = media {
        return Some(media.kind);
    }
    match content {
        MessageContent::Image { .. } => Some(MediaKind::Image),
        MessageContent::Sticker { .. } => Some(MediaKind::Sticker),
        MessageContent::Voice { .. } => Some(MediaKind::Voice),
        MessageContent::File { .. } => Some(MediaKind::File),
        MessageContent::Text(_) | MessageContent::Unsupported => None,
    }
}

fn image_dimensions(
    media: Option<&MediaRef>,
    img: Option<&Image>,
    max_w: f32,
    max_h: f32,
) -> (f32, f32) {
    let dims = img
        .and_then(Image::size)
        .map(|[w, h]| (w, h))
        .or_else(|| media.and_then(|m| Some((m.width?, m.height?))));
    let (nw, nh) = match dims {
        Some((w, h)) if w > 0 && h > 0 => (w as f32, h as f32),
        _ => (4.0, 3.0),
    };
    let scale = (max_w / nw).min(max_h / nh).min(1.0);
    let w = (nw * scale).clamp(110.0, max_w);
    let h = (nh * scale).clamp(80.0, max_h);
    (w, h)
}

// ---------------------------------------------------------------------------
// Transfer & decoding lifecycle (called from poll / handlers, never view)
// ---------------------------------------------------------------------------

pub(crate) fn seed_demo_media_images(s: &mut Ui) {
    #[cfg(debug_assertions)]
    {
        let Some(cache) = s.image_cache.clone() else {
            return;
        };
        let entries: Vec<(MediaKey, Vec<u8>)> = s
            .media_ui
            .demo_bytes
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (key, bytes) in entries {
            if !s.media_ui.images.contains_key(&key) {
                let img = cache.load(bytes);
                let _ = img.wait();
                s.media_ui.images.insert(key.clone(), img);
                let transfer = s.media_ui.transfers.entry(key).or_default();
                transfer.state = DownloadState::Ready;
            }
        }
    }
    let _ = s;
}

pub(crate) fn decode_inline_thumbnails(s: &mut Ui) {
    let Some(cache) = s.image_cache.clone() else {
        return;
    };
    let Some((platform, room_id)) = s.selected.clone() else {
        return;
    };
    let Some(room) = s.app.room(platform, &room_id) else {
        return;
    };
    let refs: Vec<MediaRef> = room
        .messages()
        .filter_map(|msg| msg.media().cloned())
        .collect();
    for media in refs {
        let key = media.key(MediaVariant::Full);
        if let Some(thumb_bytes) = media.thumbnail.as_ref()
            && !thumb_bytes.is_empty()
            && !s.media_ui.thumbs.contains_key(&key)
        {
            s.media_ui
                .thumbs
                .insert(key.clone(), cache.load(thumb_bytes.clone()));
        }
        if matches!(media.kind, MediaKind::Image | MediaKind::Sticker)
            && !s.media_ui.images.contains_key(&key)
            && let Some(path) = s.media.as_ref().and_then(|service| service.cached_path(&key))
        {
            let img = cache.file(&path, MEDIA_MAX_W, 2.0);
            s.media_ui.images.insert(key.clone(), img);
            let transfer = s.media_ui.transfers.entry(key).or_default();
            transfer.state = DownloadState::Ready;
            transfer.path = Some(path);
        }
    }
    s.media_ui.bound_image_handles();
}

pub(crate) fn on_media_visibility(s: &mut Ui, media: &MediaRef, visible: bool) {
    let key = media.key(MediaVariant::Full);
    if visible {
        if let Some(thumb_bytes) = media.thumbnail.as_ref()
            && !thumb_bytes.is_empty()
            && !s.media_ui.thumbs.contains_key(&key)
            && let Some(cache) = s.image_cache.as_ref()
        {
            s.media_ui
                .thumbs
                .insert(key.clone(), cache.load(thumb_bytes.clone()));
        }
        if let Some(path) = s.media.as_ref().and_then(|service| service.cached_path(&key)) {
            let transfer = s.media_ui.transfers.entry(key.clone()).or_default();
            transfer.state = DownloadState::Ready;
            transfer.path = Some(path.clone());
            if matches!(media.kind, MediaKind::Image | MediaKind::Sticker)
                && !s.media_ui.images.contains_key(&key)
                && let Some(cache) = s.image_cache.as_ref()
            {
                s.media_ui
                    .images
                    .insert(key, cache.file(&path, MEDIA_MAX_W, 2.0));
            }
            return;
        }
        let current = s
            .media_ui
            .transfers
            .get(&key)
            .map_or(DownloadState::NotDownloaded, |t| t.state);
        if current == DownloadState::NotDownloaded
            && auto_download_allowed(media.kind, media.platform, &s.media_settings)
        {
            request_media_download(s, media, MediaVariant::Full);
        }
    } else {
        let pinned_in_lightbox = s
            .media_ui
            .lightbox
            .as_ref()
            .and_then(LightboxState::current_key)
            .is_some_and(|open_key| *open_key == key);
        if !pinned_in_lightbox {
            if s.media_ui
                .transfers
                .get(&key)
                .is_some_and(|t| t.state == DownloadState::Downloading)
            {
                cancel_media_download(s, &key);
            }
            if let Some(player) = s.media_ui.players.get(&key)
                && !player.is_audio()
            {
                player.pause();
            }
        }
    }
}

pub(crate) fn request_media_download(s: &mut Ui, media: &MediaRef, variant: MediaVariant) {
    let key = media.key(variant);
    let Some(service) = s.media.as_ref() else {
        // Without a MediaService (e.g. offline demo), only demo-bundled bytes can be Ready.
        if !s.media_ui.images.contains_key(&key) {
            let transfer = s.media_ui.transfers.entry(key).or_default();
            transfer.state = DownloadState::Failed;
            transfer.error = Some(String::from("Media service unavailable"));
        }
        return;
    };
    let transfer = s.media_ui.transfers.entry(key.clone()).or_default();
    let next = transition_download(transfer.state, DownloadEvent::Request);
    if next != DownloadState::Downloading || transfer.state == DownloadState::Downloading {
        return;
    }
    match service.request(media, variant) {
        Ok(_) => {
            transfer.state = DownloadState::Downloading;
            transfer.done = 0;
            transfer.total = media.size_bytes.unwrap_or(0);
            transfer.error = None;
        }
        Err(error) => {
            transfer.state = DownloadState::Failed;
            transfer.error = Some(error.to_string());
        }
    }
}

pub(crate) fn retry_media_download(s: &mut Ui, media: &MediaRef, variant: MediaVariant) {
    let key = media.key(variant);
    let Some(service) = s.media.as_ref() else {
        return;
    };
    let transfer = s.media_ui.transfers.entry(key.clone()).or_default();
    let next = transition_download(transfer.state, DownloadEvent::Retry);
    if next != DownloadState::Downloading {
        return;
    }
    match service.retry(media, variant) {
        Ok(_) => {
            transfer.state = DownloadState::Downloading;
            transfer.done = 0;
            transfer.total = media.size_bytes.unwrap_or(0);
            transfer.error = None;
        }
        Err(error) => {
            transfer.state = DownloadState::Failed;
            transfer.error = Some(error.to_string());
        }
    }
}

pub(crate) fn cancel_media_download(s: &mut Ui, key: &MediaKey) {
    s.media_ui.autoplay_on_ready.remove(key);
    if let Some(service) = s.media.as_ref() {
        service.cancel(key);
    }
    if let Some(transfer) = s.media_ui.transfers.get_mut(key) {
        transfer.state = transition_download(transfer.state, DownloadEvent::Cancel);
        transfer.done = 0;
    }
}

pub(crate) fn handle_media_event_for_chat(
    s: &mut Ui,
    key: &MediaKey,
    event_kind: ChatMediaUpdate,
) -> bool {
    match event_kind {
        ChatMediaUpdate::Progress { done, total } => {
            let transfer = s.media_ui.transfers.entry(key.clone()).or_default();
            transfer.state = DownloadState::Downloading;
            transfer.done = done;
            transfer.total = total;
            true
        }
        ChatMediaUpdate::Ready(path) => {
            let transfer = s.media_ui.transfers.entry(key.clone()).or_default();
            transfer.state = transition_download(transfer.state, DownloadEvent::Complete);
            transfer.path = Some(path.clone());
            transfer.error = None;
            if let Some(cache) = s.image_cache.as_ref() {
                // Decode images/stickers; `ImageCache::file` safely ignores non-images
                // when not drawn, so only load image-like kinds or lightbox items.
                let is_lightbox = s
                    .media_ui
                    .lightbox
                    .as_ref()
                    .and_then(LightboxState::current_key)
                    .is_some_and(|open| open == key);
                let is_image_msg = is_lightbox || media_kind_for_key(s, key).is_some_and(|k| {
                    matches!(k, MediaKind::Image | MediaKind::Sticker)
                });
                if is_image_msg {
                    s.media_ui
                        .images
                        .insert(key.clone(), cache.file(&path, MEDIA_MAX_W, 2.0));
                }
            }
            if s.media_ui.autoplay_on_ready.remove(key)
                && let Some(kind) = media_kind_for_key(s, key)
            {
                start_or_toggle_player(s, key, kind, &path);
            }
            s.media_ui.bound_image_handles();
            true
        }
        ChatMediaUpdate::Failed(reason) => {
            s.media_ui.autoplay_on_ready.remove(key);
            let transfer = s.media_ui.transfers.entry(key.clone()).or_default();
            transfer.state = transition_download(transfer.state, DownloadEvent::Error);
            transfer.error = Some(reason);
            true
        }
        ChatMediaUpdate::Cancelled => {
            s.media_ui.autoplay_on_ready.remove(key);
            let transfer = s.media_ui.transfers.entry(key.clone()).or_default();
            transfer.state = transition_download(transfer.state, DownloadEvent::Cancel);
            transfer.done = 0;
            true
        }
    }
}

pub(crate) enum ChatMediaUpdate {
    Progress { done: u64, total: u64 },
    Ready(PathBuf),
    Failed(String),
    Cancelled,
}

fn media_kind_for_key(s: &Ui, key: &MediaKey) -> Option<MediaKind> {
    let (platform, room_id) = s.selected.as_ref()?;
    if *platform != key.platform {
        return None;
    }
    let room = s.app.room(*platform, room_id)?;
    room.messages().find_map(|msg| {
        if msg.id() == &key.message_id {
            effective_kind(msg.media(), msg.content())
        } else {
            None
        }
    })
}

pub(crate) fn poll_players_and_zoom(s: &mut Ui, now: f64, tx: &mut Tx) -> bool {
    let mut changed = false;
    if s.media_ui.lightbox_zoom.poll(now, tx) {
        changed = true;
    }
    let playing = s.media_ui.players.values().any(|player| {
        matches!(
            player.state(),
            PlayerState::Playing | PlayerState::Loading
        )
    });
    if playing {
        tx.wake_after(Duration::from_millis(200));
        changed = true;
    }
    changed
}

// ---------------------------------------------------------------------------
// Playback & OS open/reveal/save helpers
// ---------------------------------------------------------------------------

fn start_or_toggle_player(s: &mut Ui, key: &MediaKey, kind: MediaKind, path: &Path) {
    if let Some(existing) = s.media_ui.players.get(key) {
        if matches!(existing.state(), PlayerState::Failed(_)) {
            open_cached_media(s, path);
            return;
        }
        if existing.is_playing() {
            existing.pause();
        } else {
            // Pause any other active players first so two clips never clash.
            for (other_key, other) in &s.media_ui.players {
                if other_key != key {
                    other.pause();
                }
            }
            existing.play();
        }
        return;
    }
    for other in s.media_ui.players.values() {
        other.pause();
    }
    let player = match kind {
        MediaKind::Video => Player::file(path),
        MediaKind::Voice | MediaKind::Audio => Player::audio(path),
        _ => return,
    };
    if let Some(waker) = WAKER.get() {
        player.set_waker(waker.clone());
    }
    if matches!(player.state(), PlayerState::Failed(_)) {
        open_cached_media(s, path);
        return;
    }
    player.play();
    s.media_ui.players.insert(key.clone(), player);
}

fn toggle_media_playback(s: &mut Ui, media: &MediaRef) {
    let key = media.key(MediaVariant::Full);
    if let Some(path) = s
        .media_ui
        .transfers
        .get(&key)
        .and_then(|t| t.path.clone())
        .or_else(|| s.media.as_ref().and_then(|m| m.cached_path(&key)))
    {
        start_or_toggle_player(s, &key, media.kind, &path);
        return;
    }
    s.media_ui.autoplay_on_ready.insert(key);
    request_media_download(s, media, MediaVariant::Full);
}

fn seek_media(s: &mut Ui, key: &MediaKey, fraction: f32) {
    let Some(player) = s.media_ui.players.get(key) else {
        return;
    };
    let Some(duration) = player.duration().filter(|d| d.is_finite() && *d > 0.0) else {
        return;
    };
    let target = f64::from(fraction.clamp(0.0, 1.0)) * duration;
    player.seek(target);
}

pub(crate) fn open_cached_media(s: &mut Ui, path: &Path) {
    match open_with_default_app(path) {
        Ok(()) => {}
        Err(MediaError::RefusedType(_)) => {
            s.toasts.show(
                ToastSpec::new(
                    ToastKind::Warn,
                    "Blocked unsafe or unknown file type",
                )
                .description("Executable and unknown files cannot be opened directly. Use Save as instead."),
                s.toast_now,
            );
        }
        Err(error) => {
            s.toasts.show(
                ToastSpec::new(ToastKind::Error, format!("Could not open file: {error}")),
                s.toast_now,
            );
        }
    }
}

pub(crate) fn reveal_cached_media(s: &mut Ui, path: &Path) {
    match reveal_in_folder(path) {
        Ok(()) => {}
        Err(MediaError::RefusedType(_)) => {
            s.toasts.show(
                ToastSpec::new(
                    ToastKind::Warn,
                    "Refused to reveal executable file type",
                ),
                s.toast_now,
            );
        }
        Err(error) => {
            s.toasts.show(
                ToastSpec::new(ToastKind::Error, format!("Could not show in folder: {error}")),
                s.toast_now,
            );
        }
    }
}

pub(crate) fn save_media_as(tx: &mut Tx, source: PathBuf, default_name: String) {
    let options = FileDialogOptions {
        title: String::from("Save media as"),
        file_name: Some(default_name),
        ..Default::default()
    };
    tx.save_file(options, move |s: &mut Ui, result, _tx| match result {
        Ok(Some(dest)) => match std::fs::copy(&source, &dest) {
            Ok(_) => {
                s.toasts.show(
                    ToastSpec::new(ToastKind::Success, "Saved media")
                        .description(dest.display().to_string()),
                    s.toast_now,
                );
            }
            Err(error) => {
                s.toasts.show(
                    ToastSpec::new(ToastKind::Error, format!("Save failed: {error}")),
                    s.toast_now,
                );
            }
        },
        Ok(None) => {}
        Err(error) => {
            s.toasts.show(
                ToastSpec::new(ToastKind::Error, format!("Save dialog failed: {error}")),
                s.toast_now,
            );
        }
    });
}

// ---------------------------------------------------------------------------
// Lightbox
// ---------------------------------------------------------------------------

pub(crate) fn open_lightbox_for(s: &mut Ui, target_id: &MessageId, tx: &mut Tx) {
    let Some((platform, room_id)) = s.selected.clone() else {
        return;
    };
    let Some(room) = s.app.room(platform, &room_id) else {
        return;
    };
    let mut items: Vec<LightboxItem> = Vec::new();
    for msg in room.messages() {
        if !is_visual_media(msg) {
            continue;
        }
        let media = msg.media().cloned();
        let key = media.as_ref().map(|m| m.key(MediaVariant::Full)).or_else(|| {
            #[cfg(debug_assertions)]
            {
                let k = MediaKey::new(msg.platform(), msg.id(), MediaVariant::Full);
                s.media_ui.demo_bytes.contains_key(&k).then_some(k)
            }
            #[cfg(not(debug_assertions))]
            {
                None
            }
        });
        let display_name = display_name_for(media.as_ref(), msg.content());
        let caption = message_media_caption(msg).map(str::to_owned);
        items.push(LightboxItem {
            message_id: msg.id().clone(),
            media,
            key,
            display_name,
            caption,
        });
    }
    let Some(index) = items.iter().position(|item| item.message_id == *target_id) else {
        return;
    };
    if let Some(prev_key) = s
        .media_ui
        .lightbox
        .as_ref()
        .and_then(LightboxState::current_key)
        .cloned()
        && let Some(service) = s.media.as_ref()
    {
        service.unpin(&prev_key);
    }
    s.media_ui.lightbox = Some(LightboxState { items, index });
    s.media_ui.lightbox_zoom.reset();
    activate_lightbox_current(s);
    tx.focus(image_zoom::KEY, false);
}

pub(crate) fn step_lightbox(s: &mut Ui, forward: bool) {
    let Some(lb) = s.media_ui.lightbox.as_ref() else {
        return;
    };
    let next_idx = lightbox_step(lb.index, lb.items.len(), forward);
    if next_idx == lb.index {
        return;
    }
    if let Some(prev_key) = lb.current_key().cloned()
        && let Some(service) = s.media.as_ref()
    {
        service.unpin(&prev_key);
    }
    if let Some(lb) = s.media_ui.lightbox.as_mut() {
        lb.index = next_idx;
    }
    s.media_ui.lightbox_zoom.reset();
    activate_lightbox_current(s);
}

pub(crate) fn clear_lightbox(s: &mut Ui) {
    if let Some(prev_key) = s
        .media_ui
        .lightbox
        .as_ref()
        .and_then(LightboxState::current_key)
        .cloned()
        && let Some(service) = s.media.as_ref()
    {
        service.unpin(&prev_key);
    }
    s.media_ui.lightbox = None;
    s.media_ui.lightbox_zoom.reset();
}

pub(crate) fn close_lightbox(s: &mut Ui, _tx: &mut Tx) {
    clear_lightbox(s);
}

fn activate_lightbox_current(s: &mut Ui) {
    let Some(item) = s
        .media_ui
        .lightbox
        .as_ref()
        .and_then(LightboxState::current)
        .cloned()
    else {
        return;
    };
    if let (Some(service), Some(key)) = (s.media.as_ref(), item.key.as_ref()) {
        service.pin(key);
        if let Some(path) = service.cached_path(key) {
            let transfer = s.media_ui.transfers.entry(key.clone()).or_default();
            transfer.state = DownloadState::Ready;
            transfer.path = Some(path.clone());
            if let Some(cache) = s.image_cache.as_ref()
                && !s.media_ui.images.contains_key(key)
            {
                s.media_ui
                    .images
                    .insert(key.clone(), cache.file(&path, 1280.0, 2.0));
            }
            return;
        }
    }
    if let Some(media) = item.media.as_ref() {
        request_media_download(s, media, MediaVariant::Full);
    }
}

pub(crate) fn render_lightbox(s: &Ui, cx: &Cx<Ui>, theme: &AppTheme) -> Option<El> {
    let lb = s.media_ui.lightbox.as_ref()?;
    let item = lb.current()?;
    let total = lb.items.len();
    let idx = lb.index;
    let window = cx.layout_size("root").unwrap_or([1440.0, 900.0]);

    let key = item.key.as_ref();
    let full_img = key.and_then(|k| s.media_ui.images.get(k));
    let thumb_img = key.and_then(|k| s.media_ui.thumbs.get(k));
    let cached_path = key.and_then(|k| {
        s.media_ui
            .transfers
            .get(k)
            .and_then(|t| t.path.clone())
    });

    let active_img = full_img
        .filter(|img| img.is_ready() && img.error().is_none() && img.size().is_some())
        .or_else(|| {
            thumb_img.filter(|img| img.is_ready() && img.error().is_none() && img.size().is_some())
        });

    let natural = active_img
        .and_then(Image::size)
        .map(|[w, h]| [w.max(1) as f32, h.max(1) as f32])
        .or_else(|| {
            item.media
                .as_ref()
                .and_then(|m| Some([m.width?.max(1) as f32, m.height?.max(1) as f32]))
        })
        .unwrap_or([960.0, 640.0]);

    let picture = match active_img {
        Some(img) => {
            let mut el_img = el()
                .key(format!("lightbox-img-{}", item.message_id))
                .pixels(img.pixels());
            if full_img.is_none_or(|f| !f.is_ready() || f.error().is_some()) {
                el_img = el_img.blur(12.0);
            }
            el_img
        }
        None => row()
            .key(format!("lightbox-loading-{}", item.message_id))
            .center()
            .fill(theme.kit.c.layer_02)
            .radius(theme.kit.radius.md)
            .child(Loader::new().size(28.0).color(Color::WHITE).build(&theme.kit)),
    };

    let preview = Preview::new(|s: &mut Ui| &mut s.media_ui.lightbox_zoom, natural, picture)
        .on_close(close_lightbox)
        .icons(Icon::Minimize.glyph(), &PLUS_GLYPH)
        .build(
            &s.media_ui.lightbox_zoom,
            &theme.kit,
            window,
            cx.is_reduced_motion(),
        );

    let mut header = row()
        .key("lightbox-header")
        .pin(Some(16.0), Some(12.0), Some(16.0), None)
        .h(36.0)
        .px(12.0)
        .gap(10.0)
        .center_y()
        .radius(theme.kit.radius.md)
        .fill(Color::BLACK.alpha(0.55))
        .child(
            text(item.display_name.clone())
                .font(theme.kit.ty.ui_medium)
                .color(Color::WHITE)
                .truncate(),
        )
        .child(
            text(format!("{} / {}", idx + 1, total))
                .font(theme.kit.ty.small)
                .color(Color::WHITE.alpha(0.7)),
        )
        .child(el().grow(1.0));

    if let Some(path) = cached_path {
        let save_path = path.clone();
        let save_name = item.display_name.clone();
        let open_path = path.clone();
        header = header
            .child(
                controls::button(&theme.kit, Kind::Secondary, "Save as", Size::Sm)
                    .on_press_tx(move |_s: &mut Ui, tx| {
                        save_media_as(tx, save_path.clone(), save_name.clone());
                    })
                    .build(&theme.kit)
                    .key("lightbox-save-as"),
            )
            .child(
                controls::button(&theme.kit, Kind::Secondary, "Open", Size::Sm)
                    .on_press(move |s: &mut Ui| {
                        open_cached_media(s, &open_path);
                    })
                    .build(&theme.kit)
                    .key("lightbox-open-external"),
            );
    }

    let mut overlay = el()
        .key("media-lightbox")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(Color::BLACK.alpha(0.84))
        .child(preview)
        .child(header);

    if idx > 0 {
        overlay = overlay.child(
            row()
                .key("lightbox-prev")
                .pin(Some(16.0), None, None, None)
                .h_full()
                .center()
                .child(
                    IconButton::new(Icon::ChevronLeft.glyph())
                        .control_size(ControlSize::Large)
                        .variant(IconButtonVariant::Neutral)
                        .label("Previous image")
                        .on_press(|s: &mut Ui| step_lightbox(s, false))
                        .build(&theme.kit),
                ),
        );
    }
    if idx + 1 < total {
        overlay = overlay.child(
            row()
                .key("lightbox-next")
                .pin(None, None, Some(16.0), None)
                .h_full()
                .center()
                .child(
                    IconButton::new(Icon::ChevronRight.glyph())
                        .control_size(ControlSize::Large)
                        .variant(IconButtonVariant::Neutral)
                        .label("Next image")
                        .on_press(|s: &mut Ui| step_lightbox(s, true))
                        .build(&theme.kit),
                ),
        );
    }
    if let Some(caption) = item.caption.as_ref() {
        overlay = overlay.child(
            row()
                .key("lightbox-caption")
                // Item 19: centered above the zoom bar (bar bottom PAD 12 +
                // height ~36), never over it.
                .pin(
                    Some(40.0),
                    None,
                    Some(40.0),
                    Some(crate::design::window::FOLD_CAPTION_BOTTOM),
                )
                .justify_center()
                .child(
                    row()
                        .px(12.0)
                        .py(6.0)
                        .radius(theme.kit.radius.md)
                        .fill(Color::BLACK.alpha(0.65))
                        .child(
                            text(caption.clone())
                                .font(theme.kit.ty.small)
                                .color(Color::WHITE)
                                .wrap(),
                        ),
                ),
        );
    }

    Some(overlay)
}

pub(crate) fn handle_lightbox_key(s: &mut Ui, ev: &KeyEvent) -> bool {
    if s.media_ui.lightbox.is_none() {
        return false;
    }
    match ev.key {
        Key::Left => {
            step_lightbox(s, false);
            true
        }
        Key::Right => {
            step_lightbox(s, true);
            true
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Context menu ("Save as / Open / Copy")
// ---------------------------------------------------------------------------

pub(crate) fn render_media_context_menu(s: &Ui, theme: &AppTheme, layer: &mut Vec<El>) {
    let Some(target) = s.media_ui.context_menu.as_ref() else {
        return;
    };
    let path = target.path.clone().or_else(|| {
        target
            .key
            .as_ref()
            .and_then(|k| s.media_ui.transfers.get(k)?.path.clone())
    });
    let mut menu = context_menu(
        format!("media-context-{}", target.message_id),
        el(),
        Some(target.press),
    )
    .on_close(
        |s: &mut Ui| {
            s.media_ui.context_menu = None;
        },
    );

    if let Some(path) = path {
        let save_path = path.clone();
        let save_name = target.display_name.clone();
        menu = menu.item(
            MenuItem::new("Save as…")
                .icon(Icon::Logs.glyph())
                .on_select_tx(move |s: &mut Ui, tx| {
                    s.media_ui.context_menu = None;
                    save_media_as(tx, save_path.clone(), save_name.clone());
                }),
        );
        let open_path = path.clone();
        menu = menu.item(
            MenuItem::new("Open in default app")
                .icon(Icon::File.glyph())
                .on_select(move |s: &mut Ui| {
                    s.media_ui.context_menu = None;
                    open_cached_media(s, &open_path);
                }),
        );
        let reveal_path = path.clone();
        menu = menu.item(
            MenuItem::new("Show in folder")
                .icon(Icon::Logs.glyph())
                .on_select(move |s: &mut Ui| {
                    s.media_ui.context_menu = None;
                    reveal_cached_media(s, &reveal_path);
                }),
        );
    } else if let Some(media) = target.media.clone() {
        menu = menu.item(
            MenuItem::new("Download")
                .icon(Icon::Retry.glyph())
                .on_select(move |s: &mut Ui| {
                    s.media_ui.context_menu = None;
                    request_media_download(s, &media, MediaVariant::Full);
                }),
        );
    }

    let copy_text = target
        .caption
        .clone()
        .unwrap_or_else(|| target.display_name.clone());
    menu = menu.separator().item(
        MenuItem::new("Copy")
            .icon(Icon::Copy.glyph())
            .on_select_tx(move |s: &mut Ui, tx| {
                s.media_ui.context_menu = None;
                tx.copy(copy_text.clone());
                s.toasts.show(
                    ToastSpec::new(ToastKind::Info, "Copied")
                        .description(copy_text.clone()),
                    s.toast_now,
                );
            }),
    );

    let _ = menu.build(&theme.kit, layer);
}

fn attach_media_context(
    el_node: El,
    message: &UnifiedMessage,
    media: Option<&MediaRef>,
    key: Option<MediaKey>,
    path: Option<PathBuf>,
) -> El {
    let media_owned = media.cloned();
    let display_name = display_name_for(media, message.content());
    let caption = message_media_caption(message).map(str::to_owned);
    let message_id = message.id().clone();
    el_node.on_secondary_press(move |s: &mut Ui, press, _tx| {
        s.media_ui.context_menu = Some(MediaContextTarget {
            press,
            media: media_owned.clone(),
            key: key.clone(),
            path: path.clone(),
            display_name: display_name.clone(),
            caption: caption.clone(),
            message_id: message_id.clone(),
        });
    })
}

fn attach_visibility(el_node: El, media: Option<&MediaRef>) -> El {
    match media {
        Some(media) => {
            let media_vis = media.clone();
            el_node.on_visible(move |s: &mut Ui, visible, _tx| {
                on_media_visibility(s, &media_vis, visible);
            })
        }
        None => el_node,
    }
}

// ---------------------------------------------------------------------------
// Inline chat cards
// ---------------------------------------------------------------------------

pub(crate) fn render_message_media(
    s: &Ui,
    message: &UnifiedMessage,
    theme: &AppTheme,
    bubble_max: f32,
    from_me: bool,
) -> Option<El> {
    let media = message.media();
    let kind = effective_kind(media, message.content())?;
    let max_w = (bubble_max - 24.0).clamp(160.0, MEDIA_MAX_W);
    let key = media.map(|m| m.key(MediaVariant::Full)).or_else(|| {
        #[cfg(debug_assertions)]
        {
            let k = MediaKey::new(message.platform(), message.id(), MediaVariant::Full);
            s.media_ui.demo_bytes.contains_key(&k).then_some(k)
        }
        #[cfg(not(debug_assertions))]
        {
            None
        }
    });

    let card = match kind {
        MediaKind::Image => render_image_card(s, message, media, key.as_ref(), theme, max_w, MEDIA_MAX_H),
        MediaKind::Sticker => render_sticker(s, message, media, key.as_ref(), theme),
        MediaKind::Video => render_video_card(s, message, media, key.as_ref(), theme, max_w),
        MediaKind::Voice | MediaKind::Audio => {
            render_voice_card(s, message, media, key.as_ref(), theme, max_w, from_me)
        }
        MediaKind::File => render_file_card(s, message, media, key.as_ref(), theme, max_w, from_me),
    };

    let path = key
        .as_ref()
        .and_then(|k| s.media_ui.transfers.get(k)?.path.clone());
    let card = attach_media_context(card, message, media, key, path);
    Some(attach_visibility(card, media))
}

pub(crate) fn render_album_grid(
    s: &Ui,
    messages: &[&UnifiedMessage],
    theme: &AppTheme,
    bubble_max: f32,
) -> El {
    let max_w = (bubble_max - 24.0).clamp(180.0, MEDIA_MAX_W);
    let cols = if messages.len() <= 1 { 1 } else { 2 };
    let gap = 4.0;
    let tile_w = ((max_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
    let tile_h = if messages.len() == 2 { 130.0 } else { 92.0 };

    let mut grid = col().key("album-grid").gap(gap).w(max_w);
    for chunk in messages.chunks(cols) {
        let mut r = row().gap(gap).w_full();
        for msg in chunk {
            let media = msg.media();
            let key = media.map(|m| m.key(MediaVariant::Full)).or_else(|| {
                #[cfg(debug_assertions)]
                {
                    let k = MediaKey::new(msg.platform(), msg.id(), MediaVariant::Full);
                    s.media_ui.demo_bytes.contains_key(&k).then_some(k)
                }
                #[cfg(not(debug_assertions))]
                {
                    None
                }
            });
            let tile = render_image_card(s, msg, media, key.as_ref(), theme, tile_w, tile_h);
            let path = key
                .as_ref()
                .and_then(|k| s.media_ui.transfers.get(k)?.path.clone());
            let tile = attach_visibility(attach_media_context(tile, msg, media, key, path), media);
            r = r.child(tile);
        }
        grid = grid.child(r);
    }
    grid
}

fn render_image_card(
    s: &Ui,
    message: &UnifiedMessage,
    media: Option<&MediaRef>,
    key: Option<&MediaKey>,
    theme: &AppTheme,
    max_w: f32,
    max_h: f32,
) -> El {
    let c = &theme.kit.c;
    let transfer = key.and_then(|k| s.media_ui.transfers.get(k));
    let state = transfer.map_or(DownloadState::NotDownloaded, |t| t.state);
    let full_img = key.and_then(|k| s.media_ui.images.get(k));
    let thumb_img = key.and_then(|k| s.media_ui.thumbs.get(k));

    let (w, h) = image_dimensions(media, full_img.or(thumb_img), max_w, max_h);
    let msg_id = message.id().clone();

    if state == DownloadState::Failed
        || full_img.is_some_and(|img| img.is_ready() && img.error().is_some())
    {
        return render_unavailable_card(
            media,
            "Media unavailable",
            theme,
            w,
            h.min(120.0),
        );
    }

    let mut frame = el()
        .key(format!("media-image-{}", message.id()))
        .w(w)
        .h(h)
        .radius(theme.kit.radius.md)
        .clip_rounded(theme.kit.radius.md)
        .fill(c.layer_02)
        .border(1.0, c.border_weak);

    if let Some(img) = full_img.filter(|img| img.is_ready() && img.error().is_none()) {
        frame = frame
            .pixels_fit(img.pixels(), SurfaceFit::Fill)
            .on_press_tx(move |s: &mut Ui, tx| open_lightbox_for(s, &msg_id, tx));
        return frame;
    }

    if let Some(thumb) = thumb_img.filter(|img| img.is_ready() && img.error().is_none()) {
        frame = frame.pixels_fit(thumb.pixels(), SurfaceFit::Fill).blur(10.0);
    } else {
        frame = frame.child(
            row()
                .w_full()
                .h_full()
                .center()
                .child(Icon::Image.element(24.0, c.text_faint).a11y_hidden()),
        );
    }

    if state == DownloadState::Downloading {
        let fraction = transfer.and_then(|t| {
            (t.total > 0).then(|| (t.done as f32 / t.total as f32).clamp(0.0, 1.0))
        });
        let badge = match fraction {
            Some(v) => ProgressCircle::new(v).size(24.0).build(&theme.kit),
            None => Loader::new().size(20.0).color(Color::WHITE).build(&theme.kit),
        };
        frame = frame.child(
            row()
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .center()
                .child(
                    row()
                        .size(40.0, 40.0)
                        .radius(20.0)
                        .center()
                        .fill(Color::BLACK.alpha(0.55))
                        .child(badge),
                ),
        );
    } else if let Some(media) = media {
        let media_dl = media.clone();
        frame = frame
            .child(
                row()
                    .pin(None, None, Some(8.0), Some(8.0))
                    .px(8.0)
                    .py(4.0)
                    .radius(12.0)
                    .fill(Color::BLACK.alpha(0.6))
                    .child(
                        text(
                            media
                                .size_bytes
                                .map(format_file_size)
                                .unwrap_or_else(|| String::from("Photo")),
                        )
                        .font(theme.kit.ty.text_xsmall_medium)
                        .color(Color::WHITE),
                    ),
            )
            .on_press_tx(move |s: &mut Ui, tx| {
                if auto_download_allowed(media_dl.kind, media_dl.platform, &s.media_settings) {
                    open_lightbox_for(s, &msg_id, tx);
                } else {
                    request_media_download(s, &media_dl, MediaVariant::Full);
                }
            });
    }
    frame
}

fn render_sticker(
    s: &Ui,
    message: &UnifiedMessage,
    media: Option<&MediaRef>,
    key: Option<&MediaKey>,
    theme: &AppTheme,
) -> El {
    let c = &theme.kit.c;
    let transfer = key.and_then(|k| s.media_ui.transfers.get(k));
    let state = transfer.map_or(DownloadState::NotDownloaded, |t| t.state);
    let full_img = key.and_then(|k| s.media_ui.images.get(k));
    let thumb_img = key.and_then(|k| s.media_ui.thumbs.get(k));

    if state == DownloadState::Failed
        || full_img.is_some_and(|img| img.is_ready() && img.error().is_some())
    {
        return render_unavailable_card(
            media,
            "Sticker unavailable",
            theme,
            STICKER_MAX_SIDE,
            92.0,
        );
    }

    let (w, h) = image_dimensions(media, full_img.or(thumb_img), STICKER_MAX_SIDE, STICKER_MAX_SIDE);

    if let Some(img) = full_img.filter(|img| img.is_ready() && img.error().is_none()) {
        return el()
            .key(format!("media-sticker-{}", message.id()))
            .w(w)
            .h(h)
            .pixels_fit(img.pixels(), SurfaceFit::Fit);
    }

    if let Some(thumb) = thumb_img.filter(|img| img.is_ready() && img.error().is_none()) {
        return el()
            .key(format!("media-sticker-thumb-{}", message.id()))
            .w(w)
            .h(h)
            .pixels_fit(thumb.pixels(), SurfaceFit::Fit)
            .blur(8.0);
    }

    row()
        .key(format!("media-sticker-placeholder-{}", message.id()))
        .w(w)
        .h(h)
        .radius(theme.kit.radius.md)
        .fill(c.layer_02.alpha(0.35))
        .center()
        .child(if state == DownloadState::Downloading {
            Loader::new().size(20.0).color(c.text_muted).build(&theme.kit)
        } else {
            Icon::Smiley.element(28.0, c.text_muted).a11y_hidden()
        })
}

fn render_video_card(
    s: &Ui,
    message: &UnifiedMessage,
    media: Option<&MediaRef>,
    key: Option<&MediaKey>,
    theme: &AppTheme,
    max_w: f32,
) -> El {
    let c = &theme.kit.c;
    let transfer = key.and_then(|k| s.media_ui.transfers.get(k));
    let state = transfer.map_or(DownloadState::NotDownloaded, |t| t.state);
    let path = transfer.and_then(|t| t.path.clone());
    let thumb_img = key.and_then(|k| s.media_ui.thumbs.get(k));
    let player = key.and_then(|k| s.media_ui.players.get(k));
    let (w, h) = image_dimensions(media, thumb_img, max_w, 240.0);

    if state == DownloadState::Failed {
        return render_unavailable_card(media, "Media unavailable", theme, w, 104.0);
    }

    let duration_label = player
        .and_then(Player::duration)
        .map(format_duration_secs)
        .or_else(|| media.and_then(|m| m.duration_ms.map(format_duration_ms)))
        .unwrap_or_else(|| String::from("0:00"));

    // Active native player path (when cached and backend supports playback).
    if let (Some(player), Some(cached_path)) = (player, path.as_ref()) {
        if matches!(player.state(), PlayerState::Failed(_)) {
            let open_path = cached_path.clone();
            return col()
                .key(format!("media-video-fallback-{}", message.id()))
                .w(w)
                .gap(6.0)
                .child(
                    row()
                        .w(w)
                        .h(h)
                        .radius(theme.kit.radius.md)
                        .fill(c.layer_02)
                        .border(1.0, c.border_weak)
                        .center()
                        .child(
                            controls::button(&theme.kit, Kind::Secondary, "Open in default app", Size::Sm)
                                .icon(Icon::Play.glyph())
                                .on_press(move |s: &mut Ui| open_cached_media(s, &open_path))
                                .build(&theme.kit),
                        ),
                );
        }
        let toggle_media = media.cloned();
        let is_playing = player.is_playing();
        let elapsed = format_duration_secs(player.time());
        let open_path = cached_path.clone();
        return col()
            .key(format!("media-video-live-{}", message.id()))
            .w(w)
            .gap(4.0)
            .child(
                el()
                    .w(w)
                    .h(h)
                    .radius(theme.kit.radius.md)
                    .clip_rounded(theme.kit.radius.md)
                    .fill(Color::BLACK)
                    .video(player, SurfaceFit::Fit)
                    .child(
                        row()
                            .pin(Some(8.0), None, Some(8.0), Some(8.0))
                            .px(8.0)
                            .py(4.0)
                            .gap(8.0)
                            .center_y()
                            .radius(theme.kit.radius.sm)
                            .fill(Color::BLACK.alpha(0.62))
                            .child(
                                IconButton::new(if is_playing {
                                    Icon::Pause.glyph()
                                } else {
                                    Icon::Play.glyph()
                                })
                                .control_size(ControlSize::Mini)
                                .variant(IconButtonVariant::Ghost)
                                .label(if is_playing { "Pause" } else { "Play" })
                                .on_press(move |s: &mut Ui| {
                                    if let Some(m) = toggle_media.as_ref() {
                                        toggle_media_playback(s, m);
                                    }
                                })
                                .build(&theme.kit),
                            )
                            .child(
                                text(format!("{elapsed} / {duration_label}"))
                                    .font(theme.kit.ty.text_xsmall)
                                    .color(Color::WHITE),
                            )
                            .child(el().grow(1.0))
                            .child(
                                controls::button(&theme.kit, Kind::Ghost, "Open", Size::Sm)
                                    .on_press(move |s: &mut Ui| open_cached_media(s, &open_path))
                                    .build(&theme.kit),
                            ),
                    ),
            );
    }

    // Poster card (with embedded thumbnail or dark media surface + play badge + duration).
    let mut poster = el()
        .key(format!("media-video-{}", message.id()))
        .w(w)
        .h(h)
        .radius(theme.kit.radius.md)
        .clip_rounded(theme.kit.radius.md)
        .fill(c.layer_02)
        .border(1.0, c.border_weak);

    if let Some(thumb) = thumb_img.filter(|img| img.is_ready() && img.error().is_none()) {
        poster = poster.pixels_fit(thumb.pixels(), SurfaceFit::Fill);
    }

    let center_badge = if state == DownloadState::Downloading {
        let fraction = transfer.and_then(|t| {
            (t.total > 0).then(|| (t.done as f32 / t.total as f32).clamp(0.0, 1.0))
        });
        match fraction {
            Some(v) => ProgressCircle::new(v).size(24.0).build(&theme.kit),
            None => Loader::new().size(20.0).color(Color::WHITE).build(&theme.kit),
        }
    } else {
        Icon::Play.element(20.0, Color::WHITE).a11y_hidden()
    };

    poster = poster
        .child(
            row()
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .center()
                .child(
                    row()
                        .size(46.0, 46.0)
                        .radius(23.0)
                        .center()
                        .fill(Color::BLACK.alpha(0.62))
                        .border(1.0, Color::WHITE.alpha(0.25))
                        .child(center_badge),
                ),
        )
        .child(
            row()
                .pin(Some(8.0), None, None, Some(8.0))
                .px(7.0)
                .py(2.0)
                .gap(4.0)
                .center_y()
                .radius(10.0)
                .fill(Color::BLACK.alpha(0.65))
                .child(Icon::Video.element(11.0, Color::WHITE).a11y_hidden())
                .child(
                    text(duration_label)
                        .font(theme.kit.ty.text_xsmall_medium)
                        .color(Color::WHITE),
                ),
        );

    if let Some(size) = media.and_then(|m| m.size_bytes) {
        poster = poster.child(
            row()
                .pin(None, None, Some(8.0), Some(8.0))
                .px(7.0)
                .py(2.0)
                .radius(10.0)
                .fill(Color::BLACK.alpha(0.65))
                .child(
                    text(format_file_size(size))
                        .font(theme.kit.ty.text_xsmall)
                        .color(Color::WHITE),
                ),
        );
    }

    if let Some(media) = media {
        let play_media = media.clone();
        let cancel_key = media.key(MediaVariant::Full);
        poster = poster.on_press(move |s: &mut Ui| {
            if state == DownloadState::Downloading {
                cancel_media_download(s, &cancel_key);
            } else {
                toggle_media_playback(s, &play_media);
            }
        });
    }

    poster
}

fn render_voice_card(
    s: &Ui,
    message: &UnifiedMessage,
    media: Option<&MediaRef>,
    key: Option<&MediaKey>,
    theme: &AppTheme,
    max_w: f32,
    from_me: bool,
) -> El {
    let c = &theme.kit.c;
    let transfer = key.and_then(|k| s.media_ui.transfers.get(k));
    let state = transfer.map_or(DownloadState::NotDownloaded, |t| t.state);
    let path = transfer.and_then(|t| t.path.clone());
    let player = key.and_then(|k| s.media_ui.players.get(k));

    if state == DownloadState::Failed {
        return render_unavailable_card(media, "Voice note unavailable", theme, max_w.min(280.0), 64.0);
    }

    let ink = if from_me {
        theme.roles.accent_text
    } else {
        c.text_base
    };
    let muted = if from_me {
        theme.roles.accent_text.alpha(0.78)
    } else {
        c.text_muted
    };
    let track_bg = if from_me {
        Color::WHITE.alpha(0.26)
    } else {
        c.border_weak
    };
    let track_fill = if from_me {
        Color::WHITE
    } else {
        theme.accent
    };

    let is_playing = player.is_some_and(Player::is_playing);
    let player_failed = player.is_some_and(|p| matches!(p.state(), PlayerState::Failed(_)));
    let dur_secs = player
        .and_then(Player::duration)
        .or_else(|| media.and_then(|m| m.duration_ms.map(|ms| ms as f64 / 1000.0)));
    let time_secs = player.map_or(0.0, Player::time);
    let progress = match dur_secs {
        Some(d) if d > 0.0 => (time_secs / d).clamp(0.0, 1.0) as f32,
        _ => 0.0,
    };

    let play_btn = if state == DownloadState::Downloading {
        row()
            .size(34.0, 34.0)
            .radius(17.0)
            .center()
            .fill(track_bg)
            .child(Loader::new().size(16.0).color(ink).build(&theme.kit))
    } else {
        let play_media = media.cloned();
        let fallback_path = path.clone();
        row()
            .key(format!("voice-play-{}", message.id()))
            .role("button")
            .label(if is_playing { "Pause voice note" } else { "Play voice note" })
            .focusable(true)
            .size(34.0, 34.0)
            .radius(17.0)
            .center()
            .fill(if from_me {
                Color::WHITE.alpha(0.22)
            } else {
                theme.accent
            })
            .child(
                (if is_playing { Icon::Pause } else { Icon::Play })
                    .element(15.0, Color::WHITE)
                    .a11y_hidden(),
            )
            .on_press(move |s: &mut Ui| {
                if player_failed
                    && let Some(p) = fallback_path.as_ref()
                {
                    open_cached_media(s, p);
                } else if let Some(m) = play_media.as_ref() {
                    toggle_media_playback(s, m);
                }
            })
    };

    let seek_key = key.cloned();
    let mut track = row()
        .key(format!("voice-track-{}", message.id()))
        .w_full()
        .h(18.0)
        .center_y()
        .child(
            row()
                .w_full()
                .h(4.0)
                .radius(2.0)
                .fill(track_bg)
                .clip_rounded(2.0)
                .child(el().h_full().w_frac(progress).fill(track_fill).radius(2.0)),
        );
    if let Some(sk) = seek_key {
        track = track.on_drag(move |s: &mut Ui, drag: &mut Drag, _tx| {
            if matches!(drag.phase, Phase::Down | Phase::Move | Phase::Up) && !drag.cancelled() {
                let frac = (drag.x / drag.w.max(1.0)).clamp(0.0, 1.0);
                seek_media(s, &sk, frac);
            }
        });
    }

    let time_label = match (is_playing || time_secs > 0.0, dur_secs) {
        (true, Some(d)) => format!("{} / {}", format_duration_secs(time_secs), format_duration_secs(d)),
        (false, Some(d)) => format_duration_secs(d),
        _ => String::from("Voice message"),
    };
    let size_label = media
        .and_then(|m| m.size_bytes)
        .or_else(|| match message.content() {
            MessageContent::Voice { size, .. } if *size > 0 => Some(*size),
            _ => None,
        })
        .map(format_file_size);
    let sub = match size_label {
        Some(sz) => format!("{time_label} · {sz}"),
        None => time_label,
    };

    let mut card = row()
        .key(format!("media-voice-{}", message.id()))
        .w(max_w.clamp(220.0, 280.0))
        .gap(10.0)
        .py(2.0)
        .center_y()
        .child(play_btn)
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(track)
                .child(
                    row()
                        .gap(6.0)
                        .center_y()
                        .child(Icon::Mic.element(11.0, muted).a11y_hidden())
                        .child(
                            text(sub)
                                .font(theme.kit.ty.text_xsmall)
                                .color(muted)
                                .truncate(),
                        ),
                ),
        );

    if player_failed && let Some(open_path) = path {
        card = card.child(
            controls::button(&theme.kit, Kind::Secondary, "Open", Size::Sm)
                .on_press(move |s: &mut Ui| open_cached_media(s, &open_path))
                .build(&theme.kit),
        );
    }

    card
}

fn render_file_card(
    s: &Ui,
    message: &UnifiedMessage,
    media: Option<&MediaRef>,
    key: Option<&MediaKey>,
    theme: &AppTheme,
    max_w: f32,
    from_me: bool,
) -> El {
    let c = &theme.kit.c;
    let transfer = key.and_then(|k| s.media_ui.transfers.get(k));
    let state = transfer.map_or(DownloadState::NotDownloaded, |t| t.state);
    let cached_path = transfer.and_then(|t| t.path.clone()).or_else(|| {
        match message.content() {
            MessageContent::File { path: Some(local), .. } => Some(PathBuf::from(local)),
            _ => None,
        }
    });

    if state == DownloadState::Failed {
        return render_unavailable_card(media, "Media unavailable", theme, max_w.min(300.0), 72.0);
    }

    let name = display_name_for(media, message.content());
    let size = media
        .and_then(|m| m.size_bytes)
        .or_else(|| match message.content() {
            MessageContent::File { size, .. } if *size > 0 => Some(*size),
            _ => None,
        });
    let ink = if from_me {
        theme.roles.accent_text
    } else {
        c.text_base
    };
    let muted = if from_me {
        theme.roles.accent_text.alpha(0.78)
    } else {
        c.text_muted
    };

    let size_text = size
        .map(format_file_size)
        .unwrap_or_else(|| String::from("File"));
    let detail = match state {
        DownloadState::Downloading => {
            if let Some(t) = transfer
                && t.total > 0
            {
                let pct = ((t.done as f64 / t.total as f64) * 100.0).round() as u32;
                format!("{size_text} · {pct}%")
            } else {
                format!("{size_text} · Downloading…")
            }
        }
        DownloadState::Ready => format!("{size_text} · Ready"),
        _ => size_text,
    };

    let glyph = file_icon(&name);
    let card_w = max_w.clamp(280.0, 340.0);
    let mut card = col()
        .key(format!("media-file-{}", message.id()))
        .w(card_w)
        .gap(6.0)
        .py(2.0)
        .child(
            row()
                .gap(10.0)
                .center_y()
                .child(
                    row()
                        .size(36.0, 36.0)
                        .center()
                        .radius(theme.kit.radius.md)
                        .fill(if from_me {
                            Color::WHITE.alpha(0.18)
                        } else {
                            c.layer_02
                        })
                        .border(1.0, c.border_weak)
                        .child(icon(glyph, 20.0).color(ink).a11y_hidden()),
                )
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            text(name.clone())
                                .font(theme.kit.ty.ui_medium)
                                .color(ink)
                                .truncate(),
                        )
                        .child(
                            text(detail)
                                .font(theme.kit.ty.small)
                                .color(muted)
                                .truncate(),
                        ),
                ),
        );

    if state == DownloadState::Downloading {
        let fraction = transfer.and_then(|t| {
            (t.total > 0).then(|| (t.done as f32 / t.total as f32).clamp(0.0, 1.0))
        });
        let cancel_key = media.map(|m| m.key(MediaVariant::Full));
        let mut bar = row()
            .gap(8.0)
            .center_y()
            .child(el().grow(1.0).min_w(0.0).child(Progress::new(fraction).build(&theme.kit)));
        if let Some(ck) = cancel_key {
            bar = bar.child(
                controls::button(&theme.kit, Kind::Ghost, "Cancel", Size::Sm)
                    .on_press(move |s: &mut Ui| cancel_media_download(s, &ck))
                    .build(&theme.kit),
            );
        }
        card = card.child(bar);
    } else if let Some(path) = cached_path {
        let open_path = path.clone();
        let reveal_path = path.clone();
        let save_path = path;
        let save_name = name;
        let variant = if from_me {
            ButtonVariant::Neutral
        } else {
            ButtonVariant::Ghost
        };
        card = card.child(
            row()
                .gap(6.0)
                .child(
                    Button::new("Open")
                        .variant(variant)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut Ui| open_cached_media(s, &open_path))
                        .build(&theme.kit)
                        .key(format!("file-open-{}", message.id())),
                )
                .child(
                    Button::new("Show in folder")
                        .variant(variant)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut Ui| reveal_cached_media(s, &reveal_path))
                        .build(&theme.kit)
                        .key(format!("file-reveal-{}", message.id())),
                )
                .child(
                    Button::new("Save as")
                        .variant(variant)
                        .control_size(ControlSize::Small)
                        .on_press_tx(move |_s: &mut Ui, tx| {
                            save_media_as(tx, save_path.clone(), save_name.clone());
                        })
                        .build(&theme.kit)
                        .key(format!("file-save-{}", message.id())),
                ),
        );
    } else if let Some(media) = media {
        let dl_media = media.clone();
        card = card.child(
            row().gap(6.0).child(
                controls::button(
                    &theme.kit,
                    if from_me { Kind::Secondary } else { Kind::Primary },
                    "Download",
                    Size::Sm,
                )
                .on_press(move |s: &mut Ui| {
                    request_media_download(s, &dl_media, MediaVariant::Full);
                })
                .build(&theme.kit)
                .key(format!("file-download-{}", message.id())),
            ),
        );
    }

    card
}

fn render_unavailable_card(
    media: Option<&MediaRef>,
    label: &str,
    theme: &AppTheme,
    w: f32,
    h: f32,
) -> El {
    let c = &theme.kit.c;
    let mut card = row()
        .w(w)
        .min_h(h)
        .px(10.0)
        .py(8.0)
        .gap(8.0)
        .center_y()
        .radius(theme.kit.radius.md)
        .fill(c.layer_02)
        .border(1.0, theme.roles.danger.alpha(0.45))
        .child(Icon::Error.element(16.0, theme.roles.danger).a11y_hidden())
        .child(
            text(label.to_owned())
                .font(theme.kit.ty.small_medium)
                .color(c.text_muted)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );
    if let Some(media) = media {
        let retry_media = media.clone();
        card = card.child(
            controls::button(&theme.kit, Kind::Secondary, "Retry", Size::Sm)
                .icon(Icon::Retry.glyph())
                .on_press(move |s: &mut Ui| {
                    retry_media_download(s, &retry_media, MediaVariant::Full);
                })
                .build(&theme.kit),
        );
    }
    card
}

// ---------------------------------------------------------------------------
// Debug-only generated test images for demo / screenshots
// ---------------------------------------------------------------------------

#[cfg(debug_assertions)]
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

#[cfg(debug_assertions)]
fn push_png_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let crc = crc32(out.get(start..).unwrap_or_default());
    out.extend_from_slice(&crc.to_be_bytes());
}

#[cfg(debug_assertions)]
pub(crate) fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    // Minimal uncompressed RGBA PNG (filter 0 + stored zlib blocks) so alpha
    // channels on stickers decode accurately with zero extra dependencies.
    let stride = (width as usize) * 4 + 1;
    let mut raw = Vec::with_capacity(stride * height as usize);
    for y in 0..height as usize {
        raw.push(0);
        let row_start = y * (width as usize) * 4;
        let row_end = row_start + (width as usize) * 4;
        if let Some(slice) = rgba.get(row_start..row_end) {
            raw.extend_from_slice(slice);
        }
    }
    let mut zlib = Vec::with_capacity(raw.len() + 64);
    zlib.extend_from_slice(&[0x78, 0x01]);
    let mut offset = 0usize;
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in &raw {
        s1 = (s1 + u32::from(b)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    while offset < raw.len() {
        let len = (raw.len() - offset).min(65535);
        let is_last = offset + len >= raw.len();
        zlib.push(u8::from(is_last));
        let len_u16 = len as u16;
        zlib.extend_from_slice(&len_u16.to_le_bytes());
        zlib.extend_from_slice(&(!len_u16).to_le_bytes());
        if let Some(chunk) = raw.get(offset..offset + len) {
            zlib.extend_from_slice(chunk);
        }
        offset += len;
    }
    zlib.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());

    let mut out = Vec::with_capacity(zlib.len() + 64);
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    push_png_chunk(&mut out, b"IHDR", &ihdr);
    push_png_chunk(&mut out, b"IDAT", &zlib);
    push_png_chunk(&mut out, b"IEND", &[]);
    out
}

#[cfg(debug_assertions)]
pub(crate) fn generate_gradient_bmp(width: u32, height: u32, top: [u8; 3], bottom: [u8; 3]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        let ty = y as f32 / height.max(1) as f32;
        for x in 0..width {
            let tx = x as f32 / width.max(1) as f32;
            let wave = ((tx * 6.0).sin() * 0.5 + 0.5) * 18.0;
            let mix = |a: u8, b: u8| -> u8 {
                let v = f32::from(a) * (1.0 - ty) + f32::from(b) * ty + wave * (1.0 - tx * 0.5);
                v.clamp(0.0, 255.0) as u8
            };
            rgba.push(mix(top[0], bottom[0]));
            rgba.push(mix(top[1], bottom[1]));
            rgba.push(mix(top[2], bottom[2]));
            rgba.push(255);
        }
    }
    encode_rgba_png(width, height, &rgba)
}

#[cfg(debug_assertions)]
pub(crate) fn generate_sticker_bmp(size: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let c = size as f32 / 2.0;
    let r = c * 0.88;
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - c;
            let dy = y as f32 - c;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= r {
                let idx = ((y * size + x) * 4) as usize;
                let eye_l = ((x as f32 - c * 0.72).powi(2) + (y as f32 - c * 0.8).powi(2)).sqrt();
                let eye_r = ((x as f32 - c * 1.28).powi(2) + (y as f32 - c * 0.8).powi(2)).sqrt();
                let mouth = (dist - r * 0.45).abs() < r * 0.08 && dy > r * 0.1;
                let (cr, cg, cb) = if eye_l < r * 0.11 || eye_r < r * 0.11 || mouth {
                    (40, 32, 24)
                } else {
                    (250, 204, 65)
                };
                if let Some(slice) = rgba.get_mut(idx..idx + 4) {
                    slice.copy_from_slice(&[cr, cg, cb, 255]);
                }
            }
        }
    }
    encode_rgba_png(size, size, &rgba)
}
