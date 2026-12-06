//! Notification gate. A native toast is shown for an incoming message only
//! when it is not ours, not in the room the user is looking at, notifications
//! are not muted, and the message is live (not backfill).
//!
//! One-to-one with `should_notify` / `is_live_message` / the burst helpers in
//! `spec/LAWS.bend`; the UI calls these and never owns the rules itself.

/// Individual toasts allowed in one poll before the rest collapse.
pub const INDIVIDUAL_TOASTS: usize = 3;

/// Total toasts a poll may show: the individual budget plus one summary.
pub const TOAST_BUDGET: usize = INDIVIDUAL_TOASTS + 1;

/// Whether an arriving message may raise a native notification.
///
/// LAW: notify_self_never
/// LAW: notify_active_room_never
/// LAW: notify_muted_never
/// LAW: notify_backfill_never
/// LAW: notify_live_other_room_when_unmuted
pub fn should_notify(
    is_from_me: bool,
    is_active_room: bool,
    is_muted: bool,
    is_live: bool,
) -> bool {
    !is_from_me && !is_active_room && !is_muted && is_live
}

/// The full gate: the message must also be a first delivery. A redelivered or
/// upserted `(platform, room, id)` is never a new arrival, so it cannot toast
/// twice even if every other condition holds.
///
/// LAW: notify_once_per_message
/// LAW: notify_new_live_toasts
pub fn notify_decision(
    is_from_me: bool,
    is_active_room: bool,
    is_muted: bool,
    is_live: bool,
    is_new: bool,
) -> bool {
    is_new && should_notify(is_from_me, is_active_room, is_muted, is_live)
}

/// Longest preview body a toast may carry, ellipsis included.
pub const TOAST_PREVIEW_CHARS: usize = 120;

/// A toast body preview: markup characters `<`, `>`, `&` are stripped so a
/// notification server cannot interpret them, and the text is capped at
/// [`TOAST_PREVIEW_CHARS`] Unicode scalar values, ending in an ellipsis when
/// it was cut. Char iteration guarantees the cut is never inside a UTF-8 code
/// point.
pub fn toast_preview(body: &str) -> String {
    let limit = TOAST_PREVIEW_CHARS - 1;
    let mut out = String::new();
    let mut truncated = false;
    for (kept, c) in body
        .chars()
        .filter(|c| !matches!(c, '<' | '>' | '&'))
        .enumerate()
    {
        if kept == limit {
            truncated = true;
            break;
        }
        out.push(c);
    }
    if truncated {
        out.push('…');
    }
    out
}

/// Live means at or after the platform's connect / app-start watermark and not
/// a known history/backfill event. Replaying old messages must never toast.
///
/// LAW: live_history_never
/// LAW: sync_history_never_toasts
/// LAW: live_before_watermark_never
/// LAW: live_at_watermark_ok
/// LAW: live_after_watermark_ok
pub fn is_live_message(timestamp: i64, watermark: i64, is_history: bool) -> bool {
    !is_history && timestamp >= watermark
}

/// The first [`INDIVIDUAL_TOASTS`] eligible messages in a poll get a toast of
/// their own; later ones collapse into one summary.
///
/// LAW: burst_first_individual
/// LAW: burst_cap_collapses
pub fn burst_individual(index: usize) -> bool {
    index < INDIVIDUAL_TOASTS
}

/// A poll with more eligible messages than [`INDIVIDUAL_TOASTS`] shows one
/// "N new messages" summary instead of a toast per message.
///
/// LAW: burst_no_summary_at_cap
/// LAW: burst_summary_over_cap
pub fn burst_summary(eligible: usize) -> bool {
    eligible > INDIVIDUAL_TOASTS
}
