//! Conversation view: header, message list, grouping, date separators, and history paging.

use std::borrow::Cow;
use std::time::{Duration, Instant};

use chat_core::{
    AppAction, AppState, FetchOutcome, FoldNextRow, FoldReturnAnchor, FoldRoomKey, FoldSignal,
    FoldView, HistoryShift, MessageContent, MessageId, MessageStatus, Platform, RoomId,
    UnifiedMessage, WhatsAppBackend, WindowState, date_separator, draft_restore_caret,
    exhausted_after_fetch, fetch_history_settles, fetch_history_throttled, fold_collapse,
    fold_expand, fold_next_row_kind, fold_open_clears_only, fold_room_key_eq, group_continues,
    history_fetch_allowed, reaction_next_present, window_capacity,
};
use rune::tok::{self, motion, radius, space};
use rune::{
    Cx, El, GrowthSpec, Key, KeyEvent, ScrollSpec, Span, TextEdit, TextStyle, Tx, col, el, row,
    text, text_input,
};
use rune_kit::{ControlSize, IconButton, IconButtonVariant};

use crate::auth::{
    ensure_instagram, ensure_messenger, ensure_whatsapp, meta_auth_area, slack_auth_area,
    telegram_auth_area, whatsapp_auth_area,
};
use crate::composer::{
    ReplyTarget, composer_stack, discard_failed_row, reaction_supported, retry_failed_send,
    set_reaction_to,
};
use crate::design::avatar::Avatar;
use crate::design::chat_fx::{self, ActionBarAction};
use crate::design::feedback::{ToastKind, ToastSpec};
use crate::design::icons::Icon;
use crate::design::theme::{BUBBLE_RADIUS, contrast};
use crate::media::{
    album_continues, is_sticker_message, is_visual_media, message_media_caption,
    render_album_grid, render_message_media,
};
use crate::room_list::{clock_time, day_separator_label, full_date, local_day};
use crate::shell::AppTheme;
use crate::{HISTORY_PAGE, Ui, content_text, now_ms, platform_label, queue_reaction};

/// Platform whose auth panel replaces the chat surface when it is not connected.
/// The panel lives in Expanded (`chat_area`); List keeps the room list so a
/// disconnected platform sitting behind the inbox never hides the chats.
pub(crate) fn auth_panel_for(s: &Ui) -> Option<Platform> {
    let connected = s.app.auth_state(s.active) == chat_core::AuthState::Connected;
    if chat_core::auth_panel_visible(connected, s.fold_view == FoldView::Expanded) {
        Some(s.active)
    } else {
        None
    }
}

/// Backstop for a provider fetch that never reports done.
const HISTORY_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
enum ChatItem {
    Date { key: String, label: String },
    Unread,
    Message(DisplayMessage),
    Album(Vec<DisplayMessage>),
}

impl ChatItem {
    fn key(&self) -> String {
        match self {
            Self::Date { key, .. } => key.clone(),
            Self::Unread => String::from("new-messages"),
            Self::Message(display) => format!("row-{}", display.message.id()),
            Self::Album(items) => format!(
                "album-{}",
                items.first().map_or("empty", |d| d.message.id().as_str())
            ),
        }
    }
}

#[derive(Clone)]
struct DisplayMessage {
    message: UnifiedMessage,
    first_in_group: bool,
}

fn date_separator_row(label: &str, theme: &AppTheme) -> El {
    chat_fx::date_separator(label, &theme.kit)
}

/// The sender name's colour: the FNV name ramp the avatars use, with `dark`
/// picking the palette. The light palette's accents wash out on the
/// `#e0e2e6` bubble (2.3–3.3:1), so the ink darkens toward black until the
/// pair clears 4.5:1 — the same pattern as `accent_fill` in `design::theme`.
/// Dark bubbles already clear the floor, so the loop exits at once there.
pub fn name_color(name: &str, dark: bool, bubble: rune::Color) -> rune::Color {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut color = tok::accent((hash % 6) as usize, dark);
    for _ in 0..20 {
        if contrast(color, bubble) >= 4.55 {
            return color;
        }
        color = color.mix(rune::Color::BLACK, 0.05);
    }
    color
}

fn unread_divider(theme: &AppTheme) -> El {
    let accent = theme.accent;
    row()
        .key("new-messages-divider")
        .w_full()
        .px(20.0)
        .h(24.0)
        .gap(space::S2)
        .center_y()
        .child(el().grow(1.0).h(1.0).fill(accent))
        .child(
            text("New messages")
                .font(theme.kit.ty.text_xsmall_medium)
                .color(accent),
        )
        .child(el().grow(1.0).h(1.0).fill(accent))
}

pub(crate) fn human_size(bytes: u64) -> String {
    if bytes == 0 {
        return String::new();
    }
    let kb = bytes as f64 / 1024.0;
    if kb < 1024.0 {
        format!("{kb:.0} KB")
    } else {
        format!("{:.1} MB", kb / 1024.0)
    }
}

/// Byte ranges of `http(s)://` links in `text`, with trailing sentence
/// punctuation trimmed. Built without slicing so the zero-panic lints hold.
fn url_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    const PREFIXES: [&[u8]; 3] = [b"https://", b"http://", b"mailto:"];
    let bytes = text.as_bytes();
    let mut ranges = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let prefix = PREFIXES
            .iter()
            .find(|prefix| bytes.get(index..index.saturating_add(prefix.len())) == Some(*prefix));
        let Some(prefix) = prefix else {
            index += 1;
            continue;
        };
        let start = index;
        let mut end = index.saturating_add(prefix.len());
        while end < bytes.len()
            && bytes
                .get(end)
                .copied()
                .is_some_and(|byte| !byte.is_ascii_whitespace())
        {
            end += 1;
        }
        let mut stop = end;
        while stop > start {
            match bytes.get(stop.saturating_sub(1)).copied() {
                Some(b'.' | b',' | b')' | b']' | b';' | b':') => stop -= 1,
                _ => break,
            }
        }
        if stop > start {
            ranges.push(start..stop);
        }
        index = end;
    }
    ranges
}

fn message_text(body: &str, theme: &AppTheme, from_me: bool) -> El {
    let ink = if from_me {
        theme.roles.accent_text
    } else {
        theme.kit.c.text_base
    };
    let mut field = text(body.to_owned())
        .font(theme.kit.ty.body)
        .color(ink)
        .wrap_anywhere()
        .selectable(true)
        .shrink()
        .min_w(0.0);
    let color = if from_me {
        theme.roles.accent_text
    } else {
        theme.roles.accent_link
    };
    let mut spans = Vec::new();
    for range in url_ranges(body) {
        let url = body.get(range.clone()).unwrap_or_default().to_owned();
        spans.push(
            Span::new(range.start, range.end)
                .color(color)
                .underline(color),
        );
        field = field.link(
            rune::Link::new(range, url)
                .hover(rune::LinkPaint::new().underline(color)),
        );
    }
    if !spans.is_empty() {
        field = field.spans(spans);
    }
    field.on_link(|_s: &mut Ui, url: &str, tx: &mut Tx| {
        let _ = tx.open_url(url);
    })
}

fn status_ticks(status: MessageStatus, theme: &AppTheme, from_me: bool) -> El {
    if !from_me {
        return chat_fx::status_ticks(status, &theme.kit, &theme.motion);
    }
    let ink = theme.roles.accent_text.alpha(0.85);
    match status {
        MessageStatus::Sending => Icon::Clock.element(12.5, ink).help("Sending"),
        MessageStatus::Sent => Icon::Check.element(12.5, ink).help("Sent"),
        MessageStatus::Delivered => Icon::DoubleCheck.element(12.5, ink).help("Delivered"),
        MessageStatus::Read => Icon::DoubleCheck
            .element(12.5, chat_fx::read_ink(&theme.roles))
            .help("Read"),
        MessageStatus::Failed => chat_fx::status_ticks(status, &theme.kit, &theme.motion),
    }
}

pub(crate) fn chat_area(s: &Ui, cx: &mut Cx<Ui>, theme: &AppTheme) -> El {
    let c = &theme.kit.c;
    if let Some(auth_platform) = auth_panel_for(s) {
        let panel = match auth_platform {
            Platform::WhatsApp => whatsapp_auth_area(s, theme),
            Platform::Instagram | Platform::Messenger => meta_auth_area(s, theme, auth_platform),
            Platform::Slack => slack_auth_area(s, theme),
            Platform::Telegram => telegram_auth_area(s, theme),
        };
        return col()
            .key("auth-wrap")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(
                row()
                    .key("auth-back-bar")
                    .w_full()
                    .h(52.0)
                    .px(16.0)
                    .gap(10.0)
                    .center_y()
                    .child(
                        IconButton::new(Icon::ChevronLeft.glyph())
                            .control_size(ControlSize::Regular)
                            .variant(IconButtonVariant::GhostMuted)
                            .label("Chats")
                            .help("Back to chats")
                            .on_press(|s: &mut Ui| crate::auth::auth_back(s))
                            .build(&theme.kit)
                            .key("auth-back"),
                    )
                    .child(
                        text(crate::platform_label(auth_platform))
                            .font(theme.kit.ty.ui_medium)
                            .color(c.text_base),
                    ),
            )
            .child(panel);
    }

    let selected = s.selected.as_ref().and_then(|(platform, id)| {
        s.app
            .rooms()
            .find(|room| room.platform == *platform && room.id.as_str() == id.as_str())
    });

    let messages: Vec<UnifiedMessage> = selected
        .and_then(|room| s.app.room(room.platform, &room.id))
        .map(|state| state.messages().cloned().collect())
        .unwrap_or_default();

    let room_key = selected.map(|room| (room.platform, room.id.clone()));
    let loading_history = room_key
        .as_ref()
        .is_some_and(|key| s.history_older_in_flight.contains(key));
    let pending_new = selected
        .and_then(|room| s.app.room(room.platform, &room.id))
        .map_or(0, chat_core::RoomState::pending_new);
    let now = now_ms();
    let query = if s.chat_search_open {
        s.chat_search.text.trim().to_lowercase()
    } else {
        String::new()
    };
    let mut items: Vec<ChatItem> = Vec::with_capacity(messages.len().saturating_add(4));
    let mut prev_sender: Option<(bool, Option<String>)> = None;
    let mut prev_ts: Option<i64> = None;
    let mut prev_day: Option<i64> = None;
    for message in &messages {
        if !query.is_empty()
            && !content_text(message.content())
                .to_lowercase()
                .contains(&query)
        {
            continue;
        }
        let day = local_day(message.timestamp()).unwrap_or(0);
        if date_separator(prev_day.is_some(), prev_day.unwrap_or(0), day) {
            items.push(ChatItem::Date {
                key: format!("date-{day}"),
                label: day_separator_label(message.timestamp(), now),
            });
        }
        if s.first_unread.as_ref().is_some_and(|id| id == message.id()) {
            items.push(ChatItem::Unread);
        }
        let sender = (
            message.is_from_me(),
            message.sender_name().map(str::to_owned),
        );
        let same_sender = prev_sender.as_ref() == Some(&sender) && prev_day == Some(day);
        let gap = prev_ts.map_or(i64::MAX, |prev| message.timestamp().saturating_sub(prev));
        let first_in_group = !group_continues(same_sender, gap);
        let display = DisplayMessage {
            message: message.clone(),
            first_in_group,
        };
        let visual = is_visual_media(message);
        let mut pushed_into_album = false;
        if let Some(last) = items.last_mut() {
            match last {
                ChatItem::Album(album)
                    if album_continues(
                        same_sender && prev_day == Some(day),
                        gap,
                        visual,
                        album.len(),
                    ) =>
                {
                    album.push(display.clone());
                    pushed_into_album = true;
                }
                ChatItem::Message(first)
                    if album_continues(
                        same_sender && prev_day == Some(day),
                        gap,
                        is_visual_media(&first.message) && visual,
                        1,
                    ) =>
                {
                    let first_clone = first.clone();
                    *last = ChatItem::Album(vec![first_clone, display.clone()]);
                    pushed_into_album = true;
                }
                _ => {}
            }
        }
        if !pushed_into_album {
            items.push(ChatItem::Message(display));
        }
        prev_sender = Some(sender);
        prev_ts = Some(message.timestamp());
        prev_day = Some(day);
    }
    let empty = messages.is_empty();
    let no_matches = items.is_empty() && !empty;
    let message_count = items.len();
    // The bubble cap follows the message pane: ~66% of its width, clamped to a
    // sensible pixel range. Read after layout, so the first frame uses the
    // fallback and the next settles.
    let bubble_max = cx
        .layout_size("messages-scroll")
        .map_or(640.0, |[width, _]| (width * 0.66).clamp(240.0, 620.0));
    let row_keys = items.clone();
    let rows = items;
    let mut body = col().key("chat-body").w_full().grow(1.0).min_h(0.0);
    if loading_history {
        body = body.child(
            row()
                .key("history-loading")
                .w_full()
                .h(24.0)
                .center()
                .child(
                    text("Loading older messages...")
                        .font(theme.kit.ty.small)
                        .color(c.text_muted),
                ),
        );
    }
    body = body.child(
        col()
            .key("messages-scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec { stick_bottom: true })
            .scroll_edge_fade(12.0)
            .child(if empty {
                empty_hint("No messages yet", theme)
            } else if no_matches {
                empty_hint("No messages match", theme)
            } else {
                let row_theme = theme.clone();
                col()
                    .key("messages")
                    .w_full()
                    .pb(14.0)
                    .gap(10.0)
                    .growth(GrowthSpec::default())
                    .virtual_rows(
                        rows.len(),
                        72.0,
                        move |_s: &Ui, i| {
                            row_keys
                                .get(i)
                                .map_or(Cow::Borrowed("row"), |item| Cow::Owned(item.key()))
                        },
                        move |s: &Ui, i| {
                            let Some(item) = rows.get(i) else {
                                return el();
                            };
                            match item {
                                ChatItem::Date { label, .. } => {
                                    date_separator_row(label, &row_theme)
                                }
                                ChatItem::Unread => unread_divider(&row_theme),
                                ChatItem::Album(album) => {
                                    album_row(s, album, &row_theme, bubble_max)
                                }
                                ChatItem::Message(display) => {
                                    let highlighted = s
                                        .highlight
                                        .as_ref()
                                        .is_some_and(|id| id == display.message.id());
                                    let hovered = s
                                        .hovered
                                        .as_ref()
                                        .is_some_and(|id| id == display.message.id());
                                    let message_id = display.message.id().clone();
                                    let line = message_row(
                                        s,
                                        display,
                                        highlighted,
                                        &row_theme,
                                        bubble_max,
                                        hovered,
                                    );
                                    // T-29: hovering a row reveals its Reply
                                    // control; the hover state is UI-only.
                                    line.on_hover_change(
                                        move |s: &mut Ui, entered: bool, _tx| {
                                            if entered {
                                                s.hovered = Some(message_id.clone());
                                            } else if s
                                                .hovered
                                                .as_ref()
                                                .is_some_and(|id| *id == message_id)
                                            {
                                                s.hovered = None;
                                            }
                                        },
                                    )
                                }
                            }
                        },
                    )
                    // The first visible row is the oldest: reaching it asks
                    // `poll` to page SQLite, off the render path.
                    .on_visible_rows(move |s: &mut Ui, range| {
                        let Some(selected) = s.selected.clone() else {
                            return false;
                        };
                        if range.start == 0 && !s.history_older_in_flight.contains(&selected) {
                            s.history_wanted = Some(selected.clone());
                            return true;
                        }
                        if range.end >= message_count
                            && !s.history_newer_in_flight.contains(&selected)
                            && s.app
                                .room(selected.0, &selected.1)
                                .is_some_and(|state| state.window_state() == WindowState::Shifted)
                        {
                            s.history_next_wanted = Some(selected);
                            return true;
                        }
                        false
                    })
            }),
    );
    if pending_new > 0 {
        body = body.child(
            row()
                .key("new-messages-pill")
                .role("button")
                .label(format!("Jump to latest, {pending_new} new messages"))
                .w_full()
                .py(6.0)
                .center()
                .on_press_tx(move |s: &mut Ui, tx| {
                    jump_to_latest(s);
                    tx.scroll_to_bottom("messages-scroll");
                })
                .child(chat_fx::jump_to_latest(pending_new, &theme.kit)),
        );
    }
    body = body.child(composer_stack(s, theme));
    body = body.child(next_unread_row_el(s, theme));

    let mut chat = col()
        .key("chat")
        .h_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0);
    if s.chat_search_open {
        chat = chat
            .child(
                row()
                    .key("chat-search-bar")
                    .w_full()
                    .px(16.0)
                    .py(8.0)
                    .gap(8.0)
                    .center_y()
                    .fill(c.layer_01)
                    .child(
                        row()
                            .key("chat-search-shell")
                            .grow(1.0)
                            .shrink()
                            .min_w(0.0)
                            .h(32.0)
                            .px(10.0)
                            .gap(6.0)
                            .center_y()
                            .radius(theme.kit.radius.md)
                            .fill(c.bg_base)
                            .border(1.0, c.border_weak)
                            .child(Icon::Search.element(14.0, c.text_muted).a11y_hidden())
                            .child(
                                text_input(&s.chat_search, theme.kit.ty.ui)
                                    .key("chat-search")
                                    .w_full()
                                    .single_line()
                                    .label("Search this conversation")
                                    .placeholder("Find in conversation", c.text_faint)
                                    .color(c.text_base)
                                    .on_edit(|s: &mut Ui| &mut s.chat_search),
                            ),
                    )
                    .child(
                        IconButton::new(Icon::Clear.glyph())
                            .control_size(ControlSize::Small)
                            .variant(IconButtonVariant::GhostMuted)
                            .label("Close search")
                            .on_press(|s: &mut Ui| {
                                s.chat_search_open = false;
                                s.chat_search = TextEdit::new("");
                            })
                            .build(&theme.kit)
                            .key("chat-search-close"),
                    ),
            )
            .child(el().w_full().h(1.0).fill(c.border_weak));
    }
    chat.child(body)
}

fn message_row(
    s: &Ui,
    display: &DisplayMessage,
    highlighted: bool,
    theme: &AppTheme,
    max_w: f32,
    hovered: bool,
) -> El {
    let c = &theme.kit.c;
    let message = &display.message;
    let from_me = message.is_from_me();
    let sticker_only = is_sticker_message(message) && message_media_caption(message).is_none();
    let fill = if from_me {
        theme.roles.bubble_out
    } else {
        theme.roles.bubble_in
    };
    let mut bubble = if sticker_only {
        col()
            .key(format!("msg-{}", message.id()))
            .gap(4.0)
            .min_w(0.0)
            .max_w(max_w)
    } else {
        col()
            .key(format!("msg-{}", message.id()))
            .px(12.0)
            .py(8.0)
            .radius(BUBBLE_RADIUS)
            .gap(5.0)
            .min_w(0.0)
            .max_w(max_w)
            .fill(fill)
            .border(1.0, c.border_weak)
    };
    if highlighted {
        bubble = bubble.child(chat_fx::highlight_flash(1, &theme.kit));
    }
    // In groups the sender name and avatar appear only on the first bubble of
    // a run; grouping itself is the proven `group_continues` law.
    let sender = message.sender_name().unwrap_or("Unknown");
    if !from_me && display.first_in_group {
        bubble = bubble.child(
            text(sender.to_owned())
                .font(theme.kit.ty.text_xsmall_medium)
                .color(name_color(sender, theme.dark, theme.roles.bubble_in)),
        );
    }
    if let Some(media_el) = render_message_media(s, message, theme, max_w, from_me) {
        bubble = bubble.child(media_el);
        if let MessageContent::Text(body) = message.content()
            && !body.trim().is_empty()
        {
            bubble = bubble.child(message_text(body, theme, from_me));
        }
    } else {
        bubble = match message.content() {
            MessageContent::Text(body) => bubble.child(message_text(body, theme, from_me)),
            MessageContent::Unsupported => bubble.child(
                text("Unsupported message".to_owned())
                    .font(theme.kit.ty.body)
                    .color(c.text_muted)
                    .wrap_anywhere(),
            ),
            _ => bubble,
        };
    }
    // Item 9: the persisted, provider-synced reaction set (newest first).
    let reactions = message.reactions();
    if !reactions.is_empty() {
        let mut pills = row().gap(4.0).flex_wrap().pt(2.0);
        for emoji in reactions {
            pills = pills.child(
                row()
                    .px(6.0)
                    .py(1.0)
                    .radius(10.0)
                    .fill(c.layer_02)
                    .border(1.0, c.border_weak)
                    .child(text(emoji.to_owned()).font(theme.kit.ty.text_xsmall)),
            );
        }
        bubble = bubble.child(pills);
    }
    // Time on every bubble (full local date on hover); ticks for our own.
    let time_ink = if sticker_only {
        c.text_faint
    } else if from_me {
        theme.roles.accent_text.alpha(0.78)
    } else {
        c.text_faint
    };
    let mut meta = row().w_full().items_end().gap(5.0).center_y().child(
        text(clock_time(message.timestamp()))
            .font(TextStyle::new(9.5, 450.0))
            .color(time_ink)
            .help(full_date(message.timestamp())),
    );
    if from_me {
        if message.status() == MessageStatus::Failed {
            // High-contrast error badge over the blue outgoing bubble.
            meta = meta.child(
                row()
                    .gap(5.0)
                    .px(6.0)
                    .py(2.0)
                    .center_y()
                    .radius(6.0)
                    .fill(c.bg_base)
                    .border(1.0, theme.roles.danger)
                    .child(
                        text("Not sent")
                            .font(theme.kit.ty.text_xsmall_medium)
                            .color(theme.roles.danger),
                    )
                    .child(
                        text("·")
                            .font(TextStyle::new(10.0, 550.0))
                            .color(c.text_muted),
                    )
                    .child(message_retry_button(
                        message.platform(),
                        message.room_id().clone(),
                        message.id().clone(),
                        theme,
                    )),
            );
        } else {
            meta = meta.child(status_ticks(message.status(), theme, true));
        }
    }
    bubble = bubble.child(meta);

    let mut line = row().w_full().px(20.0).gap(space::S2);
    if from_me {
        line = line.child(el().grow(1.0)).child(bubble);
    } else {
        // Keep the left edge aligned: the avatar slot stays on later bubbles.
        line = line.child(if display.first_in_group {
            Avatar::new(sender)
                .platform(message.platform())
                .size(32.0)
                .dark(theme.dark)
                .build()
        } else {
            el().w(32.0)
        });
        line = line.child(bubble).child(el().grow(1.0));
    }
    let react_open = s
        .quick_react_for
        .as_ref()
        .is_some_and(|id| id == message.id());
    if hovered || react_open {
        let label = message.sender_name().unwrap_or("You").to_owned();
        let preview = content_text(message.content()).to_owned();
        let message_id = message.id().clone();
        let reply_id = message_id.clone();
        let react_id = message_id.clone();
        let copy_preview = preview.clone();
        let actions =
            chat_fx::message_action_bar_tx(&theme.kit, &theme.motion, move |s: &mut Ui, act, tx| {
                match act {
                    ActionBarAction::Reply => {
                        s.reply_to = Some(ReplyTarget {
                            message_id: reply_id.clone(),
                            label: label.clone(),
                            preview: preview.clone(),
                        });
                        tx.focus("composer", false);
                    }
                    ActionBarAction::React => {
                        // ponytail: the bar hides React and More until
                        // reaction persistence lands (item 16); the arms
                        // stay wired for that day.
                        if s.quick_react_for.as_ref() == Some(&react_id) {
                            s.quick_react_for = None;
                        } else {
                            s.quick_react_for = Some(react_id.clone());
                        }
                    }
                    ActionBarAction::Copy => {
                        tx.copy(copy_preview.clone());
                        // Item 16: the toast says only "Copied message" —
                        // a long or sensitive body must not echo over the
                        // conversation.
                        s.toasts.show(
                            ToastSpec::new(ToastKind::Info, "Copied message"),
                            s.toast_now,
                        );
                    }
                }
            });
        let mut tray = col()
            .key(format!("msg-reply-{}", message.id()))
            .gap(4.0)
            .items_end()
            .child(actions);
        if react_open {
            // Item 9: the picker's one-shot state. `current` is the set the
            // row shows while the picker is open (one pick per open: the
            // picker closes right after), so `reaction_next_present` over it
            // is the exact toggle target.
            let pick_id = message_id.clone();
            let pick_platform = message.platform();
            let pick_room = message.room_id().clone();
            let pick_sender = message.sender_id().cloned();
            let current = message.reactions().to_vec();
            tray = tray.child(chat_fx::quick_reaction_picker(
                &theme.kit,
                &theme.motion,
                move |s: &mut Ui, emoji| {
                    toggle_reaction(
                        s,
                        pick_platform,
                        &pick_room,
                        &pick_id,
                        pick_sender.as_ref(),
                        &current,
                        emoji,
                    );
                    s.quick_react_for = None;
                },
            ));
        }
        line = line.child(tray);
    }
    line.motion(motion::SNAPPY)
}

/// Item 9: one picker click. The capability gate runs first (an unsupported
/// platform reports, never silently no-ops); otherwise the pure
/// `reaction_next_present`/`apply_reaction` rules move the set through
/// `AppState::reduce`, the store persists it, and the provider is asked. A
/// provider queue failure rolls the local set back with the same rule's
/// complement (law `reaction_failure_rolls_back`).
fn toggle_reaction(
    s: &mut Ui,
    platform: Platform,
    room_id: &RoomId,
    message_id: &MessageId,
    sender: Option<&RoomId>,
    current: &[String],
    emoji: &str,
) {
    if !reaction_supported(platform, s.wa_backend) {
        s.toasts.show(
            ToastSpec::new(
                ToastKind::Info,
                format!("Reactions aren't supported on {}", platform_label(platform)),
            )
            .description(emoji.to_owned()),
            s.toast_now,
        );
        return;
    }
    let present = reaction_next_present(current, emoji);
    s.app.reduce(AppAction::ReactionChanged {
        platform,
        room_id: room_id.clone(),
        message_id: message_id.clone(),
        emoji: emoji.to_owned(),
        present,
    });
    queue_reaction(
        s,
        platform,
        room_id.clone(),
        message_id.clone(),
        emoji.to_owned(),
        present,
    );
    if let Err(error) = set_reaction_to(
        s,
        platform,
        room_id.clone(),
        message_id.clone(),
        sender.cloned(),
        emoji,
        present,
    ) {
        // Roll the local set back: the complement re-applies the pure rule
        // (law `reaction_failure_rolls_back`).
        s.app.reduce(AppAction::ReactionChanged {
            platform,
            room_id: room_id.clone(),
            message_id: message_id.clone(),
            emoji: emoji.to_owned(),
            present: !present,
        });
        queue_reaction(
            s,
            platform,
            room_id.clone(),
            message_id.clone(),
            emoji.to_owned(),
            !present,
        );
        s.toasts.show(
            ToastSpec::new(ToastKind::Info, format!("Reaction failed: {error}"))
                .description(emoji.to_owned()),
            s.toast_now,
        );
    }
}

fn album_row(s: &Ui, items: &[DisplayMessage], theme: &AppTheme, max_w: f32) -> El {
    let Some(first) = items.first() else {
        return el();
    };
    let Some(last) = items.last() else {
        return el();
    };
    let c = &theme.kit.c;
    let from_me = first.message.is_from_me();
    let fill = if from_me {
        theme.roles.bubble_out
    } else {
        theme.roles.bubble_in
    };
    let mut bubble = col()
        .key(format!("album-{}", first.message.id()))
        .px(12.0)
        .py(8.0)
        .radius(BUBBLE_RADIUS)
        .gap(5.0)
        .min_w(0.0)
        .max_w(max_w)
        .fill(fill)
        .border(1.0, c.border_weak);
    let sender = first.message.sender_name().unwrap_or("Unknown");
    if !from_me && first.first_in_group {
        bubble = bubble.child(
            text(sender.to_owned())
                .font(theme.kit.ty.text_xsmall_medium)
                .color(name_color(sender, theme.dark, theme.roles.bubble_in)),
        );
    }
    let refs: Vec<&UnifiedMessage> = items.iter().map(|d| &d.message).collect();
    bubble = bubble.child(render_album_grid(s, &refs, theme, max_w));
    for item in items {
        if let Some(caption) = message_media_caption(&item.message) {
            bubble = bubble.child(message_text(caption, theme, from_me));
        }
    }
    let time_ink = if from_me {
        theme.roles.accent_text.alpha(0.78)
    } else {
        c.text_faint
    };
    let mut meta = row().w_full().items_end().gap(5.0).center_y().child(
        text(clock_time(last.message.timestamp()))
            .font(TextStyle::new(9.5, 450.0))
            .color(time_ink)
            .help(full_date(last.message.timestamp())),
    );
    if from_me {
        meta = meta.child(status_ticks(last.message.status(), theme, true));
    }
    bubble = bubble.child(meta);

    let mut line = row().w_full().px(20.0).gap(space::S2);
    if from_me {
        line = line.child(el().grow(1.0)).child(bubble);
    } else {
        line = line.child(if first.first_in_group {
            Avatar::new(sender)
                .platform(first.message.platform())
                .size(32.0)
                .dark(theme.dark)
                .build()
        } else {
            el().w(32.0)
        });
        line = line.child(bubble).child(el().grow(1.0));
    }
    line.motion(motion::SNAPPY)
}

/// T-29: the Retry control on a failed bubble's status line: a real focusable
/// button (Tab order, hover wash, Space or Enter presses it) that re-sends
/// under the same row.
fn message_retry_button(
    platform: Platform,
    room: RoomId,
    message_id: MessageId,
    theme: &AppTheme,
) -> El {
    let c = &theme.kit.c;
    let press_room = room.clone();
    let press_id = message_id.clone();
    let key_room = room.clone();
    let key_id = message_id.clone();
    let discard_press_room = room.clone();
    let discard_press_id = message_id.clone();
    let discard_key_room = room.clone();
    let discard_key_id = message_id.clone();
    let retry_key = format!("msg-retry-{}", key_id);
    let discard_key = format!("msg-discard-{}", key_id);
    row()
        .key(retry_key)
        .role("button")
        .label("Retry")
        .focusable(true)
        .center()
        .gap(4.0)
        .px(4.0)
        .radius(radius::SM)
        .hover(c.hover)
        .on_press(move |s: &mut Ui| {
            retry_failed_send(s, platform, press_room.clone(), press_id.clone());
        })
        .child(
            // T-29 review round 3: the Enter-retry handler lives on the Retry
            // label only, so a key on the sibling Discard no longer bubbles
            // into it and re-sends.
            text("Retry")
                .font(theme.kit.ty.text_xsmall_medium)
                .color(theme.roles.danger)
                .on_key(move |s: &mut Ui, key: &KeyEvent, _tx: &mut Tx| {
                    if key.key != Key::Enter {
                        return false;
                    }
                    retry_failed_send(s, platform, key_room.clone(), key_id.clone());
                    true
                }),
        )
        .child(
            row()
                .key(discard_key)
                .role("button")
                .label("Discard")
                .focusable(true)
                .center()
                .px(4.0)
                .radius(radius::SM)
                .hover(c.hover)
                .on_press(move |s: &mut Ui| {
                    discard_failed_row(
                        s,
                        platform,
                        discard_press_room.clone(),
                        discard_press_id.clone(),
                    );
                })
                // T-29 review round 3: Discard owns its keys (Enter/Space),
                // consuming them before any ancestor handler sees them.
                .on_key(move |s: &mut Ui, key: &KeyEvent, _tx: &mut Tx| {
                    let enter = key.key == Key::Enter;
                    let space = matches!(&key.key, Key::Text(text) if text == " ");
                    if !enter && !space {
                        return false;
                    }
                    discard_failed_row(
                        s,
                        platform,
                        discard_key_room.clone(),
                        discard_key_id.clone(),
                    );
                    true
                })
                .child(Icon::Clear.element(12.0, c.text_muted).a11y_hidden()),
        )
}

pub(crate) fn empty_hint(label: &str, theme: &AppTheme) -> El {
    el().key("empty").w_full().h(80.0).center().child(
        text(label.to_owned())
            .font(theme.kit.ty.body)
            .color(theme.kit.c.text_muted),
    )
}

/// Loads one older page for a room. SQLite first; when SQLite has no more,
/// ask the provider for history at most once per room and per cursor.
pub(crate) fn load_older(s: &mut Ui, platform: Platform, room_id: RoomId) {
    let key = (platform, room_id.clone());
    let cursor = s
        .app
        .room(platform, &room_id)
        .and_then(|state| state.messages().next())
        .map(|message| (message.timestamp(), message.id().clone()));
    let newest = s
        .app
        .room(platform, &room_id)
        .and_then(|state| state.messages().last())
        .map(|message| (message.timestamp(), message.id().clone()));
    let current_len = s
        .app
        .room(platform, &room_id)
        .map_or(0, |state| state.messages().count());
    let before = cursor.as_ref().map(|(timestamp, id)| (*timestamp, id));
    let page = match s.store.as_ref() {
        Some(_) if !s.history_exhausted.contains(&key) => {
            match s
                .store
                .as_ref()
                .map(|store| store.page_before(platform, &room_id, before, HISTORY_PAGE))
            {
                Some(Ok(messages)) => Some(messages),
                Some(Err(error)) => {
                    s.store_error = Some(format!("history page failed: {error}"));
                    None
                }
                None => None,
            }
        }
        _ => None,
    };
    if let Some(messages) = page
        && !messages.is_empty()
    {
        // The newest row survives an older page only while the merged window
        // fits under the cap; an overflowing shift moves AtLatest to Shifted.
        let at_latest = current_len.saturating_add(messages.len()) <= window_capacity()
            && newest.as_ref().is_some_and(|(timestamp, id)| {
                s.store.as_ref().is_some_and(|store| {
                    store
                        .has_newer(platform, &room_id, (*timestamp, id))
                        .is_ok_and(|newer| !newer)
                })
            });
        s.history_older_in_flight.remove(&key);
        s.app.reduce(AppAction::HistoryLoaded {
            platform,
            room_id,
            messages,
            shift: HistoryShift::Older,
            at_latest,
        });
        return;
    }
    // Reached the top of SQLite: fall back to the provider, one fetch at a
    // time. An unchanged top must not request the same page twice.
    s.history_exhausted.insert(key.clone());
    let oldest = cursor.map(|(_, id)| id);
    if s.history_fetch_cursor.get(&key) == oldest.as_ref()
        || !history_fetch_allowed(s.history_older_in_flight.contains(&key))
    {
        return;
    }
    if request_provider_history(s, platform, &room_id, oldest.clone()) {
        s.history_older_in_flight.insert(key.clone());
        s.history_fetch_deadline
            .insert(key.clone(), Instant::now() + HISTORY_FETCH_TIMEOUT);
        if let Some(id) = oldest {
            s.history_fetch_cursor.insert(key, id);
        }
    }
}

/// The older guard always returns to idle on done/fail/timeout. A fetch that
/// persisted rows clears SQLite exhaustion and the old cursor.
pub(crate) fn resolve_older_fetch(
    s: &mut Ui,
    key: &(Platform, RoomId),
    outcome: FetchOutcome,
    rows: u32,
) -> bool {
    if !fetch_history_settles(false, outcome) {
        return false;
    }
    s.history_older_in_flight.remove(key);
    s.history_fetch_deadline.remove(key);
    if exhausted_after_fetch(true, rows) {
        s.history_exhausted.insert(key.clone());
    } else {
        s.history_exhausted.remove(key);
        s.history_fetch_cursor.remove(key);
    }
    true
}

/// Newer paging has its own guard so an older provider fetch cannot block it.
pub(crate) fn load_newer(s: &mut Ui, platform: Platform, room_id: RoomId) {
    let key = (platform, room_id.clone());
    s.history_newer_in_flight.insert(key.clone());
    load_newer_page(s, platform, room_id);
    s.history_newer_in_flight.remove(&key);
}

/// Loads the next newer SQLite page while shifted, trimming the oldest end.
/// When no newer row remains, the reducer returns the window to AtLatest.
fn load_newer_page(s: &mut Ui, platform: Platform, room_id: RoomId) {
    let Some(newest) = s
        .app
        .room(platform, &room_id)
        .and_then(|state| state.messages().last())
        .map(|message| (message.timestamp(), message.id().clone()))
    else {
        jump_to_latest(s);
        return;
    };
    let page = match s.store.as_ref() {
        Some(store) => store.page_after(platform, &room_id, (newest.0, &newest.1), HISTORY_PAGE),
        None => return,
    };
    match page {
        Ok(messages) => {
            let candidate = messages.last().map_or(newest, |message| {
                (message.timestamp(), message.id().clone())
            });
            let at_latest = s.store.as_ref().is_some_and(|store| {
                store
                    .has_newer(platform, &room_id, (candidate.0, &candidate.1))
                    .is_ok_and(|newer| !newer)
            });
            s.app.reduce(AppAction::HistoryLoaded {
                platform,
                room_id,
                messages,
                shift: HistoryShift::Newer,
                at_latest,
            });
        }
        Err(error) => s.store_error = Some(format!("history page failed: {error}")),
    }
}

/// Reloads the newest SQLite page and returns the window to AtLatest. The "N
/// new" pill and search jumps both use this path.
pub(crate) fn jump_to_latest(s: &mut Ui) {
    let Some((platform, room_id)) = s.selected.clone() else {
        return;
    };
    let page = s
        .store
        .as_ref()
        .map(|store| store.page_before(platform, &room_id, None, HISTORY_PAGE));
    match page {
        Some(Ok(messages)) => {
            s.history_next_wanted = None;
            s.app.reduce(AppAction::HistoryLoaded {
                platform,
                room_id,
                messages,
                shift: HistoryShift::JumpToLatest,
                at_latest: true,
            });
        }
        Some(Err(error)) => s.store_error = Some(format!("history jump failed: {error}")),
        None => {}
    }
}

/// Sends one `fetch_history` over the provider's own bounded channel.
fn request_provider_history(
    s: &mut Ui,
    platform: Platform,
    room_id: &RoomId,
    before: Option<MessageId>,
) -> bool {
    // T-33: on-demand history asks the user's phone, so throttle it: one
    // request per room per 5 s and at most 20 per rolling minute. A throttled
    // request sends nothing, so the caller never marks it in flight.
    if platform == Platform::WhatsApp {
        let now = now_ms();
        let key = (platform, room_id.clone());
        let last = s.history_fetch_requested.get(&key).copied().unwrap_or(0);
        s.history_fetch_window
            .retain(|requested| now.saturating_sub(*requested) < 60_000);
        let recent = u32::try_from(s.history_fetch_window.len()).unwrap_or(u32::MAX);
        if fetch_history_throttled(last, now, 5_000, recent, 20) {
            return false;
        }
        s.history_fetch_requested.insert(key, now);
        s.history_fetch_window.push(now);
    }
    match platform {
        Platform::Telegram => s.telegram.as_ref().is_some_and(|provider| {
            provider
                .fetch_history(room_id.clone(), before, HISTORY_PAGE)
                .is_ok()
        }),
        Platform::Slack => s.slack.as_ref().is_some_and(|provider| {
            provider
                .fetch_history(room_id.clone(), before, HISTORY_PAGE)
                .is_ok()
        }),
        Platform::WhatsApp => match s.wa_backend {
            WhatsAppBackend::Native => s.wa_native.as_ref().is_some_and(|provider| {
                provider
                    .fetch_history(room_id.clone(), before, HISTORY_PAGE)
                    .is_ok()
            }),
            WhatsAppBackend::Sidecar => s.whatsapp.as_ref().is_some_and(|provider| {
                provider
                    .fetch_history(room_id.clone(), before, HISTORY_PAGE)
                    .is_ok()
            }),
        },
        Platform::Instagram => s.instagram.as_ref().is_some_and(|provider| {
            provider
                .fetch_history(room_id.clone(), before, HISTORY_PAGE)
                .is_ok()
        }),
        Platform::Messenger => s.messenger.as_ref().is_some_and(|provider| {
            provider
                .fetch_history(room_id.clone(), before, HISTORY_PAGE)
                .is_ok()
        }),
    }
}

/// Makes a search hit present in the RAM window. Hits come from SQLite, so an
/// old hit loads the page ending at it before the caller scrolls into view.
pub(crate) fn ensure_message_loaded(
    s: &mut Ui,
    platform: Platform,
    room_id: &RoomId,
    message: &UnifiedMessage,
) {
    let present = s
        .app
        .room(platform, room_id)
        .is_some_and(|state| state.messages().any(|stored| stored.id() == message.id()));
    if present {
        return;
    }
    let at = (message.timestamp(), message.id());
    let page = s
        .store
        .as_ref()
        .map(|store| store.page_at(platform, room_id, at, HISTORY_PAGE));
    match page {
        Some(Ok(messages)) if !messages.is_empty() => {
            let at_latest = messages.last().is_some_and(|newest| {
                s.store.as_ref().is_some_and(|store| {
                    store
                        .has_newer(platform, room_id, (newest.timestamp(), newest.id()))
                        .is_ok_and(|newer| !newer)
                })
            });
            s.app.reduce(AppAction::HistoryLoaded {
                platform,
                room_id: room_id.clone(),
                messages,
                shift: HistoryShift::JumpToLatest,
                at_latest,
            });
        }
        Some(Err(error)) => s.store_error = Some(format!("history jump failed: {error}")),
        _ => {}
    }
}

/// Opens a room. Every mutation goes through the reducer; the provider hears
/// about it only over its own bounded channel.
pub(crate) fn open_room(s: &mut Ui, platform: Platform, room_id: RoomId) {
    if platform == Platform::WhatsApp {
        ensure_whatsapp(s);
        // T-49 + Item 19: explicit room opening marks the chat read on the
        // server, on whichever backend is live. Native marks the whole chat;
        // the sidecar gets the first unread id as its read marker (the Go
        // sidecar's per-message MarkRead). Never on preview/theme/Settings.
        match s.wa_backend {
            WhatsAppBackend::Native => {
                if let Some(provider) = s.wa_native.as_ref() {
                    let _ = provider.mark_read(room_id.clone());
                }
            }
            WhatsAppBackend::Sidecar => {
                if let Some(provider) = s.whatsapp.as_ref() {
                    let marker = first_unread_message_for_read(s, platform, &room_id);
                    if let Some(message_id) = marker {
                        let _ = provider.mark_read(room_id.clone(), message_id);
                    }
                }
            }
        }
    }
    if platform == Platform::Instagram {
        ensure_instagram(s);
    }
    if platform == Platform::Messenger {
        ensure_messenger(s);
    }
    capture_fold_anchor(s, platform, &room_id);
    s.fold_view = fold_expand(s.fold_view, FoldSignal::Open);
    s.active = platform;
    s.selected = Some((platform, room_id.clone()));
    // T-29: the composer belongs to the room being opened: its draft is
    // restored (law `draft_survives_switch`), and the reply, attachment,
    // notice, emoji panel and typing state are per-room too.
    s.composer.text = s
        .drafts
        .get(platform, &room_id)
        .unwrap_or_default()
        .to_owned();
    // Item 19: restore the saved caret (clamped), else end-of-draft, so a
    // resumed draft continues where the user left it. Never byte 0.
    let saved_caret = s.drafts.caret(platform, &room_id);
    let caret = draft_restore_caret(
        saved_caret.is_some(),
        saved_caret.unwrap_or(0),
        s.composer.text.len(),
    );
    s.composer.set_caret(caret);
    s.reply_to = None;
    s.attachment = None;
    s.composer_notice = None;
    s.emoji_open = false;
    s.typing = None;
    s.typing_last = None;
    s.hovered = None;
    // Capture the first unread id before RoomOpened resets the badge. The
    // fold guard proves the clear touches only this room's key.
    let opened_key = FoldRoomKey::new(platform, room_id.clone());
    let unread_before = s.app.unread_count(platform, &room_id);
    let unread = fold_open_clears_only(Some(&opened_key), &opened_key, unread_before);
    s.first_unread = if unread > 0 {
        s.app
            .room(platform, &room_id)
            .and_then(|state| first_unread_message(state, unread))
    } else {
        None
    };
    s.chat_search = TextEdit::new("");
    s.chat_search_open = false;
    s.media_ui.reset_room_players();
    crate::media::clear_lightbox(s);
    s.app.reduce(AppAction::RoomOpened {
        platform,
        room_id: room_id.clone(),
    });
    crate::media::decode_inline_thumbnails(s);
    if platform == Platform::Telegram {
        if let Some(telegram) = s.telegram.as_ref() {
            // Read receipt plus the first page of older history: the events it
            // emits flow back through poll and land in SQLite.
            let _ = telegram.mark_read(room_id.clone());
            let _ = telegram.fetch_history(room_id, None, 50);
        }
        return;
    }
    if platform == Platform::Slack
        && let Some(slack) = s.slack.as_ref()
    {
        // Same path as Telegram: history events flow back through poll and the
        // store upsert, so Slack pages land in SQLite like every provider.
        let _ = slack.mark_read(room_id.clone());
        let _ = slack.fetch_history(room_id, None, 50);
    }
}

/// Item 17: capture the list context before expanding. Kept while expanded;
/// a later explicit open from another row re-captures from that row.
pub(crate) fn capture_fold_anchor(s: &mut Ui, platform: Platform, room_id: &RoomId) {
    if s.fold_view == FoldView::Expanded {
        return;
    }
    s.fold_anchor = Some(FoldReturnAnchor {
        filter: s.filter,
        query: s.search_query.clone(),
        room_key: Some(FoldRoomKey::new(platform, room_id.clone())),
        room_cursor: s.room_cursor,
        scroll_offset_rows: s.room_cursor,
    });
}

/// Item 17: Back/Escape fold. Restores filter/query/cursor from the anchor,
/// focuses the nearest surviving row, never opens a room or clears unread.
pub fn fold_back(s: &mut Ui) -> bool {
    let anchor = match s.fold_anchor.clone() {
        Some(anchor) => anchor,
        None => {
            s.fold_view = FoldView::List;
            return true;
        }
    };
    let (view, kept) = fold_collapse(s.fold_view, anchor.clone());
    s.fold_view = view;
    s.fold_anchor = Some(kept);
    s.filter = anchor.filter;
    if !anchor.query.is_empty() {
        s.search_query.clone_from(&anchor.query);
        s.search.text = anchor.query.clone();
    } else if s.search_query == anchor.query {
        // ponytail: no scroll-offset API queried here; cursor row restore is the ceiling.
    }
    let entries = crate::room_list::inbox_entries(s);
    let anchor_index = anchor.room_key.as_ref().and_then(|key| {
        entries.iter().position(|entry| {
            fold_room_key_eq(
                key,
                &FoldRoomKey::new(entry.room.platform, entry.room.id.clone()),
            )
        })
    });
    let Some(index) = chat_core::fold_restore_target(anchor_index, entries.len()) else {
        return true;
    };
    s.room_cursor = index;
    if let Some(entry) = entries.get(index) {
        let (platform, room_id) = (entry.room.platform, entry.room.id.clone());
        s.active = platform;
        s.selected = Some((platform, room_id));
    } else {
        s.selected = None;
    }
    true
}

/// Item 17: explicit Next-Unread. Bound key from render is rechecked against
/// the live row; stale/mismatched/ineligible stays put, substitutes nothing.
pub(crate) fn activate_next_unread(s: &mut Ui) -> bool {
    if !s.search_query.is_empty() {
        return false;
    }
    let Some(bound) = crate::room_list::next_unread_row(s) else {
        return false;
    };
    let Some(entry) = crate::room_list::inbox_entries(s)
        .into_iter()
        .find(|entry| {
            fold_room_key_eq(
                &bound,
                &FoldRoomKey::new(entry.room.platform, entry.room.id.clone()),
            )
        })
    else {
        return false;
    };
    let live = crate::room_list::fold_row_facts(s, &entry);
    let Some(key) = chat_core::fold_next_activation(Some(&bound), Some(&live)) else {
        return false;
    };
    open_room(s, key.platform, key.room);
    true
}

/// Item 17: row activation through the fold seam (also the smoke entry).
pub fn open_room_fold(s: &mut Ui, platform: Platform, room_id: RoomId) {
    open_room(s, platform, room_id);
}

/// Item 17: search-hit activation; bound key is the hit's owned room key.
pub fn open_search_fold(s: &mut Ui, platform: Platform, room_id: RoomId) {
    capture_fold_anchor(s, platform, &room_id);
    s.fold_view = fold_expand(s.fold_view, FoldSignal::SearchOpen);
    open_room(s, platform, room_id);
}

/// Item 19: the 68pt row beneath the composer. Named (provider + room)
/// while an eligible unread room exists; `See all chats` when none remains;
/// hidden in List and during search. Activation rechecks the bound key.
fn next_unread_row_el(s: &Ui, theme: &AppTheme) -> El {
    let c = &theme.kit.c;
    let expanded = s.fold_view == FoldView::Expanded;
    let searching = !s.search_query.is_empty();
    let bound = crate::room_list::next_unread_row(s);
    match fold_next_row_kind(expanded, searching, bound.is_some()) {
        FoldNextRow::Hidden => el().key("fold-next").a11y_hidden(),
        FoldNextRow::SeeAll => row()
            .key("fold-next-see-all")
            .w_full()
            .h(crate::design::window::FOLD_NEXT_H)
            .px(16.0)
            .gap(8.0)
            .center_y()
            .role("button")
            .label("See all chats")
            .on_press(|s: &mut Ui| {
                fold_back(s);
            })
            .child(
                text("See all chats")
                    .font(theme.kit.ty.ui_medium)
                    .color(theme.accent),
            )
            .child(el().grow(1.0))
            .child(Icon::ChevronRight.element(14.0, c.text_muted).a11y_hidden()),
        FoldNextRow::Named => {
            let Some(key) = bound else {
                return el().key("fold-next").a11y_hidden();
            };
            let room = s
                .app
                .rooms()
                .find(|room| room.platform == key.platform && room.id.as_str() == key.room.as_str());
            let (title, label) = match room {
                Some(room) => {
                    let platform_label = crate::platform_label(room.platform);
                    (
                        crate::shell::sidebar::room_title(s, room),
                        format!("{platform_label} · Next unread (Alt+N)"),
                    )
                }
                None => (String::from("Next unread"), String::from("Next unread (Alt+N)")),
            };
            let platform = key.platform;
            row()
                .key("fold-next")
                .w_full()
                .h(crate::design::window::FOLD_NEXT_H)
                .px(16.0)
                .gap(8.0)
                .center_y()
                .role("button")
                .label(format!("Next unread (Alt+N): {title}"))
                .on_press(move |s: &mut Ui| {
                    activate_next_unread(s);
                    let _ = platform;
                })
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            text(title)
                                .font(theme.kit.ty.ui_medium)
                                .color(c.text_base)
                                .truncate(),
                        )
                        .child(
                            text(label)
                                .font(theme.kit.ty.small)
                                .color(c.text_muted)
                                .truncate(),
                        ),
                )
                .child(Icon::ChevronRight.element(14.0, c.text_muted).a11y_hidden())
        }
    }
}

/// Item 19: the sidecar MarkRead marker — the room's first unread message
/// when the badge is non-zero, else its newest message. Native WhatsApp
/// needs no marker (whole-chat read), so this only feeds the sidecar path.
fn first_unread_message_for_read(s: &Ui, platform: Platform, room_id: &RoomId) -> Option<MessageId> {
    let state = s.app.room(platform, room_id)?;
    let unread = s.app.unread_count(platform, room_id);
    if unread > 0 {
        first_unread_message(state, unread)
    } else {
        state.messages().last().map(|message| message.id().clone())
    }
}

pub(crate) fn first_room(app: &AppState, platform: Platform) -> Option<(Platform, RoomId)> {
    app.rooms()
        .find(|room| room.platform == platform)
        .map(|room| (room.platform, room.id.clone()))
}

/// The first message that was unread at open time: `unread` messages back from
/// the end of the current window.
pub(crate) fn first_unread_message(
    state: &chat_core::RoomState,
    unread: u32,
) -> Option<MessageId> {
    let messages: Vec<&UnifiedMessage> = state.messages().collect();
    let offset = messages.len().saturating_sub(unread as usize);
    messages.get(offset).map(|message| message.id().clone())
}
