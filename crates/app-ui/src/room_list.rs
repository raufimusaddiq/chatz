//! Room list, global search, inbox sorting, avatars, and timestamp formatting.

use std::borrow::Cow;
use std::time::Instant;

use chat_core::{
    AppAction, AuthState, FoldEscape, FoldRoomKey, FoldRowFacts, FoldView, Platform, Room, RoomId,
    SEARCH_PAGE_MAX, UnifiedMessage, collapse_whitespace, fold_escape_step, fold_next_unread,
    fold_unread_visible, inbox_cmp,
};
use chrono::{DateTime, Datelike, Local, TimeZone, Timelike};
use rune::{Cx, El, GrowthSpec, ScrollSpec, TextEdit, TextStyle, col, el, row, text, text_input};
use rune_kit::{ControlSize, IconButton, IconButtonVariant};

use crate::conversation::{ensure_message_loaded, open_room};
use crate::design::a11y;
use crate::design::avatar::Avatar;
use crate::design::chat_fx;
use crate::design::controls::{self, Kind, Size};
use crate::design::feedback::{EmptyPreset, empty_state};
use crate::design::icons::Icon;
use crate::design::theme;
use crate::shell::{AppTheme, platform_icon};
use crate::shell::sidebar::room_title;
use crate::{SEARCH_DEBOUNCE, Ui, content_text, now_ms, platform_label};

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
    pub(crate) unread_only: bool,
    pub(crate) due: Instant,
    pub(crate) entries: Vec<InboxEntry>,
}

/// Item 18: the unified snapshot narrowed by the `All | Unread` segment.
pub(crate) fn apply_unread_filter(entries: Vec<InboxEntry>, unread_only: bool) -> Vec<InboxEntry> {
    if !unread_only {
        return entries;
    }
    entries
        .into_iter()
        .filter(|entry| fold_unread_visible(entry.unread, entry.muted, false, true))
        .collect()
}

/// Item 18: readable rooms with visible unread, for the filter label.
pub(crate) fn unread_room_count(s: &Ui) -> usize {
    inbox_entries(s)
        .iter()
        .filter(|entry| fold_unread_visible(entry.unread, entry.muted, false, true))
        .count()
}

/// Item 18: pick the `All | Unread` segment. Unread narrows the snapshot;
/// the label counts rooms. The cursor resets to the first survivor.
pub fn select_unread_filter(s: &mut Ui, unread_only: bool) {
    s.unread_only = unread_only;
    s.room_cursor = 0;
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

/// Item 17: one entry as fold facts (owned key, raw unread, live mute/archive).
pub(crate) fn fold_row_facts(s: &Ui, entry: &InboxEntry) -> FoldRowFacts {
    let state = s.app.room(entry.room.platform, &entry.room.id);
    FoldRowFacts {
        key: FoldRoomKey::new(entry.room.platform, entry.room.id.clone()),
        unread: entry.unread,
        muted: state.is_some_and(|state| state.is_muted(now_ms())),
        archived: state.is_some_and(chat_core::RoomState::is_archived),
    }
}

/// Item 17: the bound Next-Unread key in render order. `None` during search,
/// with no eligible unread, or when only the open room is unread.
pub(crate) fn next_unread_row(s: &Ui) -> Option<FoldRoomKey> {
    if !s.search_query.is_empty() {
        return None;
    }
    let entries = inbox_entries(s);
    let facts: Vec<FoldRowFacts> = entries.iter().map(|entry| fold_row_facts(s, entry)).collect();
    let open = s
        .selected
        .as_ref()
        .filter(|_| s.fold_view == chat_core::FoldView::Expanded)
        .map(|(platform, room)| FoldRoomKey::new(*platform, room.clone()));
    fold_next_unread(&facts, open)
}

pub(crate) fn room_list(s: &Ui, cx: &Cx<Ui>, theme: &AppTheme) -> El {
    let c = &theme.kit.c;
    // T-36: during bulk sync the sorted list is a bounded-freshness cache;
    // otherwise it is computed exactly as before.
    let entries = s
        .inbox_cache
        .as_ref()
        .filter(|cache| {
            cache.filter == s.filter && cache.unread_only == s.unread_only && Instant::now() < cache.due
        })
        .map_or_else(|| inbox_entries(s), |cache| cache.entries.clone());
    let entries = apply_unread_filter(entries, s.unread_only);
    let title = s.filter.map_or("All chats", platform_label);
    let mut list = col()
        .key("rooms")
        .w_full()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .min_h(0.0)
        .fill(c.bg_base)
        .child(
            row()
                .key("rooms-title")
                .w_full()
                .px(14.0)
                .pt(12.0)
                .pb(8.0)
                .gap(8.0)
                .center_y()
                .child(
                    text(title)
                        .font(theme.kit.ty.ui_medium)
                        .color(c.text_base)
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(
                    text(format!("{} chats", entries.len()))
                        .font(theme.kit.ty.small)
                        .color(c.text_muted),
                ),
        )
        .child(filter_segment(s, theme));
    list = list.child(search_box(s, theme));
    let nav: Vec<(Platform, RoomId)> = entries
        .iter()
        .map(|entry| (entry.room.platform, entry.room.id.clone()))
        .collect();
    let total_entries = entries.len();
    let viewport_h = cx
        .layout_size("rooms-scroll")
        .map_or(500.0, |[_, height]| height);
    let body = if !s.search_query.is_empty() {
        search_results(s, theme)
    } else if entries.is_empty() {
        empty_chats(s, theme)
    } else {
        let now = now_ms();
        let keys: Vec<String> = entries
            .iter()
            .map(|entry| format!("room-{}-{}", entry.room.platform.as_str(), entry.room.id))
            .collect();
        let rows = entries;
        let row_theme = theme.clone();
        a11y::roving_list(
            col()
                .key("room-rows")
                .w_full()
                .px(8.0)
                .py(4.0)
                .gap(2.0)
                .growth(GrowthSpec::default())
                .virtual_rows(
                    rows.len(),
                    62.0,
                    move |_s: &Ui, i| {
                        keys.get(i)
                            .map_or(Cow::Borrowed("room"), |key| Cow::Owned(key.clone()))
                    },
                    move |s: &Ui, i| {
                        let Some(entry) = rows.get(i) else {
                            return el();
                        };
                        room_row(s, entry, &row_theme, now, i, total_entries)
                    },
                ),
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
            .scroll_edge_fade(12.0)
            .child(body),
    );
    list.focusable(true)
        .on_key(move |s: &mut Ui, key, _tx| room_list_key(s, key, &nav, viewport_h))
}

/// Up/Down/Home/End/PageUp/PageDown step rows via `a11y::roving_target`, Enter opens, Escape clears.
fn room_list_key(
    s: &mut Ui,
    key: &rune::KeyEvent,
    nav: &[(Platform, RoomId)],
    viewport_h: f32,
) -> bool {
    if key.key == rune::Key::Escape {
        return escape_search_step(s);
    }
    if key.key == rune::Key::Enter {
        return match s.selected.clone() {
            Some((platform, room_id)) => {
                open_room(s, platform, room_id);
                true
            }
            None => false,
        };
    }
    let current = s
        .selected
        .as_ref()
        .and_then(|(platform, id)| {
            nav.iter()
                .position(|(p, r)| p == platform && r.as_str() == id.as_str())
        })
        .or_else(|| (!nav.is_empty()).then_some(s.room_cursor.min(nav.len().saturating_sub(1))));
    if let Some(next) = a11y::roving_target(current, key, nav.len(), viewport_h, 62.0)
        && let Some((platform, room_id)) = nav.get(next)
    {
        s.room_cursor = next;
        s.active = *platform;
        s.selected = Some((*platform, room_id.clone()));
        return true;
    }
    false
}

pub fn clear_search(s: &mut Ui) -> bool {
    if s.search_query.is_empty() && s.search.text.is_empty() {
        return false;
    }
    s.search = TextEdit::new("");
    s.search_due = None;
    s.search_query.clear();
    s.search_hits.clear();
    s.search_done = true;
    s.search_error = None;
    s.search_via_titlebar = false;
    true
}

/// Item 18: the two-step Escape path. First Escape from an expanded room
/// opened by search returns to the query; the next clears it; only then does
/// Escape fold. In List, Escape clears the query, then does nothing.
/// Returns `true` when the key was consumed.
pub(crate) fn escape_search_step(s: &mut Ui) -> bool {
    let expanded = s.fold_view == FoldView::Expanded;
    let has_query = !s.search_query.is_empty() || !s.search.text.is_empty();
    match fold_escape_step(expanded, has_query) {
        FoldEscape::ReturnQuery => {
            // Search-hit room: fold back, keeping the query for the next press.
            crate::conversation::fold_back(s);
            true
        }
        FoldEscape::ClearQuery => clear_search(s),
        FoldEscape::Fold => {
            if expanded {
                crate::conversation::fold_back(s);
                true
            } else {
                false
            }
        }
        FoldEscape::None => false,
    }
}

/// Item 18: the `All | Unread` segment. The Unread label counts rooms.
fn filter_segment(s: &Ui, theme: &AppTheme) -> El {
    use rune_kit::SegmentedControl;
    let unread_rooms = unread_room_count(s);
    let labels = [
        String::from("All"),
        format!("Unread ({unread_rooms})"),
    ];
    SegmentedControl::new(&labels, Some(usize::from(s.unread_only)))
        .fit()
        .label("Filter chats")
        .on_pick(|s: &mut Ui, idx, _tx| select_unread_filter(s, idx == 1))
        .build(&theme.kit)
        .key("inbox-filter")
}

/// The debounced run re-fires without a typed change (the field's display
/// sync), and Enter re-submits the same query: an identical query that
/// already completed keeps its loaded hits, a changed or unfinished one
/// always re-runs from the first page. Mirrors `search_rerun` in
/// spec/LAWS.bend.
///
/// LAW: search_rerun_completed_keeps
/// LAW: search_rerun_unfinished_runs
/// LAW: search_rerun_changed_runs
/// LAW: search_rerun_fresh_runs
pub(crate) fn search_rerun(same: bool, done: bool) -> bool {
    !(same && done)
}

/// Runs the search box query from the first page.
pub(crate) fn run_search(s: &mut Ui) {
    let query = s.search.text.trim().to_owned();
    if !search_rerun(query == s.search_query, s.search_done) {
        return;
    }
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

/// Empty inbox for the current filter (`T-41` empty state).
fn empty_chats(s: &Ui, theme: &AppTheme) -> El {
    let preset = match s.filter {
        Some(platform) if s.app.auth_state(platform) != AuthState::Connected => {
            EmptyPreset::SignedOut
        }
        _ => EmptyPreset::NoChats,
    };
    let active_filter = s.filter;
    col().key("empty-chats").w_full().child(empty_state(
        &theme.kit,
        preset,
        move |s: &mut Ui| {
            if let Some(platform) = active_filter {
                s.active = platform;
            }
        },
    ))
}

fn search_box(s: &Ui, theme: &AppTheme) -> El {
    let c = &theme.kit.c;
    col()
        .key("search-box")
        .w_full()
        .px(12.0)
        .pb(8.0)
        .child(
            row()
                .key("search-shell")
                .w_full()
                .h(32.0)
                .px(10.0)
                .gap(6.0)
                .center_y()
                .radius(theme.kit.radius.md)
                .fill(c.layer_01)
                .border(1.0, c.border_weak)
                .child(Icon::Search.element(14.0, c.text_muted).a11y_hidden())
                .child(
                    text_input(&s.search, theme.kit.ty.ui)
                        .key("search-input")
                        .grow(1.0)
                        .min_w(0.0)
                        .single_line()
                        .label("Search chats")
                        .placeholder("Search chats", c.text_faint)
                        .color(c.text_base)
                        .on_edit(|s: &mut Ui| {
                            // Debounced: `poll` runs the query once typing pauses.
                            s.search_via_titlebar = false;
                            s.search_due = Some(Instant::now() + SEARCH_DEBOUNCE);
                            &mut s.search
                        })
                        .on_submit(|s: &mut Ui, _tx| run_search(s)),
                )
                .child(if s.search.text.is_empty() {
                    el()
                } else {
                    IconButton::new(Icon::Clear.glyph())
                        .control_size(ControlSize::Small)
                        .variant(IconButtonVariant::GhostMuted)
                        .label("Clear search")
                        .on_press(|s: &mut Ui| {
                            clear_search(s);
                        })
                        .build(&theme.kit)
                        .key("search-clear")
                }),
        )
}

fn search_results(s: &Ui, theme: &AppTheme) -> El {
    let mut list = col()
        .key("search-results")
        .w_full()
        .px(8.0)
        .py(4.0)
        .gap(2.0);
    if let Some(error) = s.search_error.as_ref() {
        list = list.child(
            text(error.clone())
                .font(theme.kit.ty.small)
                .color(theme.roles.danger)
                .wrap(),
        );
    } else if s.search_hits.is_empty() {
        return list.child(empty_state(&theme.kit, EmptyPreset::NoResults, |s: &mut Ui| {
            clear_search(s);
        }));
    }
    for hit in &s.search_hits {
        list = list.child(search_hit_row(s, hit, theme));
    }
    if !s.search_done {
        list = list.child(
            controls::button(&theme.kit, Kind::Secondary, "Load more", Size::Sm)
                .on_press(load_search_page)
                .build(&theme.kit)
                .w_full()
                .key("search-more"),
        );
    }
    list
}

fn search_hit_row(s: &Ui, hit: &UnifiedMessage, theme: &AppTheme) -> El {
    let c = &theme.kit.c;
    let room_name = s
        .app
        .rooms()
        .find(|room| room.platform == hit.platform() && room.id.as_str() == hit.room_id().as_str())
        .map_or_else(|| hit.room_id().to_string(), |room| collapse_whitespace(&room.name));
    let platform = hit.platform();
    let room_id = hit.room_id().clone();
    let message_id = hit.id().clone();
    let target = hit.clone();
    let title = format!("{} · {}", platform_label(platform), room_name);
    // The hit row is a fixed rect too: the body renders as one truncated line.
    let body = collapse_whitespace(&content_text(hit.content()));
    theme.motion.row(
        row()
            .key(format!("hit-{}", hit.id()))
            .w_full()
            .h(54.0)
            .px(10.0)
            .gap(8.0)
            .center_y()
            .radius(theme.kit.radius.md)
            .clip_rounded(theme.kit.radius.md)
            .fill(c.bg_base.alpha(0.0))
            .on_press_tx(move |s: &mut Ui, tx| {
                s.highlight = Some(message_id.clone());
                crate::conversation::open_search_fold(s, platform, room_id.clone());
                // An old hit sits outside the 200-message window: load its page
                // through the reducer before asking the view to reveal it.
                ensure_message_loaded(s, platform, &room_id, &target);
                tx.scroll_into_view(format!("msg-{}", message_id));
            })
            .child(
                platform_icon(platform)
                    .element(14.0, theme::brand(platform))
                    .a11y_hidden(),
            )
            .child(
                col()
                    .key("hit-copy")
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .gap(2.0)
                    .child(
                        text(title)
                            .font(theme.kit.ty.small)
                            .color(c.text_muted)
                            .truncate(),
                    )
                    .child(
                        text(body)
                            .font(theme.kit.ty.ui)
                            .color(c.text_base)
                            .truncate(),
                    ),
            ),
    )
}

fn room_row(
    s: &Ui,
    entry: &InboxEntry,
    theme: &AppTheme,
    now: i64,
    index: usize,
    total: usize,
) -> El {
    let c = &theme.kit.c;
    let room = &entry.room;
    let picked = s.selected.as_ref().is_some_and(|(platform, id)| {
        *platform == room.platform && id.as_str() == room.id.as_str()
    });
    let platform = room.platform;
    let room_id = room.id.clone();
    let title = room_title(s, room);
    let name_weight = if entry.unread > 0 { 620.0 } else { 520.0 };
    let preview_color = if entry.unread > 0 {
        c.text_base
    } else {
        c.text_muted
    };
    let (prev_unread, pop_gen) = s
        .unread_pop
        .get(&(platform, room.id.clone()))
        .copied()
        .unwrap_or((entry.unread, 0));
    let avatar_el = Avatar::new(&room.name)
        .platform(platform)
        .size(36.0)
        .dark(theme.dark)
        .build();
    let a11y_text = a11y::row_label(&title, platform_label(platform), entry.unread, Some(&entry.preview));

    let base = row()
        .key(format!("room-{}-{}", platform.as_str(), room.id))
        .w_full()
        .h(60.0)
        .px(8.0)
        .gap(10.0)
        .center_y()
        .radius(theme.kit.radius.md)
        // The row is a fixed rect: clip everything it draws (preview text
        // included) to its own bounds, so no message can bleed into the
        // neighbouring rows.
        .clip_rounded(theme.kit.radius.md)
        .fill(if picked { c.pressed } else { c.bg_base.alpha(0.0) })
        .on_press(move |s: &mut Ui| {
            s.room_cursor = index;
            open_room(s, platform, room_id.clone());
        })
        .child(avatar_el)
        .child(
            col()
                .key("room-copy")
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .center_y()
                        .child(
                            text(title)
                                .font(TextStyle::new(13.0, name_weight))
                                .color(c.text_base)
                                .truncate()
                                .grow(1.0),
                        )
                        .child(platform_badge(platform, theme)),
                )
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .center_y()
                        .child(
                            text(entry.preview.clone())
                                .key(format!("room-preview-{}-{}", platform.as_str(), room.id))
                                .font(theme.kit.ty.small)
                                .color(preview_color)
                                .truncate()
                                .grow(1.0),
                        )
                        .child(if entry.muted {
                            Icon::Mute.element(11.0, c.text_faint).a11y_hidden()
                        } else {
                            el()
                        }),
                ),
        )
        .child(
            col()
                .key(format!("room-meta-{}-{}", platform.as_str(), room.id))
                .items_end()
                .gap(4.0)
                .child(
                    text(relative_time(entry.last_ts, now))
                        .font(TextStyle::new(10.5, 450.0))
                        .color(c.text_faint),
                )
                .child(if entry.unread > 0 {
                    if entry.muted || pop_gen <= 1 {
                        unread_badge(entry.unread, theme, entry.muted)
                    } else {
                        chat_fx::unread_badge(entry.unread, prev_unread, pop_gen, &theme.kit)
                    }
                } else if entry.pinned {
                    Icon::Pin.element(12.0, c.text_faint).a11y_hidden()
                } else {
                    el()
                }),
        );

    let row_el = a11y::list_row(base, a11y_text, index, total, picked);
    let animated = if picked { row_el } else { theme.motion.row(row_el) };
    if picked {
        a11y::focus_ring(animated, theme.ring)
    } else {
        animated
    }
}

/// Unread pill for initial / muted rows (`muted` uses subdued surface,
/// active unread uses `roles.badge` fill with crisp `roles.accent_text`).
fn unread_badge(unread: u32, theme: &AppTheme, muted: bool) -> El {
    if unread == 0 {
        return el();
    }
    let c = &theme.kit.c;
    row()
        .key("unread")
        .h(18.0)
        .px(7.0)
        .center()
        .radius(9.0)
        .fill(if muted { c.layer_03 } else { theme.roles.badge })
        .child(
            text(chat_core::row_badge_label(unread))
                .font(theme.kit.ty.text_xsmall_medium)
                .color(if muted {
                    c.text_muted
                } else {
                    theme.roles.accent_text
                }),
        )
}

/// Compact T-43 SVG brand badge next to room/header names.
pub(crate) fn platform_badge(platform: Platform, _theme: &AppTheme) -> El {
    platform_icon(platform)
        .element(13.0, theme::brand(platform))
        .a11y_hidden()
}

fn room_preview(message: &UnifiedMessage) -> String {
    // The row draws one preview line: every whitespace run in the message
    // collapses to a single space before the row renders it.
    let body = collapse_whitespace(&content_text(message.content()));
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

#[allow(dead_code)]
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
