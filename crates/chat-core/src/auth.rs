//! Auth state machine. One-to-one with `next_auth` in `spec/LAWS.bend`.
//!
//! The UI never assigns `AuthState` directly: it submits an `AuthInput` through
//! `AppState::reduce(AppAction::AuthInput)`, which calls this total function.
//! A mismatched input is a no-op, so a code screen cannot skip the phone step.

use crate::event::{AuthInput, AuthState};

/// Total transition for the phone -> code -> password -> connected flow.
///
/// Mirrors the Bend laws `auth_phone_requests_code`, `auth_code_requests_password`,
/// `auth_password_waits`, the mismatch no-ops, and `auth_error_retries_phone`.
/// L4: no user input can yield `Connected`; only the provider's confirmed
/// `AuthChanged(Connected)` (applied by `reduce_event`) does.
///
/// LAW: auth_phone_requests_code
/// LAW: auth_code_requests_password
/// LAW: auth_password_waits
/// LAW: auth_input_connected_only_if_connected
/// LAW: auth_phone_ignores_code
/// LAW: auth_code_ignores_phone
/// LAW: auth_password_ignores_code
/// LAW: auth_error_retries_phone
/// LAW: auth_error_ignores_code
/// LAW: auth_connected_terminal
/// LAW: auth_disconnected_ignores
pub fn next_auth(current: AuthState, input: &AuthInput) -> AuthState {
    match current {
        AuthState::WaitingForPhone => match input {
            AuthInput::Phone(_) => AuthState::WaitingForCode,
            AuthInput::Code(_) | AuthInput::Password(_) => current,
        },
        AuthState::WaitingForCode => match input {
            AuthInput::Code(_) => AuthState::WaitingForPassword,
            AuthInput::Phone(_) | AuthInput::Password(_) => current,
        },
        AuthState::WaitingForPassword => match input {
            // L4: record the attempt only. The provider's AuthChanged(Connected)
            // is the sole way into Connected, so no token exists before Telegram
            // confirms the password.
            AuthInput::Password(_) => current,
            AuthInput::Phone(_) | AuthInput::Code(_) => current,
        },
        // A failed attempt restarts at the phone screen; anything else is inert.
        AuthState::Error => match input {
            AuthInput::Phone(_) => AuthState::WaitingForPhone,
            AuthInput::Code(_) | AuthInput::Password(_) => current,
        },
        AuthState::Disconnected
        | AuthState::WaitingForQr
        | AuthState::WaitingForUsername
        | AuthState::WaitingForCookies
        | AuthState::Submitting
        | AuthState::Connected => current,
    }
}

/// L4 send gate: only a confirmed connection may send. Rust mirror of
/// `can_send` in `spec/LAWS.bend`.
///
/// LAW: auth_connected_may_send
/// LAW: auth_disconnected_blocks
/// LAW: auth_waiting_blocks
/// LAW: auth_error_blocks
pub fn can_send(state: AuthState) -> bool {
    state == AuthState::Connected
}
