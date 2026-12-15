#![forbid(unsafe_code)]

//! Enforced core of the unified chat app. Laws L1-L6 are structural: private
//! fields, typestate capabilities, deterministic `BTreeMap` ordering and a pure
//! single-owner reducer. No unit tests; see `spec/LAWS.bend`.

pub mod avatar;
pub mod auth;
pub mod drafts;
pub mod event;
pub mod fold;
pub mod media;
pub mod model;
pub mod notify;
pub mod provider;
pub mod settings;
pub mod state;
pub mod store;
pub mod writer;

pub use auth::next_auth;
pub use avatar::{
    AVATAR_TICK_BUDGET, AvatarFace, AvatarOwner, AvatarQueue, AvatarRef, avatar_budget,
    avatar_face, avatar_needs_fetch, url_path_version,
};
pub use drafts::Drafts;
pub use fold::{
    FoldEscape, FoldLayer, FoldNextRow, FoldReturnAnchor, FoldRoomKey, FoldRowFacts, FoldSignal,
    FoldView, account_action_rank, auth_username_kept, draft_restore_caret, fold_collapse,
    fold_escape_ladder_step, fold_escape_step, fold_expand, fold_geometry_heights,
    fold_next_activation, fold_next_row_kind, fold_next_unread, fold_open_clears_only,
    fold_restore_target, fold_room_key_eq, fold_unread_visible, media_slider_thumb_diameter,
    auth_back_folds, auth_panel_visible, settings_returns, sign_in_lands_expanded,
    tray_route_opens_room, welcome_land_view, welcome_panel_widths,
};
pub use event::{
    AppAction, AuthInput, AuthState, CookieJar, HistoryShift, ProviderEvent, Secret,
    SidecarCommand, SyncPhase,
};
pub use model::{
    MessageContent, MessageId, MessageStatus, PeerKind, Platform, Room, RoomId, UnifiedMessage,
    apply_reaction, local_id, local_send_message, reaction_next_present, retry_send,
    send_row_replace, send_timeout_settle, transition_status,
};
pub use media::{
    DiskCache, DownloadEvent, DownloadState, MAX_AUDIO_BYTES, MAX_FILE_BYTES, MAX_IMAGE_BYTES,
    MAX_STICKER_BYTES, MAX_VIDEO_BYTES, MAX_VOICE_BYTES, MediaError, MediaEvent, MediaFetcher,
    MediaKey, MediaKind, MediaRef, MediaService, MediaSettings, MediaSource, MediaVariant,
    SAFE_OPEN_EXTENSIONS, MAX_AVATAR_BYTES, auto_download_allowed, cache_entry_evictable, cache_file_name,
    cache_file_name_with_extension, cache_fits, cache_ready_state, default_auto_download, format_file_size,
    harmful_extension, is_openable, is_revealable, lru_victim, open_with_default_app,
    path_is_contained, reveal_in_folder, safe_extension, sniff_image_extension, transition_download,
};
pub use notify::{
    INDIVIDUAL_TOASTS, TOAST_BUDGET, TOAST_PREVIEW_CHARS, burst_individual, burst_summary,
    is_live_message, notify_decision, should_notify, toast_preview,
};
pub use provider::{ChatProvider, ConnectedToken, CoreError};
pub use settings::{
    Settings, SettingsLoad, ThemePreference, WhatsAppBackend, backend_from_preference,
    notifications_allowed, seed_purge_needed, settings_backend_switch, settings_load_action,
    theme_from_preference, toast_body, whatsapp_backend_selection,
};
pub use state::{
    AppState, BadgeScale, EchoDecision, EchoHolds, ECHO_HOLD_CAP, FetchOutcome, PlatformSlot,
    PlatformStatus, RAM_ROOM_WINDOW, RoomState, RowBadge, SyncState, WindowState,
    advance_snapshot_watermark, badge_cap, badge_cap_rank, badge_units_scale, collapse_whitespace,
    compact_badge_label,
    date_separator, echo_matches_otid, exhausted_after_fetch, fetch_clears_guard,
    fetch_history_settles, fetch_history_throttled, group_continues, history_fetch_allowed,
    inbox_cmp, live_enters_window, merge_restored, next_sync_phase, next_unread_live,
    next_unread_row, newer_ts_wins, notify_on_new_row, own_message_while_shifted, pill_increments,
    platform_status, preferred_name, relink_clears_local, relink_next_auth,
    relink_notifies_removal, room_record, row_badge_label, row_badge_scale, snapshot_unread,
    snapshot_watermark_accepts, sync_complete, sync_done, sync_phase_for, sync_progress_allowed,
    typing_emits, unread_total, unread_total_visible, visible_unread_count,
    whatsapp_history_missing, window_capacity, window_state_for_has_newer, window_trim_len,
};
pub use store::{
    DEMO_ROOMS, RestoredContact, RestoredRoom, RoomRecord, SEARCH_PAGE_MAX, SearchPage, Store,
    backfill_name, open_writer, search_next_offset, search_page_size,
};
pub use writer::{
    STORE_BATCH_MAX, STORE_BATCH_WINDOW, STORE_QUEUE_CAPACITY, StoreJob, StoreWriter,
};
