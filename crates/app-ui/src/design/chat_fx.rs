//! T-42: chat micro-interactions — the small touches that make chat feel
//! alive: the hover action bar, the quick-reaction picker, the typing
//! indicator, the send-status tick, the unread badge pop, the jump-to-latest
//! pill, the highlight flash and the sticky date separator. Components only;
//! the conversation view wires them into real state later.
//!
//! # Research (pinned rune rev `8b877aa`)
//!
//! - Presence fades: `rune/src/el/motion.rs:192-215` — every element carries a
//!   default opacity transition; an input-caused commit animates the mount and
//!   the unmount, a poll lands at once unless the handler calls
//!   `Tx::animated`. That default fade is the action bar's entrance.
//! - Keyed replays: `rune/src/el/motion.rs:273-284` — `El::sequence` /
//!   `El::looping` run on the renderer's shared clock; "a new element key
//!   replays it" and a finite sequence holds its last pose
//!   (`rune-motion/src/looping.rs:61-70,126-129`). Reduced motion lands finite
//!   sequences at their calm pose (`looping.rs:157-173`).
//! - Wall-clock loops: `El::cycle` (`rune/src/el/visuals.rs:561-564`) over
//!   `Cycle { period, phase, stops, still, fps }` (`rune-motion/src/cycle.rs`)
//!   — reduced motion holds `still`, so the dots rest calm instead of pulsing.
//! - Slide-ins: `Transition::push(edge)` (`rune-motion/src/transition.rs:217-221`)
//!   — in from the edge, out through the opposite one, fading; the runtime
//!   splits its classes under reduced motion itself (`design::motion`'s note).
//! - Sticky headers: `El::sticky_top` + `El::stuck_shadow`
//!   (`rune/src/el/sticky.rs:46,88`), as `demo/sticky-headers.png` and
//!   `rune/examples/sticky.rs`.
//! - Scroll back: `Tx::scroll_to_bottom` (`rune/src/el/tx/scroll.rs:84`).
//! - Stretching washes: `El::pin` pins opposite edges to stretch a child over
//!   its parent's padding box (`rune/src/el/layout.rs:572-584`).
//!
//! # Decisions
//!
//! - One new law: the badge pop replays only when the count changed
//!   ([`badge_replays`]). Everything else is pure visuals: the tick order is
//!   chat-core's `transition_status` lattice, already proven (L1), so the
//!   component only maps status to glyph; the loops and sequences carry their
//!   own reduced-motion poses; control feedback goes through [`Motion`].
//! - Emoji ride the system colour emoji font (rune-text routes them to
//!   `Route::Emoji`, `rune-text/src/tests.rs:379-394`), so the picker needs no
//!   asset and no hand-drawn glyphs.
//! - The flash is an accent wash pinned over the bubble, faded out by a finite
//!   sequence; a new `generation` replays it (the key changes).
//! - Prototype: `examples/proto_chat_fx.rs`; screenshots and token values:
//!   `docs/design/chat-fx.md`.
//!
//! [`Motion`]: super::motion::Motion

use std::rc::Rc;

use chat_core::{MessageStatus, row_badge_label};
use rune::{Beat, Color, Cycle, Edge, El, Sequence, Shadow, Transition, TextStyle, Tx, row, text};
use rune_kit::Kit;

use super::icons::Icon;
use super::motion::Motion;
use super::theme::{self, Roles, spacing};

// ---------------------------------------------------------------------------
// The law
// ---------------------------------------------------------------------------

/// Whether the unread badge's pop replays: only when the count actually
/// changed. An unchanged count keeps the same element key, so the sequence
/// holds its last pose and does not replay.
///
/// LAW: unread_badge_pop_only_on_change
/// LAW: unread_badge_pop_on_change
pub fn badge_replays(prev: u32, next: u32) -> bool {
    prev != next
}

// ---------------------------------------------------------------------------
// Typing indicator
// ---------------------------------------------------------------------------

/// One pulse per 1.2 s, a third of a period apart: the classic three dots.
const DOT_PERIOD: f32 = 1.2;
/// Dim, rise, fall, hold — the stops of one dot's pulse.
const DOT_STOPS: &[(f32, f32)] = &[(0.0, 0.25), (0.4, 1.0), (0.8, 0.25), (1.0, 0.25)];

/// Three dots pulsing in sequence while the peer types. Reduced motion holds
/// every dot calm (`Cycle::still`) instead of pulsing.
pub fn typing_indicator(kit: &Kit) -> El {
    let r = Roles::of(kit);
    let mut bar = row().key("typing-indicator").center_y().gap(spacing::S1);
    for index in 0..3u8 {
        bar = bar.child(
            row()
                .size(6.0, 6.0)
                .radius(3.0)
                .fill(r.text_muted)
                .cycle(Cycle {
                    period: DOT_PERIOD,
                    phase: f32::from(index) / 3.0,
                    stops: DOT_STOPS,
                    still: 0.55,
                    fps: Cycle::DISPLAY_RATE,
                }),
        );
    }
    bar
}

// ---------------------------------------------------------------------------
// Send-status ticks
// ---------------------------------------------------------------------------

/// The read tick's ink: the accent lightened 60 % toward white so it clears
/// 3:1 on an own bubble's accent fill in both themes — the gallery measures
/// the pair (shots) and fails below 3:1.
pub fn read_ink(r: &Roles) -> Color {
    r.accent_link.mix(Color::WHITE, 0.6)
}

/// The tick a message's status draws: clock while sending, one check when
/// sent, two when delivered, two in the accent when read, an alert when
/// failed. The order is chat-core's proven lattice (`transition_status`), so
/// the glyph never regresses on its own.
pub fn status_ticks(status: MessageStatus, kit: &Kit, motion: &Motion) -> El {
    let r = Roles::of(kit);
    let (glyph, ink) = match status {
        MessageStatus::Sending => (Icon::Clock, r.text_muted),
        MessageStatus::Sent => (Icon::Check, r.text_muted),
        MessageStatus::Delivered => (Icon::DoubleCheck, r.text_muted),
        // Read only ever draws on an own bubble (the accent fill).
        MessageStatus::Read => (Icon::DoubleCheck, read_ink(&r)),
        MessageStatus::Failed => (Icon::Error, r.danger),
    };
    // Keyed by status: a change swaps the glyph through the presence fade, and
    // the ink colour lands on the control spring.
    motion.swap(
        glyph
            .element(13.0, ink)
            .key(format!("tick-{}", status.as_str()))
            .transition(Transition::opacity()),
    )
}

// ---------------------------------------------------------------------------
// Unread badge
// ---------------------------------------------------------------------------

/// The pop: a small dim start, a overshoot past full size, then rest. A finite
/// sequence holds its last pose, and reduced motion lands it there at once.
const POP: [Beat; 3] = [
    Beat::new(0.0).scale(0.6).opacity(0.35),
    Beat::new(0.14).scale(1.12).opacity(1.0),
    Beat::new(0.28).scale(1.0).opacity(1.0),
];

/// The unread badge. `prev` is the count it last drew and `held` the
/// generation of the pop currently on screen: [`badge_replays`] decides
/// whether the generation bumps (a new key, the pop replays) or the held pop
/// stays (same key, no replay). Zero draws nothing.
pub fn unread_badge(count: u32, prev: u32, held: u32, kit: &Kit) -> El {
    if count == 0 {
        return row().key("unread-badge-none");
    }
    let r = Roles::of(kit);
    let generation = if badge_replays(prev, count) { held + 1 } else { held };
    row()
        .key(format!("unread-badge-{generation}"))
        .h(18.0)
        .px(7.0)
        .center()
        .radius(9.0)
        .fill(r.badge)
        .child(text(row_badge_label(count)).font(kit.ty.text_xsmall_medium).color(r.accent_text))
        .sequence(Sequence::new(&POP))
}

// ---------------------------------------------------------------------------
// Jump-to-latest pill
// ---------------------------------------------------------------------------

/// The "jump to latest (N)" pill: slides in from the bottom edge and out
/// through the top, fading (`Transition::push`). Pressing it is the caller's
/// `Tx::scroll_to_bottom`.
pub fn jump_to_latest(count: u32, kit: &Kit) -> El {
    let r = Roles::of(kit);
    row()
        .key("jump-to-latest")
        .h(30.0)
        .px(spacing::S3)
        .center()
        .gap(spacing::S1)
        .radius(15.0)
        .fill(r.accent_fill)
        .shadow(2.0, 8.0, Color::BLACK.alpha(0.35))
        .transition(Transition::push(Edge::Bottom))
        .child(Icon::ChevronDown.element(14.0, r.accent_text))
        .child(
            text(format!("Jump to latest ({count})"))
                .font(kit.ty.text_xsmall_medium)
                .color(r.accent_text),
        )
}

// ---------------------------------------------------------------------------
// Highlight flash
// ---------------------------------------------------------------------------

/// The wash fades out over 1.2 s and holds transparent.
const FLASH: [Beat; 2] = [Beat::new(0.0).opacity(1.0), Beat::new(1.2).opacity(0.0)];

/// The highlight behind a jumped-to message: an accent wash stretched over its
/// bubble (`El::pin`) that fades out. `generation` replays it — a new key
/// restarts the sequence.
pub fn highlight_flash(generation: u32, kit: &Kit) -> El {
    let r = Roles::of(kit);
    row()
        .key(format!("highlight-flash-{generation}"))
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .radius(theme::BUBBLE_RADIUS)
        .fill(r.accent.alpha(0.8))
        .sequence(Sequence::new(&FLASH))
}

// ---------------------------------------------------------------------------
// Sticky date separator
// ---------------------------------------------------------------------------

/// The date separator between message groups: holds to the top of the scroll
/// viewport while its group scrolls under it, with a hairline shadow once
/// stuck (`El::sticky_top` / `El::stuck_shadow`). It fills with the card
/// surface so it never reads as a strip over the chat.
pub fn date_separator(label: &str, kit: &Kit) -> El {
    let r = Roles::of(kit);
    let hairline = || row().grow(1.0).h(1.0).fill(r.border);
    row()
        .key(format!("date-separator-{label}"))
        .w_full()
        .center_y()
        .gap(spacing::S2)
        .py(spacing::S2)
        .fill(kit.c.layer_01)
        .sticky_top(0.0)
        .stuck_shadow(Shadow {
            y: 1.0,
            blur: 8.0,
            color: Color::BLACK.alpha(0.25),
            ..Default::default()
        })
        .child(hairline())
        .child(text(label).font(kit.ty.text_xsmall).color(kit.c.text_muted))
        .child(hairline())
}

// ---------------------------------------------------------------------------
// Hover action bar and quick reactions
// ---------------------------------------------------------------------------

/// What a pressed action-bar button means. The conversation view maps these
/// to reply, the picker, the clipboard and a menu later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionBarAction {
    Reply,
    React,
    Copy,
    More,
}

/// The action bar over a hovered message: reply and copy. It is mounted by
/// the caller while the row is hovered, so its entrance is the presence
/// fade; each button's hover and press run on [`Motion::control`].
///
/// React and more stay in [`ActionBarAction`] but leave the bar until
/// reaction persistence and sync land (item 16): the picker, the chips and
/// the duplicate More are local-only for now. Reply and Copy keep their
/// pointer and keyboard access.
pub fn message_action_bar<S: 'static>(
    kit: &Kit,
    motion: &Motion,
    on_action: impl Fn(&mut S, ActionBarAction) + 'static,
) -> El {
    message_action_bar_tx(kit, motion, move |s: &mut S, action, _tx| on_action(s, action))
}

/// `Tx`-aware variant of [`message_action_bar`] for handlers that copy to the
/// clipboard or move focus alongside updating UI state.
pub fn message_action_bar_tx<S: 'static>(
    kit: &Kit,
    motion: &Motion,
    on_action: impl Fn(&mut S, ActionBarAction, &mut Tx) + 'static,
) -> El {
    let r = Roles::of(kit);
    let on_action = Rc::new(on_action);
    let button = |glyph: Icon, label: &'static str, action: ActionBarAction| {
        let on_action = Rc::clone(&on_action);
        motion.control(
            row()
                .key(format!("action-{label}"))
                .size(28.0, 28.0)
                .center()
                .radius(7.0)
                .child(glyph.element(15.0, r.text_secondary))
                .on_press_tx(move |s: &mut S, tx| on_action(s, action, tx)),
            r.surface3,
            r.border,
        )
    };
    row()
        .key("message-action-bar")
        .gap(spacing::S1)
        .items_end()
        .child(button(Icon::Reply, "reply", ActionBarAction::Reply))
        .child(button(Icon::Copy, "copy", ActionBarAction::Copy))
}

/// The six quick reactions the picker offers.
pub const QUICK_REACTIONS: [&str; 6] = ["👍", "❤️", "😂", "🎉", "😮", "🙏"];

/// The quick-reaction picker: six emoji on a floating card. It scales up from
/// 0.96 and fades on [`Motion::overlay`]; picking one is the caller's.
pub fn quick_reaction_picker<S: 'static>(
    kit: &Kit,
    motion: &Motion,
    on_pick: impl Fn(&mut S, &'static str) + 'static,
) -> El {
    let r = Roles::of(kit);
    let on_pick = Rc::new(on_pick);
    let mut picker = row()
        .key("quick-reactions")
        .gap(spacing::S1)
        .padding(spacing::S1)
        .radius(kit.radius.lg)
        .fill(r.surface3)
        .border(1.0, r.border)
        .shadow(2.0, 10.0, Color::BLACK.alpha(0.3))
        .items_end();
    for emoji in QUICK_REACTIONS {
        let on_pick = Rc::clone(&on_pick);
        picker = picker.child(motion.control(
            row()
                .key(format!("reaction-{emoji}"))
                .size(30.0, 30.0)
                .center()
                .radius(8.0)
                .child(text(emoji).font(TextStyle::new(16.0, 400.0)))
                .on_press(move |s: &mut S| on_pick(s, emoji)),
            r.surface2,
            r.border,
        ));
    }
    motion.overlay(picker)
}