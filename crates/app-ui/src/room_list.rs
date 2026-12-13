//! Room list, global search, inbox sorting, avatars, and timestamp formatting.

use std::borrow::Cow;
use std::time::Instant;

use chat_core::{
    AppAction, AuthState, Platform, Room, RoomId, SEARCH_PAGE_MAX, UnifiedMessage,
    compact_badge_label, inbox_cmp, row_badge_label,
};
use chrono::{DateTime, Datelike, Local, TimeZone, Timelike};
use rune::tok::{self, Theme, radius, space, type_};
use rune::{El, GrowthSpec, ScrollSpec, TextEdit, TextStyle, col, el, row, text, text_input};

use crate::conversation::{empty_hint, ensure_message_loaded, open_room};
use crate::shell::sidebar::room_title;
use crate::{ALL_PLATFORMS, SEARCH_DEBOUNCE, Ui, content_text, now_ms, platform_label};

/// One inbox row, already resolved to everything the row draws.
#[derive(Clone)]
pub(crate) struct InboxEntry {
    pub(crate) room: Room,
    pub(crate) last_ts: i64,
    pub(crate) preview: String,
    pub(crate) unread: u32,
    pub(crate) pinned: bool,
    pub(crate) muted: bool,
}

/// T-36: a bounded-freshness inbox snapshot. During bulk sync the room list
/// is re-sorted at most once per [`UNREAD_PUBLISH_INTERVAL`] instead of per
/// message; the view clones the cached entries and repaints as usual.
pub(crate) struct InboxCache {
    pub(crate) filter: Option<Platform>,
    pub(crate) due: Instant,
    pub(crate) entries: Vec<InboxEntry>,
}

pub(crate) fn inbox_entries(s: &Ui) -> Vec<InboxEntry> {
    let mut entries: Vec<InboxEntry> = s
        .app
        .rooms()
        .filter(|room| s.filter.is_none_or(|platform| room.platform == platform))
        .map(|room| {
            let room_state = s.app.room(room.platform, &room.id);
            let last = room_state.and_then(|state| state.messages().last());
            let (last_ts, preview) = match last {
                Some(message) => (message.timestamp(), room_preview(message)),
                None => (i64::MIN, String::from("No messages yet")),
            };
            InboxEntry {
                room: room.clone(),
                last_ts,
                preview,
                unread: room_state.map_or(0, |state| state.unread_count()),
                // T-36: a room restored as pinned sorts pinned-first too.
                pinned: s.pinned_rooms.contains(&(room.platform, room.id.clone()))
                    || room_state.is_some_and(|state| state.is_pinned()),
                muted: room_state.is_some_and(|state| state.is_muted(now_ms())),
            }
        })
        .collect();
    // LAW: inbox_pinned_first / inbox_newest_first / inbox_platform_tiebreak / inbox_id_tiebreak
    entries.sort_by(|a, b| {
        inbox_cmp(
            a.pinned,
            a.last_ts,
            a.room.platform,
            a.room.id.as_str(),
            b.pinned,
            b.last_ts,
            b.room.platform,
            b.room.id.as_str(),
        )
    });
    entries
}

pub(crate) fn room_list(s: &Ui, t: Theme) -> El {
    // T-36: during bulk sync the sorted list is a bounded-freshness cache;
    // otherwise it is computed exactly as before.
    let entries = s
        .inbox_cache
        .as_ref()
        .filter(|cache| cache.filter == s.filter && Instant::now() < cache.due)
        .map_or_else(|| inbox_entries(s), |cache| cache.entries.clone());
    let title = s.filter.map_or("All chats", platform_label);
    let mut list = col()
        .key("rooms")
        .w(304.0)
        .h_full()
        .fill(t.card.alpha(0.35))
        .child(
            col()
                .key("rooms-title")
                .w_full()
                .px(16.0)
                .py(16.0)
                .gap(2.0)
                .child(text(title).font(type_::TITLE).color(t.text))
                .child(
                    text(format!("{} chats", entries.len()))
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        );
    list = list.child(search_box(s, t));
    let nav: Vec<(Platform, RoomId)> = entries
        .iter()
        .map(|entry| (entry.room.platform, entry.room.id.clone()))
        .collect();
    let body = if !s.search_query.is_empty() {
        search_results(s, t)
    } else if entries.is_empty() {
        empty_chats(s, t)
    } else {
        let now = now_ms();
        let keys: Vec<String> = entries
            .iter()
            .map(|entry| format!("room-{}-{}", entry.room.platform.as_str(), entry.room.id))
            .collect();
        let rows = entries;
        col()
            .key("room-rows")
            .w_full()
            .px(space::S2)
            .py(space::S2)
            .gap(2.0)
            .growth(GrowthSpec::default())
            .virtual_rows(
                rows.len(),
                64.0,
                move |_s: &Ui, i| {
                    keys.get(i)
                        .map_or(Cow::Borrowed("room"), |key| Cow::Owned(key.clone()))
                },
                move |s: &Ui, i| {
                    let Some(entry) = rows.get(i) else {
                        return el();
                    };
                    room_row(s, entry, t, now)
                },
            )
    };
    list = list.child(
        col()
            .key("rooms-scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .child(body),
    );
    list.focusable(true)
        .on_key(move |s: &mut Ui, key, _tx| room_list_key(s, key, &nav))
}

/// Up/Down move the selection, Enter opens it, Escape clears the search.
fn room_list_key(s: &mut Ui, key: &rune::KeyEvent, nav: &[(Platform, RoomId)]) -> bool {
    match &key.key {
        rune::Key::Escape => clear_search(s),
        rune::Key::Down => {
            move_selection(s, nav, 1);
            true
        }
        rune::Key::Up => {
            move_selection(s, nav, -1);
            true
        }
        rune::Key::Enter => match s.selected.clone() {
            Some((platform, room_id)) => {
                open_room(s, platform, room_id);
                true
            }
            None => false,
        },
        _ => false,
    }
}

fn move_selection(s: &mut Ui, nav: &[(Platform, RoomId)], step: isize) {
    let Some(last) = nav.len().checked_sub(1) else {
        return;
    };
    let current = s.selected.as_ref().and_then(|(platform, id)| {
        nav.iter()
            .position(|(p, r)| p == platform && r.as_str() == id.as_str())
    });
    let next = match current {
        Some(index) => (index as isize + step).clamp(0, last as isize) as usize,
        None if step < 0 => last,
        None => 0,
    };
    if let Some((platform, room_id)) = nav.get(next) {
        s.active = *platform;
        s.selected = Some((*platform, room_id.clone()));
    }
}

fn clear_search(s: &mut Ui) -> bool {
    if s.search_query.is_empty() && s.search.text.is_empty() {
        return false;
    }
    s.search = TextEdit::new("");
    s.search_due = None;
    s.search_query.clear();
    s.search_hits.clear();
    s.search_done = true;
    s.search_error = None;
    true
}

/// Runs the search box query from the first page.
pub(crate) fn run_search(s: &mut Ui) {
    let query = s.search.text.trim().to_owned();
    s.search_offset = 0;
    s.search_hits.clear();
    s.search_error = None;
    s.search_query = query;
    s.search_done = s.search_query.is_empty();
    if !s.search_done {
        load_search_page(s);
    }
}

/// Appends the next FTS5 page through the bounded store API.
fn load_search_page(s: &mut Ui) {
    let Some(store) = s.store.as_ref() else {
        s.search_error = Some(String::from("Search needs the local store."));
        s.search_done = true;
        return;
    };
    let query = s.search_query.clone();
    let offset = s.search_offset;
    match store.search_page(&query, offset, SEARCH_PAGE_MAX) {
        Ok(page) => {
            s.search_offset = page.next_offset();
            s.search_done = !page.has_more();
            s.search_hits.extend(page.hits().iter().cloned());
        }
        Err(error) => {
            s.search_error = Some(format!("search failed: {error}"));
            s.search_done = true;
        }
    }
}

/// Empty inbox for the current filter. It points at the one sign-in surface in
/// the main pane instead of offering a second, differently-behaving button.
fn empty_chats(s: &Ui, t: Theme) -> El {
    let signed_out = match s.filter {
        Some(platform) => s.app.auth_state(platform) != AuthState::Connected,
        None => ALL_PLATFORMS
            .iter()
            .any(|platform| s.app.auth_state(*platform) != AuthState::Connected),
    };
    let mut card = col()
        .key("empty-chats")
        .w_full()
        .px(space::S3)
        .py(24.0)
        .gap(space::S2)
        .child(text("No chats yet").font(type_::TITLE).color(t.text));
    if signed_out {
        let pointer = match s.filter {
            Some(platform) => format!(
                "Sign in to {} from the panel in the main pane.",
                platform_label(platform)
            ),
            None => String::from(
                "Pick a platform on the left, then sign in from its panel in the main pane.",
            ),
        };
        card = card.child(
            text(pointer)
                .font(type_::LABEL)
                .color(t.text_secondary)
                .wrap(),
        );
    }
    card
}

fn search_box(s: &Ui, t: Theme) -> El {
    col()
        .key("search-box")
        .w_full()
        .px(space::S2)
        .pb(space::S2)
        .child(
            row()
                .key("search-shell")
                .w_full()
                .h(34.0)
                .px(space::S2)
                .gap(6.0)
                .center_y()
                .radius(radius::MD)
                .fill(t.bg)
                .border(1.0, t.card_border)
                .child(
                    text("🔍")
                        .font(TextStyle::new(12.0, 400.0))
                        .color(t.text_secondary),
                )
                .child(
                    text_input(&s.search, type_::BODY)
                        .key("search-input")
                        .grow(1.0)
                        .min_w(0.0)
                        .single_line()
                        .placeholder("Search chats", t.text_secondary)
                        .color(t.text)
                        .on_edit(|s: &mut Ui| {
                            // Debounced: `poll` runs the query once typing pauses.
                            s.search_due = Some(Instant::now() + SEARCH_DEBOUNCE);
                            &mut s.search
                        })
                        .on_submit(|s: &mut Ui, _tx| run_search(s)),
                )
                .child(if s.search.text.is_empty() {
                    el()
                } else {
                    row()
                        .key("search-clear")
                        .role("button")
                        .label("Clear search")
                        .size(18.0, 18.0)
                        .center()
                        .radius(9.0)
                        .hover(t.hover)
                        .on_press(|s: &mut Ui| {
                            clear_search(s);
                        })
                        .child(
                            text("✕")
                                .font(TextStyle::new(11.0, 600.0))
                                .color(t.text_secondary),
                        )
                }),
        )
}

fn search_results(s: &Ui, t: Theme) -> El {
    let mut list = col()
        .key("search-results")
        .w_full()
        .px(space::S2)
        .py(space::S2)
        .gap(2.0);
    if let Some(error) = s.search_error.as_ref() {
        list = list.child(
            text(error.clone())
                .font(type_::LABEL)
                .color(t.text_secondary)
                .wrap(),
        );
    } else if s.search_hits.is_empty() {
        return list.child(empty_hint("No matches", t));
    }
    for hit in &s.search_hits {
        list = list.child(search_hit_row(s, hit, t));
    }
    if !s.search_done {
        list = list.child(
            row()
                .key("search-more")
                .role("button")
                .label("Load more")
                .w_full()
                .h(32.0)
                .center()
                .radius(radius::MD)
                .fill(t.card)
                .hover(t.hover)
                .on_press(load_search_page)
                .child(text("Load more").font(type_::LABEL).color(t.text)),
        );
    }
    list
}

fn search_hit_row(s: &Ui, hit: &UnifiedMessage, t: Theme) -> El {
    let room_name = s
        .app
        .rooms()
        .find(|room| room.platform == hit.platform() && room.id.as_str() == hit.room_id().as_str())
        .map_or_else(|| hit.room_id().to_string(), |room| room.name.clone());
    let platform = hit.platform();
    let room_id = hit.room_id().clone();
    let message_id = hit.id().clone();
    let target = hit.clone();
    let title = format!("{} - {}", platform_label(platform), room_name);
    let body = content_text(hit.content());
    row()
        .key(format!("hit-{}", hit.id()))
        .w_full()
        .h(56.0)
        .px(space::S3)
        .gap(space::S2)
        .center_y()
        .radius(radius::MD)
        .fill(t.card.alpha(0.0))
        .hover(t.hover)
        .on_press_tx(move |s: &mut Ui, tx| {
            s.highlight = Some(message_id.clone());
            open_room(s, platform, room_id.clone());
            // An old hit sits outside the 200-message window: load its page
            // through the reducer before asking the view to reveal it.
            ensure_message_loaded(s, platform, &room_id, &target);
            tx.scroll_into_view(format!("msg-{}", message_id));
        })
        .child(
            col()
                .key("hit-copy")
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(title)
                        .font(type_::LABEL)
                        .color(t.text_secondary)
                        .truncate(),
                )
                .child(
                    text(body)
                        .font(TextStyle::new(13.0, 520.0))
                        .color(t.text)
                        .truncate(),
                ),
        )
}

fn room_row(s: &Ui, entry: &InboxEntry, t: Theme, now: i64) -> El {
    let room = &entry.room;
    let picked = s.selected.as_ref().is_some_and(|(platform, id)| {
        *platform == room.platform && id.as_str() == room.id.as_str()
    });
    let platform = room.platform;
    let room_id = room.id.clone();
    let name_weight = if entry.unread > 0 { 640.0 } else { 540.0 };
    let preview_color = if entry.unread > 0 {
        t.text
    } else {
        t.text_secondary
    };
    row()
        .key(format!("room-{}-{}", platform.as_str(), room.id))
        .w_full()
        .h(62.0)
        .px(space::S2)
        .gap(space::S2)
        .center_y()
        .radius(radius::MD)
        .fill(if picked { t.hover } else { t.card.alpha(0.0) })
        .hover(t.hover)
        .on_press(move |s: &mut Ui| open_room(s, platform, room_id.clone()))
        .child(avatar(&room.name))
        .child(
            col()
                .key("room-copy")
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(3.0)
                .child(
                    row()
                        .w_full()
                        .gap(space::S2)
                        .center_y()
                        .child(
                            text(room_title(s, room))
                                .font(TextStyle::new(13.0, name_weight))
                                .color(t.text)
                                .truncate()
                                .grow(1.0),
                        )
                        .child(platform_badge(platform)),
                )
                .child(
                    row()
                        .w_full()
                        .gap(space::S2)
                        .center_y()
                        .child(
                            text(entry.preview.clone())
                                .font(type_::LABEL)
                                .color(preview_color)
                                .truncate()
                                .grow(1.0),
                        )
                        .child(if entry.muted {
                            text("muted")
                                .font(TextStyle::new(9.0, 450.0))
                                .color(t.text_secondary)
                        } else {
                            el()
                        }),
                ),
        )
        .child(
            col()
                .key("room-meta")
                .items_end()
                .gap(3.0)
                .child(
                    text(relative_time(entry.last_ts, now))
                        .font(TextStyle::new(10.5, 450.0))
                        .color(t.text_secondary),
                )
                .child(if entry.unread > 0 {
                    unread_badge(entry.unread, t, entry.muted, false)
                } else if entry.pinned {
                    text("pinned")
                        .font(TextStyle::new(9.0, 500.0))
                        .color(t.text_secondary)
                } else {
                    el()
                }),
        )
}

/// One unread pill. `compact` picks the sidebar/All-chats format (1.2K,
/// 99K+); otherwise it is a per-row count capped at 999+. Muted rows are grey.
pub(crate) fn unread_badge(unread: u32, t: Theme, muted: bool, compact: bool) -> El {
    if unread == 0 {
        return el();
    }
    let label = if compact {
        compact_badge_label(unread)
    } else {
        row_badge_label(unread)
    };
    row()
        .key("unread")
        .h(18.0)
        .px(6.0)
        .center()
        .radius(9.0)
        .fill(if muted {
            t.control_off
        } else {
            tok::accent(0, true)
        })
        .child(
            text(label)
                .font(TextStyle::new(10.0, 600.0))
                .color(if muted {
                    t.text_secondary
                } else {
                    rune::Color::WHITE
                }),
        )
}

/// Initials on a stable colour derived from the name (no image avatar yet).
pub(crate) fn avatar(name: &str) -> El {
    row()
        .size(36.0, 36.0)
        .radius(18.0)
        .center()
        .fill(name_color(name))
        .child(
            text(initials(name))
                .font(TextStyle::new(12.5, 650.0))
                .color(rune::Color::WHITE),
        )
}

fn initials(name: &str) -> String {
    let mut out = String::new();
    for word in name.trim_start_matches('#').split_whitespace() {
        if let Some(ch) = word.chars().next() {
            out.extend(ch.to_uppercase());
            if out.chars().count() >= 2 {
                break;
            }
        }
    }
    if out.is_empty() {
        String::from("?")
    } else {
        out
    }
}

pub(crate) fn name_color(name: &str) -> rune::Color {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    tok::accent((hash % 6) as usize, true)
}

pub(crate) fn platform_short(platform: Platform) -> &'static str {
    match platform {
        Platform::Telegram => "TG",
        Platform::WhatsApp => "WA",
        Platform::Slack => "SL",
        Platform::Instagram => "IG",
        // Messenger's parent brand is Facebook; "MS" read as Microsoft.
        Platform::Messenger => "FB",
    }
}

/// Brand-ish badge colours, dark enough for white text (contrast >= 4.5:1).
pub(crate) fn platform_accent(platform: Platform) -> rune::Color {
    match platform {
        Platform::Telegram => rune::oklch(0.55, 0.13, 245.0),
        Platform::WhatsApp => rune::oklch(0.52, 0.14, 150.0),
        Platform::Slack => rune::oklch(0.50, 0.13, 320.0),
        Platform::Instagram => rune::oklch(0.55, 0.19, 5.0),
        Platform::Messenger => rune::oklch(0.53, 0.17, 275.0),
    }
}

/// A small filled platform tag next to the room name.
pub(crate) fn platform_badge(platform: Platform) -> El {
    let color = platform_accent(platform);
    row()
        .h(15.0)
        .px(4.0)
        .center()
        .radius(7.5)
        .fill(color)
        .child(
            text(platform_short(platform))
                .font(TextStyle::new(8.5, 600.0))
                .color(rune::Color::WHITE),
        )
}

fn room_preview(message: &UnifiedMessage) -> String {
    let body = content_text(message.content());
    if message.is_from_me() {
        format!("You: {body}")
    } else {
        body
    }
}

/// Local wall-clock view of a Unix millisecond timestamp. `None` for the
/// `i64::MIN` sentinel and any value outside `chrono`'s range.
fn local_dt(timestamp: i64) -> Option<DateTime<Local>> {
    Local.timestamp_millis_opt(timestamp).single()
}

/// Days since the Common Era, in the user's local time zone, so `Today` and
/// `Yesterday` flip at local midnight rather than at UTC midnight.
pub(crate) fn local_day(timestamp: i64) -> Option<i64> {
    local_dt(timestamp).map(|dt| i64::from(dt.date_naive().num_days_from_ce()))
}

pub(crate) fn clock_time(timestamp: i64) -> String {
    local_dt(timestamp).map_or_else(String::new, |dt| {
        format!("{:02}:{:02}", dt.hour(), dt.minute())
    })
}

fn weekday_label(weekday: chrono::Weekday) -> &'static str {
    match weekday {
        chrono::Weekday::Mon => "Mon",
        chrono::Weekday::Tue => "Tue",
        chrono::Weekday::Wed => "Wed",
        chrono::Weekday::Thu => "Thu",
        chrono::Weekday::Fri => "Fri",
        chrono::Weekday::Sat => "Sat",
        chrono::Weekday::Sun => "Sun",
    }
}

fn short_date(dt: DateTime<Local>) -> String {
    format!("{:02}.{:02}.{}", dt.day(), dt.month(), dt.year())
}

/// HH:mm today, weekday within the last week, date older. Local time.
fn relative_time(timestamp: i64, now: i64) -> String {
    let Some(dt) = local_dt(timestamp) else {
        return String::new();
    };
    let Some(today) = local_day(now) else {
        return short_date(dt);
    };
    let Some(day) = local_day(timestamp) else {
        return short_date(dt);
    };
    let diff = today.saturating_sub(day);
    if diff == 0 {
        format!("{:02}:{:02}", dt.hour(), dt.minute())
    } else if (1..=6).contains(&diff) {
        weekday_label(dt.weekday()).to_owned()
    } else {
        short_date(dt)
    }
}

/// Label for the date separator above the first message of a local day.
pub(crate) fn day_separator_label(timestamp: i64, now: i64) -> String {
    let Some(dt) = local_dt(timestamp) else {
        return String::new();
    };
    let diff = match (local_day(now), local_day(timestamp)) {
        (Some(today), Some(day)) => today.saturating_sub(day),
        _ => 0,
    };
    match diff {
        0 => String::from("Today"),
        1 => String::from("Yesterday"),
        2..=6 => weekday_label(dt.weekday()).to_owned(),
        _ => short_date(dt),
    }
}

/// Full local date and time for a bubble's hover tooltip.
pub(crate) fn full_date(timestamp: i64) -> String {
    local_dt(timestamp).map_or_else(String::new, |dt| {
        format!(
            "{}, {} {:02}:{:02}",
            weekday_label(dt.weekday()),
            short_date(dt),
            dt.hour(),
            dt.minute()
        )
    })
}

pub(crate) fn toggle_room_mute(s: &mut Ui, key: (Platform, RoomId)) {
    let muted = s
        .app
        .room(key.0, &key.1)
        .is_some_and(|state| state.is_muted(now_ms()));
    s.app.reduce(AppAction::RoomMuted {
        platform: key.0,
        room_id: key.1,
        muted: !muted,
    });
}
