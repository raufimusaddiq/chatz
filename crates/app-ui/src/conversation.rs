//! Conversation view: header, message list, grouping, date separators, and history paging.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use chat_core::{
    AppAction, AppState, FetchOutcome, HistoryShift, MessageContent, MessageId, MessageStatus,
    Platform, PlatformStatus, RoomId, UnifiedMessage, WhatsAppBackend, WindowState, date_separator,
    exhausted_after_fetch, fetch_history_settles, fetch_history_throttled, group_continues,
    history_fetch_allowed, window_capacity,
};
use rune::tok::{self, Theme, motion, radius, space, type_};
use rune::{
    Cx, El, GrowthSpec, Key, KeyEvent, ScrollSpec, Span, TextEdit, TextStyle, Tx, col, el, row,
    text, text_input,
};

use crate::auth::{
    ensure_instagram, ensure_messenger, ensure_whatsapp, relink_button, retry_button,
    sign_out_slack, meta_auth_area, slack_auth_area, telegram_auth_area, whatsapp_auth_area,
};
use crate::composer::{ReplyTarget, composer_stack, discard_failed_row, retry_failed_send};
use crate::room_list::{
    avatar, clock_time, day_separator_label, full_date, local_day, name_color, platform_badge,
    toggle_room_mute,
};
use crate::shell::sidebar::{displayed_platform_status, room_title};
use crate::{HISTORY_PAGE, Ui, content_text, now_ms, platform_label, status_color, status_text};

/// Backstop for a provider fetch that never reports done.
const HISTORY_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
enum ChatItem {
    Date { key: String, label: String },
    Unread,
    Message(DisplayMessage),
}

impl ChatItem {
    fn key(&self) -> String {
        match self {
            Self::Date { key, .. } => key.clone(),
            Self::Unread => String::from("new-messages"),
            Self::Message(display) => format!("row-{}", display.message.id()),
        }
    }
}

#[derive(Clone)]
struct DisplayMessage {
    message: UnifiedMessage,
    first_in_group: bool,
}

fn date_separator_row(label: &str, t: Theme) -> El {
    row().w_full().h(24.0).center().child(
        row()
            .h(22.0)
            .px(10.0)
            .center()
            .radius(radius::MD)
            .fill(t.card.alpha(0.7))
            .child(
                text(label.to_owned())
                    .font(TextStyle::new(10.5, 550.0))
                    .color(t.text_secondary),
            ),
    )
}

fn unread_divider(_t: Theme) -> El {
    let accent = tok::accent(0, true);
    row()
        .key("new-messages-divider")
        .w_full()
        .h(24.0)
        .gap(space::S2)
        .center_y()
        .child(el().grow(1.0).h(1.0).fill(accent))
        .child(
            text("New messages")
                .font(TextStyle::new(10.5, 550.0))
                .color(accent),
        )
        .child(el().grow(1.0).h(1.0).fill(accent))
}

fn danger_color() -> rune::Color {
    rune::oklch(0.62, 0.19, 25.0)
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

/// Typed placeholder card: an icon, a title, and an optional detail line.
fn media_card(icon: &str, title: &str, detail: &str, t: Theme) -> El {
    row()
        .gap(space::S2)
        .py(2.0)
        .center_y()
        .child(
            el().size(34.0, 34.0)
                .center()
                .radius(radius::MD)
                .fill(tok::accent(3, true).alpha(0.25))
                .child(
                    text(icon.to_owned())
                        .font(TextStyle::new(15.0, 500.0))
                        .color(t.text),
                ),
        )
        .child(
            col()
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(
                    text(title.to_owned())
                        .font(TextStyle::new(12.0, 560.0))
                        .color(t.text)
                        .truncate(),
                )
                .child(
                    text(detail.to_owned())
                        .font(TextStyle::new(10.0, 450.0))
                        .color(t.text_secondary)
                        .truncate(),
                ),
        )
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

fn link_color(from_me: bool) -> rune::Color {
    // Lighter on the blue-tinted own bubble, brand blue on the neutral card.
    if from_me {
        rune::oklch(0.76, 0.13, 256.0)
    } else {
        tok::accent(0, true)
    }
}

fn message_text(body: &str, t: Theme, from_me: bool) -> El {
    let mut field = text(body.to_owned())
        .font(type_::BODY)
        .color(t.text)
        .wrap_anywhere()
        .selectable(true)
        .shrink()
        .min_w(0.0);
    let color = link_color(from_me);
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

fn status_ticks(status: MessageStatus, t: Theme) -> El {
    let (glyph, color, help) = match status {
        MessageStatus::Failed => {
            return row().gap(3.0).center_y().child(
                text("Not sent".to_owned())
                    .font(TextStyle::new(10.0, 550.0))
                    .color(danger_color())
                    .help("Not sent"),
            );
        }
        MessageStatus::Sending => ("◷", t.text_secondary, "Sending"),
        MessageStatus::Sent => ("✓", t.text_secondary, "Sent"),
        MessageStatus::Delivered => ("✓✓", t.text_secondary, "Delivered"),
        MessageStatus::Read => ("✓✓", tok::accent(0, true), "Read"),
    };
    row()
        .gap(3.0)
        .center_y()
        .child(
            text(glyph.to_owned())
                .font(TextStyle::new(10.5, 550.0))
                .color(color)
                .help(help),
        )
}

pub(crate) fn chat_area(s: &Ui, cx: &mut Cx<Ui>, t: Theme) -> El {
    if s.active == Platform::WhatsApp
        && s.app.auth_state(Platform::WhatsApp) != chat_core::AuthState::Connected
    {
        return whatsapp_auth_area(s, t);
    }
    if s.active == Platform::Instagram
        && s.app.auth_state(Platform::Instagram) != chat_core::AuthState::Connected
    {
        return meta_auth_area(s, t, Platform::Instagram);
    }
    if s.active == Platform::Messenger
        && s.app.auth_state(Platform::Messenger) != chat_core::AuthState::Connected
    {
        return meta_auth_area(s, t, Platform::Messenger);
    }
    if s.active == Platform::Slack
        && s.app.auth_state(Platform::Slack) != chat_core::AuthState::Connected
    {
        return slack_auth_area(s, t);
    }
    if s.active == Platform::Telegram
        && s.app.auth_state(Platform::Telegram) != chat_core::AuthState::Connected
    {
        return telegram_auth_area(s, t);
    }
    let selected = s.selected.as_ref().and_then(|(platform, id)| {
        s.app
            .rooms()
            .find(|room| room.platform == *platform && room.id.as_str() == id.as_str())
    });
    let selected_status = selected.map(|room| {
        let sync = s.app.sync_state(room.platform);
        (displayed_platform_status(s, room.platform), sync)
    });
    // Group subtitle: distinct named senders plus our own presence.
    let member_count = selected
        .and_then(|room| s.app.room(room.platform, &room.id))
        .map(|state| {
            let mut names = BTreeSet::new();
            for message in state.messages() {
                if let Some(name) = message.sender_name() {
                    names.insert(name.to_owned());
                }
            }
            names.len().saturating_add(1)
        })
        .unwrap_or(0);
    let header = match selected {
        Some(room) => {
            let (status, sync) = selected_status.unwrap_or((PlatformStatus::UpToDate, None));
            // The header repeats the sidebar status when it is not Up to date;
            // an error shows its detail and a Retry control instead of hiding
            // it in the sidebar. A group also shows its size.
            let status_line = match status {
                PlatformStatus::UpToDate => platform_label(room.platform).to_owned(),
                PlatformStatus::Error => s
                    .auth_error
                    .clone()
                    .unwrap_or_else(|| String::from("Sync stopped.")),
                _ => status_text(status, sync),
            };
            let subtitle = {
                // T-29: the header shows "X is typing..." while the indicator
                // is live; the name falls back to the room name.
                let typing_line = s
                    .typing
                    .as_ref()
                    .filter(|typing| {
                        typing.platform == room.platform
                            && typing.room.as_str() == room.id.as_str()
                            && typing.until > now_ms()
                    })
                    .map(|typing| {
                        let who = typing
                            .name
                            .clone()
                            .unwrap_or_else(|| room.name.clone());
                        format!("{who} is typing...")
                    });
                match typing_line {
                    Some(line) => line,
                    None if member_count > 2 => format!("{member_count} members · {status_line}"),
                    None => status_line,
                }
            };
            let subtitle_color = if status == PlatformStatus::UpToDate {
                t.text_secondary
            } else {
                status_color(status, t)
            };
            let trailing = match status {
                PlatformStatus::Error => retry_button(room.platform, t),
                PlatformStatus::HistoryMissing => relink_button(t),
                _ if room.platform == Platform::Slack => row()
                    .key("slack-sign-out")
                    .role("button")
                    .label("Sign out")
                    .h(30.0)
                    .px(12.0)
                    .center()
                    .radius(radius::MD)
                    .fill(t.card)
                    .hover(t.hover)
                    .on_press(sign_out_slack)
                    .child(text("Sign out").font(type_::LABEL).color(t.text_secondary)),
                _ => el(),
            };
            // Mute lives in the room header (T-27), out of the list toolbar.
            let mute_key = (room.platform, room.id.clone());
            let muted = s
                .app
                .room(room.platform, &room.id)
                .is_some_and(|state| state.is_muted(now_ms()));
            let mute = row()
                .key("mute-room")
                .role("button")
                .label(if muted { "Unmute" } else { "Mute" })
                .h(30.0)
                .px(10.0)
                .center()
                .radius(radius::MD)
                .fill(t.card)
                .hover(t.hover)
                .on_press(move |s: &mut Ui| toggle_room_mute(s, mute_key.clone()))
                .child(
                    text(if muted { "Unmute" } else { "Mute" })
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                );
            let search = row()
                .key("chat-search-toggle")
                .role("button")
                .label("Search in conversation")
                .h(30.0)
                .px(10.0)
                .center()
                .radius(radius::MD)
                .fill(t.card)
                .hover(t.hover)
                .on_press(|s: &mut Ui| {
                    s.chat_search_open = !s.chat_search_open;
                })
                .child(text("Search").font(type_::LABEL).color(t.text_secondary));
            row()
                .key("chat-header")
                .w_full()
                .h(58.0)
                .px(16.0)
                .gap(space::S2)
                .center_y()
                .fill(t.card.alpha(0.4))
                .child(avatar(&room.name))
                .child(
                    col()
                        .key("chat-title")
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            row()
                                .gap(space::S2)
                                .center_y()
                                .shrink()
                                .min_w(0.0)
                                .child(
                                    text(room_title(s, room))
                                        .font(type_::TITLE)
                                        .color(t.text)
                                        .truncate()
                                        .shrink()
                                        .min_w(0.0),
                                )
                                .child(platform_badge(room.platform)),
                        )
                        .child(
                            text(subtitle)
                                .font(type_::LABEL)
                                .color(subtitle_color)
                                .truncate(),
                        ),
                )
                .child(search)
                .child(trailing)
                .child(mute)
        }
        None => row()
            .key("chat-header")
            .w_full()
            .h(58.0)
            .px(16.0)
            .center_y()
            .child(text("Select a room").font(type_::TITLE).color(t.text)),
    };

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
        items.push(ChatItem::Message(DisplayMessage {
            message: message.clone(),
            first_in_group,
        }));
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
                        .font(type_::LABEL)
                        .color(t.text_secondary),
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
            .child(if empty {
                empty_hint("No messages yet", t)
            } else if no_matches {
                empty_hint("No messages match", t)
            } else {
                col()
                    .key("messages")
                    .w_full()
                    .px(20.0)
                    .py(16.0)
                    .gap(space::S3)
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
                                ChatItem::Date { label, .. } => date_separator_row(label, t),
                                ChatItem::Unread => unread_divider(t),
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
                                    let line = message_row(display, highlighted, t, bubble_max, hovered);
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
                .h(30.0)
                .center()
                .fill(tok::accent(0, true))
                .hover(t.hover)
                .on_press_tx(move |s: &mut Ui, tx| {
                    jump_to_latest(s);
                    tx.scroll_to_bottom("messages-scroll");
                })
                .child(
                    text(format!("Jump to latest ({pending_new}) ↓"))
                        .font(type_::LABEL)
                        .color(rune::Color::WHITE),
                ),
        );
    }
    body = body.child(composer_stack(s, t));

    let mut chat = col()
        .key("chat")
        .h_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .fill(t.bg.alpha(0.25))
        .child(header)
        .child(el().w_full().h(1.0).fill(t.separator));
    if s.chat_search_open {
        chat = chat.child(
            row()
                .key("chat-search-bar")
                .w_full()
                .px(16.0)
                .py(space::S2)
                .gap(space::S2)
                .center_y()
                .child(
                    el().key("chat-search-shell")
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .h(32.0)
                        .px(space::S3)
                        .center_y()
                        .radius(radius::MD)
                        .fill(t.card)
                        .border(1.0, t.card_border)
                        .child(
                            text_input(&s.chat_search, type_::BODY)
                                .key("chat-search")
                                .w_full()
                                .single_line()
                                .label("Search this conversation")
                                .color(t.text)
                                .on_edit(|s: &mut Ui| &mut s.chat_search),
                        ),
                )
                .child(
                    row()
                        .key("chat-search-close")
                        .role("button")
                        .label("Close search")
                        .h(32.0)
                        .px(12.0)
                        .center()
                        .radius(radius::MD)
                        .fill(t.card)
                        .hover(t.hover)
                        .on_press(|s: &mut Ui| {
                            s.chat_search_open = false;
                            s.chat_search = TextEdit::new("");
                        })
                        .child(text("Close").font(type_::LABEL).color(t.text_secondary)),
                ),
        );
    }
    chat.child(body)
}

fn message_row(
    display: &DisplayMessage,
    highlighted: bool,
    t: Theme,
    max_w: f32,
    hovered: bool,
) -> El {
    let message = &display.message;
    let from_me = message.is_from_me();
    let fill = if highlighted {
        tok::accent(3, true).alpha(0.30)
    } else if from_me {
        tok::accent(0, true).alpha(0.22)
    } else {
        t.card
    };
    let mut bubble = col()
        .key(format!("msg-{}", message.id()))
        .padding(space::S3)
        .radius(radius::MD)
        .gap(2.0)
        .min_w(0.0)
        .max_w(max_w)
        .fill(fill)
        .border(
            if highlighted { 2.0 } else { 1.0 },
            if highlighted {
                tok::accent(3, true)
            } else {
                t.card_border
            },
        );
    // In groups the sender name and avatar appear only on the first bubble of
    // a run; grouping itself is the proven `group_continues` law.
    let sender = message.sender_name().unwrap_or("Unknown");
    if !from_me && display.first_in_group {
        bubble = bubble.child(
            text(sender.to_owned())
                .font(TextStyle::new(10.5, 560.0))
                .color(name_color(sender)),
        );
    }
    bubble = match message.content() {
        MessageContent::Text(body) => bubble.child(message_text(body, t, from_me)),
        MessageContent::Image { url } => {
            bubble.child(media_card("🖼", &file_name_from_url(url), "Photo", t))
        }
        MessageContent::File { name, size, .. } => {
            let detail = human_size(*size);
            bubble.child(media_card(
                "📄",
                name,
                if detail.is_empty() { "File" } else { &detail },
                t,
            ))
        }
        MessageContent::Sticker { .. } => bubble.child(media_card("🩷", "Sticker", "Sticker", t)),
        MessageContent::Voice { name, size } => {
            let detail = human_size(*size);
            bubble.child(media_card(
                "🎤",
                name,
                if detail.is_empty() {
                    "Voice message"
                } else {
                    &detail
                },
                t,
            ))
        }
        MessageContent::Unsupported => bubble.child(
            text("Unsupported message".to_owned())
                .font(type_::BODY)
                .color(t.text_secondary)
                .wrap_anywhere(),
        ),
    };
    // Time on every bubble (full local date on hover); ticks for our own.
    let mut meta = row().w_full().items_end().gap(4.0).center_y().child(
        text(clock_time(message.timestamp()))
            .font(TextStyle::new(9.5, 450.0))
            .color(t.text_secondary)
            .help(full_date(message.timestamp())),
    );
    if from_me {
        meta = meta.child(status_ticks(message.status(), t));
        // T-29 polish: Retry lives on the failed bubble's own status line
        // ("Not sent · Retry"), a real focusable button, not loose text at
        // the pane edge.
        if message.status() == MessageStatus::Failed {
            meta = meta
                .child(
                    text("·")
                        .font(TextStyle::new(10.0, 550.0))
                        .color(t.text_secondary),
                )
                .child(message_retry_button(
                    message.platform(),
                    message.room_id().clone(),
                    message.id().clone(),
                    t,
                ));
        }
    }
    bubble = bubble.child(meta);

    let mut line = row().w_full().gap(space::S2);
    if from_me {
        line = line.child(el().grow(1.0)).child(bubble);
    } else {
        // Keep the left edge aligned: the avatar slot stays on later bubbles.
        line = line.child(if display.first_in_group {
            avatar(sender)
        } else {
            el().w(36.0)
        });
        line = line.child(bubble).child(el().grow(1.0));
    }
    // T-29: hovering a row reveals Reply. The Failed row's Retry lives on
    // its status line inside the bubble (above), not out here.
    if hovered {
        let label = message.sender_name().unwrap_or("You").to_owned();
        let preview = content_text(message.content()).to_owned();
        let message_id = message.id().clone();
        line = line.child(
            row()
                .key(format!("msg-reply-{}", message.id()))
                .role("button")
                .label("Reply")
                .on_press(move |s: &mut Ui| {
                    s.reply_to = Some(ReplyTarget {
                        message_id: message_id.clone(),
                        label: label.clone(),
                        preview: preview.clone(),
                    });
                })
                .child(
                    text("Reply")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        );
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
    t: Theme,
) -> El {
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
        .px(4.0)
        .radius(radius::SM)
        .hover(t.hover)
        .on_press(move |s: &mut Ui| {
            retry_failed_send(s, platform, press_room.clone(), press_id.clone());
        })
        .child(
            // T-29 review round 3: the Enter-retry handler lives on the Retry
            // label only, so a key on the sibling Discard no longer bubbles
            // into it and re-sends.
            text("Retry")
                .font(type_::LABEL)
                .color(danger_color())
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
                .hover(t.hover)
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
                .child(
                    text("✕")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        )
}

fn file_name_from_url(url: &str) -> String {
    let name = url.rsplit('/').next().unwrap_or(url);
    if name.is_empty() {
        String::from("Photo")
    } else {
        name.to_owned()
    }
}

pub(crate) fn empty_hint(label: &str, t: Theme) -> El {
    el().key("empty").w_full().h(80.0).center().child(
        text(label.to_owned())
            .font(type_::BODY)
            .color(t.text_secondary),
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
        // T-49: the native worker marks the opened chat read on the server
        // (whole-chat read; the local badge is already cleared by RoomOpened).
        if s.wa_backend == WhatsAppBackend::Native
            && let Some(provider) = s.wa_native.as_ref()
        {
            let _ = provider.mark_read(room_id.clone());
        }
    }
    if platform == Platform::Instagram {
        ensure_instagram(s);
    }
    if platform == Platform::Messenger {
        ensure_messenger(s);
    }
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
    s.composer.set_caret(0);
    s.reply_to = None;
    s.attachment = None;
    s.composer_notice = None;
    s.emoji_open = false;
    s.typing = None;
    s.typing_last = None;
    s.hovered = None;
    // Capture the first unread id before RoomOpened resets the badge.
    let unread = s.app.unread_count(platform, &room_id);
    s.first_unread = if unread > 0 {
        s.app
            .room(platform, &room_id)
            .and_then(|state| first_unread_message(state, unread))
    } else {
        None
    };
    s.chat_search = TextEdit::new("");
    s.chat_search_open = false;
    s.app.reduce(AppAction::RoomOpened {
        platform,
        room_id: room_id.clone(),
    });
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
