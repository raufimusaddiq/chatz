//! Notification gate. A native toast is shown for an incoming message only
//! when it is not ours, not in the room the user is looking at, and
//! notifications are not muted.
//!
//! One-to-one with `should_notify` in `spec/LAWS.bend`; the UI calls this
//! before showing a toast and never owns the rule itself.

/// Whether an arriving message may raise a native notification.
///
/// LAW: notify_self_never
/// LAW: notify_active_room_never
/// LAW: notify_muted_never
/// LAW: notify_other_room_when_unmuted
pub fn should_notify(is_from_me: bool, is_active_room: bool, is_muted: bool) -> bool {
    !is_from_me && !is_active_room && !is_muted
}
