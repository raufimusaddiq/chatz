//! Message composer UI, drafts, attachments, emoji picker, typing, and reliable send pipeline.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chat_core::{
    AppAction, ChatProvider, CoreError, MessageContent, MessageId, MessageStatus, Platform,
    ProviderEvent, RoomId, UnifiedMessage, WhatsAppBackend, local_id, local_send_message,
    typing_emits,
};
use provider_sidecar::{InstagramMark, MessengerMark, WhatsAppMark};
use provider_slack::SlackMark;
use provider_telegram::TelegramMark;
use rune::{
    ClipboardContent, El, FileDialogOptions, Tx, auto_grow, col, el, row, text, text_input,
};
use rune_kit::{ControlSize, IconButton, IconButtonVariant};

use crate::conversation::human_size;
use crate::design::controls::{self, Kind, Size};
use crate::design::icons::Icon;
use crate::shell::AppTheme;
use crate::{Ui, now_ms, platform_label};

/// T-29: a send with no provider ack within this window fails its row.
pub(crate) const SEND_TIMEOUT: Duration = Duration::from_secs(30);

/// T-29: pending-marker cap. Past it the oldest marker is failed instead of
/// kept, so the set can never grow without bound.
const PENDING_SEND_CAP: usize = 64;

/// T-29 review round 2: bounded otid index cap. Past it the oldest recorded
/// ack id is dropped, so the index can never grow without bound.
const OTID_INDEX_CAP: usize = 32;

/// T-29: one outbound typing signal per quiet window (law `typing_throttled_*`).
const TYPING_QUIET_MS: i64 = 3_000;

/// T-29: how long an inbound "X is typing..." stays in the header.
pub(crate) const TYPING_VISIBLE_MS: i64 = 6_000;

/// T-29: the attachment size cap. A bigger file shows a notice, never a send.
// ponytail: one cap for every platform (Telegram/WhatsApp/Slack all accept
// it); raise per-platform when a provider's real limit bites.
const MAX_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;

/// T-29: the static emoji set the picker offers. Rendered through the system
/// font fallback (USE RUNE note).
const EMOJI: [&str; 32] = [
    "😀", "😄", "😁", "😆", "😅", "😂", "🤣", "🙂",
    "😉", "😊", "😍", "😘", "😜", "🤪", "🤗", "🤔",
    "😐", "😴", "😪", "😷", "🤑", "😎", "🥳", "😭",
    "😤", "😱", "🤯", "👍", "👎", "👏", "🙏", "💪",
];

/// T-29: one in-flight send. `req_id` is the provider's request id; the
/// provider's ack/failure is routed back to `local_id` by it, never by room
/// order. The deadline is the ack timeout (law `send_timeout_fails`).
#[derive(Debug, Clone)]
pub(crate) struct PendingSend {
    pub(crate) req_id: MessageId,
    pub(crate) local_id: MessageId,
    pub(crate) platform: Platform,
    pub(crate) room: RoomId,
    pub(crate) deadline: Instant,
}

/// T-29: the message the composer is replying to. The quote bar shows
/// `label` + `preview`; the send passes `message_id` to the provider.
#[derive(Debug, Clone)]
pub(crate) struct ReplyTarget {
    pub(crate) message_id: MessageId,
    pub(crate) label: String,
    pub(crate) preview: String,
}

/// T-29: a file picked for attachment, shown as a chip until it is sent.
#[derive(Debug, Clone)]
pub(crate) struct PendingAttachment {
    pub(crate) path: PathBuf,
    pub(crate) name: String,
    pub(crate) size: u64,
}

/// T-29: the inbound typing indicator, with the wall-clock ms it expires.
#[derive(Debug, Clone)]
pub(crate) struct TypingState {
    pub(crate) platform: Platform,
    pub(crate) room: RoomId,
    #[allow(dead_code)]
    pub(crate) name: Option<String>,
    pub(crate) until: i64,
}

/// T-29: the composer stack. Notice, reply bar, attachment chip and emoji
/// panel sit above the multiline input; Attach/Emoji/Send stay bottom
/// aligned while the field auto-grows (rune `auto_grow`, 1..6 lines, then
/// scrolls). Enter sends, Shift+Enter breaks a line (rune text_input).
pub(crate) fn composer_stack(s: &Ui, theme: &AppTheme) -> El {
    let c = &theme.kit.c;
    let mut composer_stack = col()
        .key("composer-stack")
        .w_full()
        .h(crate::design::window::FOLD_COMPOSER_H)
        .px(16.0)
        .pt(6.0)
        .pb(14.0)
        .gap(8.0);
    if let Some(notice) = s.composer_notice.as_ref() {
        composer_stack = composer_stack.child(
            row()
                .key("composer-notice")
                .w_full()
                .px(10.0)
                .py(6.0)
                .gap(6.0)
                .center_y()
                .radius(theme.kit.radius.md)
                .fill(theme.roles.warn_bg)
                .child(Icon::Error.element(14.0, theme.roles.warn).a11y_hidden())
                .child(
                    text(notice.clone())
                        .font(theme.kit.ty.small)
                        .color(c.text_base),
                ),
        );
    }
    if let Some(reply) = s.reply_to.as_ref() {
        let label = reply.label.clone();
        let preview = reply.preview.clone();
        composer_stack = composer_stack.child(
            row()
                .key("reply-bar")
                .w_full()
                .px(10.0)
                .py(6.0)
                .gap(8.0)
                .center_y()
                .radius(theme.kit.radius.md)
                .fill(c.layer_01)
                .border(1.0, c.border_weak)
                .child(el().w(3.0).h(28.0).fill(theme.accent).radius(1.5))
                .child(
                    col()
                        .key("reply-quote")
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            text(format!("Replying to {label}"))
                                .font(theme.kit.ty.text_xsmall_medium)
                                .color(theme.roles.accent_text)
                                .truncate(),
                        )
                        .child(
                            text(preview)
                                .font(theme.kit.ty.small)
                                .color(c.text_muted)
                                .truncate(),
                        ),
                )
                .child(
                    IconButton::new(Icon::Clear.glyph())
                        .control_size(ControlSize::Small)
                        .variant(IconButtonVariant::GhostMuted)
                        .label("Cancel reply")
                        .on_press(|s: &mut Ui| {
                            s.reply_to = None;
                        })
                        .build(&theme.kit)
                        .key("reply-cancel"),
                ),
        );
    }
    if let Some(attachment) = s.attachment.as_ref() {
        // T-29 polish: a padded tray above the input, aligned with the
        // input's left edge, holding one rounded chip (icon, name, size, x).
        let name = attachment.name.clone();
        let size = human_size(attachment.size);
        composer_stack = composer_stack.child(
            row().key("attachment-tray").w_full().child(
                row()
                    .key("attachment-chip")
                    .gap(8.0)
                    .center_y()
                    .px(10.0)
                    .py(6.0)
                    .radius(theme.kit.radius.md)
                    .fill(c.layer_01)
                    .border(1.0, c.border_weak)
                    .child(Icon::File.element(15.0, theme.roles.accent_text).a11y_hidden())
                    .child(
                        text(name)
                            .font(theme.kit.ty.small_medium)
                            .color(c.text_base)
                            .truncate()
                            .max_w(320.0),
                    )
                    .child(
                        text(size)
                            .font(theme.kit.ty.small)
                            .color(c.text_muted),
                    )
                    .child(
                        IconButton::new(Icon::Clear.glyph())
                            .control_size(ControlSize::Small)
                            .variant(IconButtonVariant::GhostMuted)
                            .label("Remove attachment")
                            .on_press(|s: &mut Ui| {
                                // T-29 review: discarding the chip drops
                                // its paste temp file.
                                if let Some(attachment) = s.attachment.take() {
                                    drop_paste_file(&s.data_dir, &attachment.path);
                                }
                            })
                            .build(&theme.kit)
                            .key("attachment-remove"),
                    ),
            ),
        );
    }
    if s.emoji_open {
        let mut panel = row()
            .key("emoji-panel")
            .w_full()
            .padding(8.0)
            .flex_wrap()
            .gap(4.0)
            .radius(theme.kit.radius.md)
            .fill(c.layer_01)
            .border(1.0, c.border_weak);
        for emoji in EMOJI {
            panel = panel.child(theme.motion.control(
                row()
                    .key(format!("emoji-{emoji}"))
                    .role("button")
                    .label(format!("Insert {emoji}"))
                    .size(28.0, 28.0)
                    .center()
                    .radius(theme.kit.radius.sm)
                    .on_press(move |s: &mut Ui| {
                        s.composer.insert(emoji);
                    })
                    .child(text(emoji).font(theme.kit.ty.body).color(c.text_base)),
                c.layer_02,
                c.border_weak,
            ));
        }
        composer_stack = composer_stack.child(theme.motion.overlay(panel));
    }

    let field = text_input(&s.composer, theme.kit.ty.body)
        .key("composer")
        .w_full()
        .label("Message")
        .placeholder("Message", c.text_faint)
        .color(c.text_base)
        .on_edit(|s: &mut Ui| &mut s.composer)
        .on_submit(|s: &mut Ui, _tx| send_from_composer(s))
        .on_input_change(|s: &mut Ui, tx: &mut Tx| on_composer_change(s, tx))
        .on_input_paste(|s: &mut Ui, content: &ClipboardContent, _tx| {
            paste_into_composer(s, content)
        });

    let send_empty = s.composer.text.trim().is_empty() && s.attachment.is_none();
    let composer_card = row()
        .key("composer-bar")
        .w_full()
        .px(12.0)
        .py(8.0)
        .gap(8.0)
        .items_end()
        .radius(14.0)
        .fill(c.layer_01)
        .border(
            1.0,
            if s.drop_hover {
                theme.accent
            } else {
                c.border_weak
            },
        )
        .child(
            el().key("composer-shell")
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .min_h(32.0)
                .center_y()
                .px(4.0)
                .py(2.0)
                .on_drop_files(|s: &mut Ui, paths: &[PathBuf], _tx| {
                    if let Some(path) = paths.first() {
                        let size = std::fs::metadata(path).map_or(0, |meta| meta.len());
                        accept_attachment(s, path.clone(), size);
                    }
                })
                .accepts_files(|path: &Path| path.is_file())
                .on_drop_hover(|s: &mut Ui, hovering: bool, _tx| {
                    s.drop_hover = hovering;
                })
                .child(auto_grow(field, 1, 6)),
        )
        .child(
            IconButton::new(Icon::Paperclip.glyph())
                .control_size(ControlSize::Regular)
                .variant(IconButtonVariant::GhostMuted)
                .label("Attach file")
                .help("Attach a file")
                .on_press_tx(|_s: &mut Ui, tx: &mut Tx| {
                    let options = FileDialogOptions {
                        title: String::from("Attach a file"),
                        ..Default::default()
                    };
                    tx.open_file(options, |s: &mut Ui, result, _tx| match result {
                        Ok(Some(path)) => {
                            let size = std::fs::metadata(&path).map_or(0, |meta| meta.len());
                            accept_attachment(s, path, size);
                        }
                        Ok(None) => {}
                        Err(error) => s.composer_notice = Some(error.to_string()),
                    });
                })
                .build(&theme.kit)
                .key("attach-button"),
        )
        .child(
            IconButton::new(Icon::Smiley.glyph())
                .control_size(ControlSize::Regular)
                .variant(IconButtonVariant::GhostMuted)
                .expanded(s.emoji_open)
                .label("Emoji picker")
                .help("Emoji")
                .on_press(|s: &mut Ui| {
                    s.emoji_open = !s.emoji_open;
                })
                .build(&theme.kit)
                .key("emoji-button"),
        )
        .child(
            controls::button(&theme.kit, Kind::Primary, "Send", Size::Sm)
                .icon(Icon::Send.glyph())
                .disabled(send_empty)
                .on_press(send_from_composer)
                .build(&theme.kit)
                .key("send"),
        );

    composer_stack.child(composer_card)
}

/// T-29: composer send: an optimistic Sending row per part (text, then the
/// attachment), each dispatched to the provider with its request id. Draft,
/// reply, attachment and notice clear on dispatch.
fn send_from_composer(s: &mut Ui) {
    let body = s.composer.text.trim().to_owned();
    let Some((platform, room_id)) = s.selected.clone() else {
        return;
    };
    if body.is_empty() && s.attachment.is_none() {
        return;
    }
    let reply = s.reply_to.clone();
    let mut dispatched = false;
    if !body.is_empty() {
        dispatched = dispatch_text_send(s, platform, room_id.clone(), body, reply.as_ref());
    }
    // T-29 review: the paste temp file survives the enqueue - the provider
    // reads it after - and dies with the row's ack, its final enqueue
    // failure, a chip/row discard, or the startup sweep.
    if let Some(attachment) = s.attachment.take() {
        dispatched = dispatch_file_send(s, platform, room_id.clone(), attachment) || dispatched;
    }
    if dispatched {
        s.composer.text.clear();
        s.composer.set_caret(0);
        s.reply_to = None;
        s.composer_notice = None;
        s.drafts.set(platform, &room_id, "");
        s.typing_last = None;
        send_typing_to(s, platform, room_id, false);
    }
}

/// T-29: insert the optimistic Sending row (persisted immediately), hand the
/// text to the provider and track its request id. Returns whether the
/// provider accepted the command.
fn dispatch_text_send(
    s: &mut Ui,
    platform: Platform,
    room_id: RoomId,
    body: String,
    reply_to: Option<&ReplyTarget>,
) -> bool {
    let local_id = next_local_id(s);
    let message = local_send_message(
        platform,
        room_id.clone(),
        local_id.clone(),
        now_ms(),
        MessageContent::Text(body.clone()),
    );
    insert_local_row(s, &message);
    let result = send_text_to(
        s,
        platform,
        room_id.clone(),
        &body,
        reply_to.map(|reply| reply.message_id.clone()),
    );
    let accepted = result.is_ok();
    track_send(s, platform, room_id, local_id, result);
    accepted
}

/// T-29: the same pipeline for a picked file (document).
fn dispatch_file_send(
    s: &mut Ui,
    platform: Platform,
    room_id: RoomId,
    attachment: PendingAttachment,
) -> bool {
    let local_id = next_local_id(s);
    let message = local_send_message(
        platform,
        room_id.clone(),
        local_id.clone(),
        now_ms(),
        MessageContent::File {
            name: attachment.name.clone(),
            size: attachment.size,
            path: Some(attachment.path.to_string_lossy().into_owned()),
        },
    );
    insert_local_row(s, &message);
    let result = send_file_to(s, platform, room_id.clone(), &attachment.path);
    let accepted = result.is_ok();
    // T-29 review round 3: an enqueue failure keeps the paste file - the row
    // is persisted Failed with that path and stays retryable. Deletion only
    // happens on ack, on a discard, or at the reference-aware startup sweep.
    track_send(s, platform, room_id, local_id, result);
    accepted
}

/// T-29: persist and show the optimistic row before the provider sees it.
fn insert_local_row(s: &mut Ui, message: &UnifiedMessage) {
    if let Some(store) = s.store.as_ref()
        && let Err(error) = store.upsert_message(message)
    {
        let text = format!("store upsert failed: {error}");
        eprintln!("chatmux: {text}");
        s.store_error = Some(text);
    }
    s.app.reduce(AppAction::SendLocal {
        message: message.clone(),
    });
}

/// T-29 review: insert one delivered message through the store and the
/// reducer: the echo-release and overflow paths share it.
pub(crate) fn insert_delivered_message(s: &mut Ui, message: &UnifiedMessage) {
    let mut inserted = false;
    if let Some(store) = s.store.as_ref() {
        match store.upsert_message(message) {
            Ok(is_new) => inserted = is_new,
            Err(error) => {
                let text = format!("store upsert failed: {error}");
                eprintln!("chatmux: {text}");
                s.store_error = Some(text);
            }
        }
    }
    s.app.reduce(AppAction::MessageArrived {
        message: message.clone(),
        is_new_row: inserted,
    });
}

/// T-29: record the provider's request id against the local row, or fail the
/// row at once when the command was not even enqueued. Bounded: past the cap
/// the oldest unacked marker fails instead of leaking.
fn track_send(
    s: &mut Ui,
    platform: Platform,
    room: RoomId,
    local_id: MessageId,
    result: Result<MessageId, CoreError>,
) {
    match result {
        Ok(req_id) => {
            while s.pending_sends.len() >= PENDING_SEND_CAP {
                if let Some(stale) = s.pending_sends.pop_front() {
                    fail_send_row(
                        s,
                        stale.platform,
                        &stale.room,
                        &stale.local_id,
                        MessageStatus::Failed,
                    );
                }
            }
            s.pending_sends.push_back(PendingSend {
                req_id,
                local_id,
                platform,
                room,
                deadline: Instant::now() + SEND_TIMEOUT,
            });
        }
        Err(error) => {
            s.composer_notice = Some(error.to_string());
            fail_send_row(s, platform, &room, &local_id, MessageStatus::Failed);
        }
    }
}

/// T-29 review round 2: record an ack's invented id against its otid, so the
/// echo carrying the REAL server id can replace it. Bounded: past the cap the
/// oldest entry is dropped.
pub(crate) fn push_otid(s: &mut Ui, otid: MessageId, meta_id: MessageId) {
    while s.otid_index.len() >= OTID_INDEX_CAP
        && s.otid_index.pop_front().is_some()
    {}
    s.otid_index.push_back((otid, meta_id));
}

/// T-29 review round 2: discard a failed send: the row leaves the room, its
/// SQLite row goes with it, and its paste temp file too.
pub(crate) fn discard_failed_row(
    s: &mut Ui,
    platform: Platform,
    room: RoomId,
    message_id: MessageId,
) {
    let paste = s.app.room(platform, &room).and_then(|state| {
        state
            .messages()
            .find(|message| message.id() == &message_id)
            .and_then(|message| match message.content() {
                MessageContent::File { path: Some(path), .. } => Some(path.clone()),
                _ => None,
            })
    });
    s.app.reduce(AppAction::RowDiscarded {
        platform,
        room_id: room.clone(),
        message_id: message_id.clone(),
    });
    if let Some(store) = s.store.as_ref()
        && let Err(error) = store.delete_message(platform, &room, &message_id)
    {
        let text = format!("store discard failed: {error}");
        eprintln!("chatmux: {text}");
        s.store_error = Some(text);
    }
    if let Some(path) = paste {
        drop_paste_file(&s.data_dir, Path::new(&path));
    }
}

/// T-29: mark one send row with a status in RAM and SQLite; the failure and
/// timeout paths share it.
pub(crate) fn fail_send_row(
    s: &mut Ui,
    platform: Platform,
    room: &RoomId,
    local_id: &MessageId,
    status: MessageStatus,
) {
    s.app.reduce(ProviderEvent::MessageStatusUpdated {
        platform,
        room_id: room.clone(),
        message_id: local_id.clone(),
        status,
    });
    if let Some(store) = s.store.as_ref()
        && let Err(error) = store.advance_status(platform, room, local_id, status)
    {
        let text = format!("store status update failed: {error}");
        eprintln!("chatmux: {text}");
        s.store_error = Some(text);
    }
}

/// T-29: disconnect, sign-out and crash fail every pending send of one
/// platform; no marker may leak.
pub(crate) fn fail_platform_pending(s: &mut Ui, platform: Platform) {
    let stale: Vec<(RoomId, MessageId)> = s
        .pending_sends
        .iter()
        .filter(|pending| pending.platform == platform)
        .map(|pending| (pending.room.clone(), pending.local_id.clone()))
        .collect();
    s.pending_sends.retain(|pending| pending.platform != platform);
    for (room, local_id) in stale {
        fail_send_row(s, platform, &room, &local_id, MessageStatus::Failed);
    }
}

/// T-29: the client-generated local id of the next send row. T-29 review:
/// `local-<launch nonce>-<seq>-<random>`, unique across restarts; T-29 review
/// round 2 adds the random component and a store check, so a fresh id never
/// equals a persisted one.
fn next_local_id(s: &mut Ui) -> MessageId {
    let mut attempts = 0_usize;
    loop {
        s.send_seq = s.send_seq.saturating_add(1);
        let candidate = local_id(s.launch_nonce, s.send_seq, random_nonce());
        let held = s
            .store
            .as_ref()
            .is_some_and(|store| store.has_message_id(&candidate).unwrap_or(true));
        attempts = attempts.saturating_add(1);
        if !held || attempts >= 4 {
            return candidate;
        }
    }
}

/// T-29 review round 2: the random component of a local id; the clock is the
/// fallback when the OS RNG refuses.
fn random_nonce() -> u64 {
    getrandom::u64().unwrap_or_else(|_| u64::try_from(now_ms()).unwrap_or(0))
}

/// T-29: retry a Failed row: the reducer moves it Failed -> Sending under the
/// same id (laws `retry_only_from_failed`, `retry_reuses_row`), SQLite follows,
/// and the content is re-dispatched with a fresh request id.
pub(crate) fn retry_failed_send(
    s: &mut Ui,
    platform: Platform,
    room: RoomId,
    message_id: MessageId,
) {
    let Some(content) = s.app.room(platform, &room).and_then(|state| {
        state
            .messages()
            .find(|message| message.id() == &message_id)
            .map(|message| message.content().clone())
    }) else {
        return;
    };
    // T-29 review: a file retry re-validates the stored path before anything
    // moves: it must exist, be a regular file and fit the cap (metadata only,
    // never reads the body). The row keeps its Failed status with a reason.
    if let MessageContent::File {
        path: Some(path),
        name, ..
    } = &content
        && let Err(reason) = attachment_retry_check(Path::new(path), MAX_ATTACHMENT_BYTES)
    {
        s.composer_notice = Some(format!("{name}: {reason}"));
        return;
    }
    // T-29 review: the dispatch rides on the reducer's transition, so a
    // double activation (a second press while the row is already Sending)
    // sends once.
    if !s.app.reduce(AppAction::SendRetry {
        platform,
        room_id: room.clone(),
        message_id: message_id.clone(),
    }) {
        return;
    }
    if let Some(store) = s.store.as_ref()
        && let Err(error) = store.retry_status(platform, &room, &message_id)
    {
        let text = format!("store retry failed: {error}");
        eprintln!("chatmux: {text}");
        s.store_error = Some(text);
    }
    let result = match content {
        MessageContent::Text(body) => send_text_to(s, platform, room.clone(), &body, None),
        MessageContent::File { path: Some(path), .. } => {
            send_file_to(s, platform, room.clone(), Path::new(&path))
        }
        _ => Err(CoreError::Provider(String::from("nothing to retry"))),
    };
    track_send(s, platform, room, message_id, result);
}

/// T-29: a composer edit keeps the room's draft current (law
/// `draft_isolation_other_room`) and fires the throttled typing signal.
fn on_composer_change(s: &mut Ui, _tx: &mut Tx) {
    if let Some((platform, room_id)) = s.selected.clone() {
        // Item 19: save the caret with the draft text so a room switch
        // restores it. trim_end keeps the stored text; set_with_caret clamps.
        let text = s.composer.text.trim_end().to_owned();
        let caret = s.composer.range().1.min(text.len());
        s.drafts.set_with_caret(platform, &room_id, &text, caret);
    }
    maybe_send_typing(s);
}

/// T-29: the throttled typing signal: the first always goes, later ones only
/// after TYPING_QUIET_MS (laws `typing_first_emits`,
/// `typing_throttled_within_quiet`, `typing_emits_after_quiet`). An empty
/// composer cancels immediately.
fn maybe_send_typing(s: &mut Ui) {
    let Some((platform, room_id)) = s.selected.clone() else {
        return;
    };
    if s.composer.text.trim().is_empty() {
        s.typing_last = None;
        send_typing_to(s, platform, room_id, false);
        return;
    }
    let now = now_ms();
    let last = s.typing_last.unwrap_or(0);
    if typing_emits(s.typing_last.is_some(), now, last, TYPING_QUIET_MS) {
        s.typing_last = Some(now);
        send_typing_to(s, platform, room_id, true);
    }
}

/// T-29: paste handling: a clipboard image becomes a temp-file attachment
/// chip (USE RUNE: `ClipboardContent::image()`).
fn paste_into_composer(s: &mut Ui, content: &ClipboardContent) -> bool {
    let Some(image) = content.image() else {
        return false;
    };
    let dir = s.data_dir.join("pastes");
    let path = dir.join(format!("paste-{}.png", now_ms()));
    if std::fs::create_dir_all(&dir).is_err() || std::fs::write(&path, image.png()).is_err() {
        s.composer_notice = Some(String::from("could not save the pasted image"));
        return true;
    }
    let size = u64::try_from(image.png().len()).unwrap_or(0);
    accept_attachment(s, path, size);
    true
}

/// T-29: accept one picked/dropped/pasted file: platform support and the size
/// cap gate it; the winner becomes the attachment chip.
fn accept_attachment(s: &mut Ui, path: PathBuf, size: u64) {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| String::from("file"));
    let Some(platform) = s.selected.as_ref().map(|(platform, _)| *platform) else {
        return;
    };
    if !platform_supports_files(platform) {
        s.composer_notice =
            Some(format!("not supported on {}", platform_label(platform)));
        return;
    }
    if size > MAX_ATTACHMENT_BYTES {
        s.composer_notice = Some(format!(
            "{} is over the {} cap",
            name,
            human_size(MAX_ATTACHMENT_BYTES)
        ));
        return;
    }
    s.attachment = Some(PendingAttachment { path, name, size });
    s.composer_notice = None;
}

/// T-29: which platforms can receive a document send. T-51: Instagram and
/// Messenger join — messagix uploads every media type both platforms accept
/// (image, video, audio, document) through its Mercury endpoint. The gate
/// stays the single explicit answer: a platform without upload support says
/// so here (a composer notice), never as a silent failure.
pub fn platform_supports_files(platform: Platform) -> bool {
    matches!(
        platform,
        Platform::Telegram
            | Platform::WhatsApp
            | Platform::Instagram
            | Platform::Messenger
            | Platform::Slack
    )
}

/// T-29 review: the file retry's path gate: exists, a regular file, within
/// the cap. Metadata only, never reads the body.
pub fn attachment_retry_check(path: &Path, cap: u64) -> Result<(), String> {
    match std::fs::metadata(path) {
        Err(error) => Err(format!("file is gone ({error})")),
        Ok(meta) if !meta.is_file() => Err(String::from("not a regular file")),
        Ok(meta) if meta.len() > cap => Err(format!("over the {} cap", human_size(cap))),
        Ok(_) => Ok(()),
    }
}

/// T-29 review: remove one paste temp file (after dispatch, success or
/// failure).
pub fn drop_paste_file(data_dir: &Path, path: &Path) {
    if path.starts_with(data_dir.join("pastes"))
        && let Err(error) = std::fs::remove_file(path)
    {
        eprintln!("chatmux: paste file {} not removed: {error}", path.display());
    }
}

/// T-29 review: startup sweep of `<data>/pastes`: paste temp files only live
/// for one session. T-29 review round 2: a file a persisted row still
/// references (a Failed row kept for Retry) survives the sweep. Returns how
/// many files it removed.
pub fn sweep_pastes(data_dir: &Path, referenced: &BTreeSet<String>) -> usize {
    let dir = data_dir.join("pastes");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut removed = 0_usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if referenced.contains(path.to_string_lossy().as_ref()) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            removed = removed.saturating_add(1);
        }
    }
    removed
}

/// L4: every send takes its capability token from AppState, so no platform can
/// send while it is not Connected. There is no mock fallback in any build.
/// Returns the provider's request id (T-29 send pipeline).
fn send_text_to(
    s: &mut Ui,
    platform: Platform,
    room_id: RoomId,
    body: &str,
    reply_to: Option<MessageId>,
) -> Result<MessageId, CoreError> {
    match platform {
        Platform::Telegram => match s.telegram.as_ref() {
            Some(provider) => match s.app.connected::<TelegramMark>(Platform::Telegram) {
                Some(token) => provider.send_text(&token, &room_id, body, reply_to.as_ref()),
                None => Err(CoreError::NotConnected(platform)),
            },
            None => Err(CoreError::NotConnected(platform)),
        },
        Platform::WhatsApp => match s.wa_backend {
            WhatsAppBackend::Native => match s.wa_native.as_ref() {
                Some(provider) => match s.app.connected::<provider_whatsapp::WhatsAppMark>(
                    Platform::WhatsApp,
                ) {
                    Some(token) => provider.send_text(&token, &room_id, body, reply_to.as_ref()),
                    None => Err(CoreError::NotConnected(platform)),
                },
                None => Err(CoreError::NotConnected(platform)),
            },
            WhatsAppBackend::Sidecar => match s.whatsapp.as_ref() {
                Some(provider) => match s.app.connected::<WhatsAppMark>(Platform::WhatsApp) {
                    Some(token) => provider.send_text(&token, &room_id, body, reply_to.as_ref()),
                    None => Err(CoreError::NotConnected(platform)),
                },
                None => Err(CoreError::NotConnected(platform)),
            },
        },
        Platform::Instagram => match s.instagram.as_ref() {
            Some(provider) => match s.app.connected::<InstagramMark>(Platform::Instagram) {
                Some(token) => provider.send_text(&token, &room_id, body, reply_to.as_ref()),
                None => Err(CoreError::NotConnected(platform)),
            },
            None => Err(CoreError::NotConnected(platform)),
        },
        Platform::Messenger => match s.messenger.as_ref() {
            Some(provider) => match s.app.connected::<MessengerMark>(Platform::Messenger) {
                Some(token) => provider.send_text(&token, &room_id, body, reply_to.as_ref()),
                None => Err(CoreError::NotConnected(platform)),
            },
            None => Err(CoreError::NotConnected(platform)),
        },
        Platform::Slack => match s.slack.as_ref() {
            Some(provider) => match s.app.connected::<SlackMark>(Platform::Slack) {
                Some(token) => provider.send_text(&token, &room_id, body, reply_to.as_ref()),
                None => Err(CoreError::NotConnected(platform)),
            },
            None => Err(CoreError::NotConnected(platform)),
        },
    }
}

/// T-29: file sends through the same L4 token gate.
fn send_file_to(
    s: &mut Ui,
    platform: Platform,
    room_id: RoomId,
    path: &Path,
) -> Result<MessageId, CoreError> {
    match platform {
        Platform::Telegram => match s.telegram.as_ref() {
            Some(provider) => match s.app.connected::<TelegramMark>(Platform::Telegram) {
                Some(token) => provider.send_file(&token, &room_id, path),
                None => Err(CoreError::NotConnected(platform)),
            },
            None => Err(CoreError::NotConnected(platform)),
        },
        Platform::WhatsApp => match s.wa_backend {
            WhatsAppBackend::Native => match s.wa_native.as_ref() {
                Some(provider) => match s.app.connected::<provider_whatsapp::WhatsAppMark>(
                    Platform::WhatsApp,
                ) {
                    Some(token) => provider.send_file(&token, &room_id, path),
                    None => Err(CoreError::NotConnected(platform)),
                },
                None => Err(CoreError::NotConnected(platform)),
            },
            WhatsAppBackend::Sidecar => match s.whatsapp.as_ref() {
                Some(provider) => match s.app.connected::<WhatsAppMark>(Platform::WhatsApp) {
                    Some(token) => provider.send_file(&token, &room_id, path),
                    None => Err(CoreError::NotConnected(platform)),
                },
                None => Err(CoreError::NotConnected(platform)),
            },
        },
        Platform::Slack => match s.slack.as_ref() {
            Some(provider) => match s.app.connected::<SlackMark>(Platform::Slack) {
                Some(token) => provider.send_file(&token, &room_id, path),
                None => Err(CoreError::NotConnected(platform)),
            },
            None => Err(CoreError::NotConnected(platform)),
        },
        Platform::Instagram | Platform::Messenger => Err(CoreError::Provider(format!(
            "not supported on {}",
            platform_label(platform)
        ))),
    }
}

/// T-29: outbound typing through the same L4 token gate.
fn send_typing_to(s: &mut Ui, platform: Platform, room_id: RoomId, typing: bool) {
    match platform {
        Platform::Telegram => {
            if let Some(provider) = s.telegram.as_ref()
                && let Some(token) = s.app.connected::<TelegramMark>(Platform::Telegram)
            {
                let _ = provider.send_typing(&token, &room_id, typing);
            }
        }
        Platform::WhatsApp => match s.wa_backend {
            WhatsAppBackend::Native => {
                if let Some(provider) = s.wa_native.as_ref()
                    && let Some(token) =
                        s.app.connected::<provider_whatsapp::WhatsAppMark>(Platform::WhatsApp)
                {
                    let _ = provider.send_typing(&token, &room_id, typing);
                }
            }
            WhatsAppBackend::Sidecar => {
                if let Some(provider) = s.whatsapp.as_ref()
                    && let Some(token) = s.app.connected::<WhatsAppMark>(Platform::WhatsApp)
                {
                    let _ = provider.send_typing(&token, &room_id, typing);
                }
            }
        },
        Platform::Instagram => {
            if let Some(provider) = s.instagram.as_ref()
                && let Some(token) = s.app.connected::<InstagramMark>(Platform::Instagram)
            {
                let _ = provider.send_typing(&token, &room_id, typing);
            }
        }
        Platform::Messenger => {
            if let Some(provider) = s.messenger.as_ref()
                && let Some(token) = s.app.connected::<MessengerMark>(Platform::Messenger)
            {
                let _ = provider.send_typing(&token, &room_id, typing);
            }
        }
        Platform::Slack => {
            if let Some(provider) = s.slack.as_ref()
                && let Some(token) = s.app.connected::<SlackMark>(Platform::Slack)
            {
                let _ = provider.send_typing(&token, &room_id, typing);
            }
        }
    }
}

/// Item 9: whether the platform's provider carries the reaction capability.
/// Compile-time consts per provider, so the gate can never drift from the
/// implementation; the WhatsApp backend picks between the native worker (no
/// reaction primitive) and the sidecar (whatsmeow reactions).
pub(crate) fn reaction_supported(platform: Platform, wa_backend: WhatsAppBackend) -> bool {
    match (platform, wa_backend) {
        (Platform::Telegram, _) => {
            <provider_telegram::TelegramProvider as ChatProvider>::SUPPORTS_REACTIONS
        }
        (Platform::Slack, _) => <provider_slack::SlackProvider as ChatProvider>::SUPPORTS_REACTIONS,
        (Platform::WhatsApp, WhatsAppBackend::Sidecar) => {
            <provider_sidecar::SidecarProvider<WhatsAppMark> as ChatProvider>::SUPPORTS_REACTIONS
        }
        (Platform::WhatsApp, WhatsAppBackend::Native) => {
            <provider_whatsapp::WhatsAppProvider as ChatProvider>::SUPPORTS_REACTIONS
        }
        (Platform::Instagram, _) => {
            <provider_sidecar::SidecarProvider<InstagramMark> as ChatProvider>::SUPPORTS_REACTIONS
        }
        (Platform::Messenger, _) => {
            <provider_sidecar::SidecarProvider<MessengerMark> as ChatProvider>::SUPPORTS_REACTIONS
        }
    }
}

/// Item 9: one emoji reaction through the same L4 token gate as sends.
/// `sender` is the target message's author (WhatsApp keys a reaction by it).
pub(crate) fn set_reaction_to(
    s: &mut Ui,
    platform: Platform,
    room_id: RoomId,
    message_id: MessageId,
    sender: Option<RoomId>,
    emoji: &str,
    present: bool,
) -> Result<(), CoreError> {
    match platform {
        Platform::Telegram => match s.telegram.as_ref() {
            Some(provider) => match s.app.connected::<TelegramMark>(Platform::Telegram) {
                Some(token) => provider.set_reaction(
                    &token,
                    &room_id,
                    &message_id,
                    sender.as_ref(),
                    emoji,
                    present,
                ),
                None => Err(CoreError::NotConnected(platform)),
            },
            None => Err(CoreError::NotConnected(platform)),
        },
        Platform::WhatsApp => match s.wa_backend {
            WhatsAppBackend::Native => match s.wa_native.as_ref() {
                Some(provider) => match s.app.connected::<provider_whatsapp::WhatsAppMark>(
                    Platform::WhatsApp,
                ) {
                    Some(token) => provider.set_reaction(
                        &token,
                        &room_id,
                        &message_id,
                        sender.as_ref(),
                        emoji,
                        present,
                    ),
                    None => Err(CoreError::NotConnected(platform)),
                },
                None => Err(CoreError::NotConnected(platform)),
            },
            WhatsAppBackend::Sidecar => match s.whatsapp.as_ref() {
                Some(provider) => match s.app.connected::<WhatsAppMark>(Platform::WhatsApp) {
                    Some(token) => provider.set_reaction(
                        &token,
                        &room_id,
                        &message_id,
                        sender.as_ref(),
                        emoji,
                        present,
                    ),
                    None => Err(CoreError::NotConnected(platform)),
                },
                None => Err(CoreError::NotConnected(platform)),
            },
        },
        Platform::Instagram => match s.instagram.as_ref() {
            Some(provider) => match s.app.connected::<InstagramMark>(Platform::Instagram) {
                Some(token) => provider.set_reaction(
                    &token,
                    &room_id,
                    &message_id,
                    sender.as_ref(),
                    emoji,
                    present,
                ),
                None => Err(CoreError::NotConnected(platform)),
            },
            None => Err(CoreError::NotConnected(platform)),
        },
        Platform::Messenger => match s.messenger.as_ref() {
            Some(provider) => match s.app.connected::<MessengerMark>(Platform::Messenger) {
                Some(token) => provider.set_reaction(
                    &token,
                    &room_id,
                    &message_id,
                    sender.as_ref(),
                    emoji,
                    present,
                ),
                None => Err(CoreError::NotConnected(platform)),
            },
            None => Err(CoreError::NotConnected(platform)),
        },
        Platform::Slack => match s.slack.as_ref() {
            Some(provider) => match s.app.connected::<SlackMark>(Platform::Slack) {
                Some(token) => provider.set_reaction(
                    &token,
                    &room_id,
                    &message_id,
                    sender.as_ref(),
                    emoji,
                    present,
                ),
                None => Err(CoreError::NotConnected(platform)),
            },
            None => Err(CoreError::NotConnected(platform)),
        },
    }
}
