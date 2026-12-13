//! Welcome screen, per-platform auth views (Telegram, WhatsApp, Slack, Meta),
//! provider spawning/sign-out/retry, and auth secret lifecycle.

use std::sync::Arc;

use chat_core::{
    AppAction, AppState, AuthInput, AuthState, Platform, ProviderEvent, WhatsAppBackend,
    relink_clears_local, relink_next_auth, relink_notifies_removal,
};
use provider_sidecar::{
    InstagramProvider, MessengerProvider, SidecarConfig, WhatsAppProvider,
};
use provider_slack::{SlackAppConfig, SlackCommand, SlackFetcherHandle, SlackProvider};
use provider_telegram::{TelegramCommand, TelegramConfig, TelegramFetcherHandle, TelegramProvider};
use provider_whatsapp::{
    WhatsAppCommand as NativeWhatsAppCommand, WhatsAppProvider as NativeWhatsAppProvider,
};
use qrcodegen::{QrCode, QrCodeEcc};
use rune::tok::{self, Theme, radius, space, type_};
use rune::{El, SystemMaterial, TextStyle, Tx, col, el, row, text, text_input};
use tokio::sync::mpsc;
use zeroize::Zeroize;

use crate::room_list::{platform_accent, platform_short};
use crate::settings::save_settings;
use crate::{
    ALL_PLATFORMS, SIDECAR_IMAGE, Screen, Ui, WAKER, now_ms, platform_label, remove_file,
    sidecar_data_dir,
};

/// T-34: which field a local validation error belongs to. Errors are only set
/// after a submit attempt, never on first render.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthField {
    Username,
    Password,
    Code,
    Cookies,
}

/// T-34: everything that identifies the sign-in surface. A change clears the
/// shared secret fields and re-masks them.
pub(crate) type AuthContext = (Platform, Option<Platform>, Screen, AuthState);

/// The Welcome screen starts only on a fresh install with nothing connected.
/// Mirrors `welcome_start` in `spec/LAWS.bend`.
///
/// LAW: welcome_start_fresh
/// LAW: welcome_start_done
/// LAW: welcome_start_connected
pub(crate) fn welcome_start(welcome_done: bool, connected: bool) -> bool {
    !welcome_done && !connected
}

pub(crate) fn welcome_view(_s: &Ui, t: Theme) -> El {
    let mut list = col().key("welcome-list").w(620.0).gap(space::S2);
    for platform in ALL_PLATFORMS {
        let action = sign_in_action_label(platform);
        list = list.child(
            row()
                .key(format!("welcome-{}", platform.as_str()))
                .w_full()
                .h(58.0)
                .px(16.0)
                .gap(space::S3)
                .center_y()
                .radius(radius::LG)
                .fill(t.card)
                .border(1.0, t.card_border)
                .child(
                    col()
                        .key(format!("welcome-name-{}", platform.as_str()))
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .gap(2.0)
                        .child(
                            text(platform_label(platform))
                                .font(type_::BODY)
                                .color(t.text),
                        )
                        .child(
                            text(platform_hint(platform))
                                .font(type_::LABEL)
                                .color(t.text_secondary),
                        ),
                )
                .child(
                    row()
                        .key(format!("welcome-signin-{}", platform.as_str()))
                        .role("button")
                        .label(action)
                        .h(34.0)
                        .px(14.0)
                        .center()
                        .radius(radius::MD)
                        .fill(tok::accent(0, true))
                        .hover(t.hover)
                        .on_press(move |s: &mut Ui| begin_sign_in(s, platform))
                        .child(text(action).font(type_::LABEL).color(rune::Color::WHITE)),
                ),
        );
    }
    col()
        .key("welcome-screen")
        .w_full()
        .h_full()
        .system_material(SystemMaterial::Glass)
        .fill(t.bg.alpha(0.94))
        .center()
        .child(
            col()
                .key("welcome-card")
                .w(680.0)
                .padding(28.0)
                .gap(space::S3)
                .radius(radius::LG)
                .fill(t.card)
                .border(1.0, t.card_border)
                .child(text("Welcome to ChatMux").font(type_::TITLE).color(t.text))
                .child(
                    text("Sign in to one or more services. Messages stay on this device.")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                )
                .child(list)
                .child(
                    row()
                        .key("welcome-actions")
                        .w_full()
                        .gap(space::S2)
                        .center_y()
                        .child(
                            row()
                                .key("welcome-settings")
                                .role("button")
                                .label("Settings")
                                .h(32.0)
                                .px(12.0)
                                .center()
                                .radius(radius::MD)
                                .fill(t.bg)
                                .border(1.0, t.card_border)
                                .hover(t.hover)
                                .on_press(|s: &mut Ui| s.screen = Screen::Settings)
                                .child(text("Settings").font(type_::LABEL).color(t.text_secondary)),
                        )
                        .child(el().grow(1.0))
                        .child(
                            row()
                                .key("welcome-skip")
                                .role("button")
                                .label("Skip for now")
                                .h(32.0)
                                .px(12.0)
                                .center()
                                .radius(radius::MD)
                                .hover(t.hover)
                                .on_press(skip_welcome)
                                .child(
                                    text("Skip for now")
                                        .font(type_::LABEL)
                                        .color(t.text_secondary),
                                ),
                        ),
                ),
        )
}

fn skip_welcome(s: &mut Ui) {
    if !s.settings.welcome_done {
        s.settings.welcome_done = true;
        save_settings(s);
    }
    s.screen = Screen::Main;
}

fn platform_hint(platform: Platform) -> &'static str {
    match platform {
        Platform::Telegram => "Phone number and login code",
        Platform::WhatsApp => "Scan a QR code with your phone",
        Platform::Slack => "One click in your browser",
        Platform::Instagram => "Password or browser cookies",
        Platform::Messenger => "Password or browser cookies",
    }
}

fn sign_in_action_label(platform: Platform) -> &'static str {
    match platform {
        Platform::Telegram => "Sign in with phone",
        Platform::WhatsApp => "Link with QR code",
        Platform::Slack => "Sign in with Slack",
        Platform::Instagram => "Sign in to Instagram",
        Platform::Messenger => "Sign in to Messenger",
    }
}

pub(crate) fn begin_sign_in(s: &mut Ui, platform: Platform) {
    s.screen = Screen::Main;
    s.active = platform;
    s.selected = None;
    match platform {
        Platform::Telegram => {}
        Platform::WhatsApp => ensure_whatsapp(s),
        Platform::Instagram => ensure_instagram(s),
        Platform::Messenger => ensure_messenger(s),
        Platform::Slack => {
            ensure_slack(s);
            if let Some(slack) = s.slack.as_ref() {
                let _ = slack.sign_in();
            }
        }
    }
}

pub(crate) fn sign_out_platform(s: &mut Ui, platform: Platform) {
    match platform {
        Platform::Telegram => {
            s.telegram = None;
            remove_file(&s.data_dir.join("telegram.session"));
        }
        Platform::WhatsApp => {
            match s.wa_backend {
                WhatsAppBackend::Native => {
                    // Dropping the handle closes the command channel: the
                    // worker sees `commands.recv()` return None and shuts
                    // down cleanly.
                    s.wa_native = None;
                }
                WhatsAppBackend::Sidecar => {
                    if let Some(provider) = s.whatsapp.take() {
                        provider.stop();
                    }
                }
            }
            let dir = sidecar_data_dir();
            for name in ["whatsapp.db", "whatsapp.db-wal", "whatsapp.db-shm"] {
                remove_file(&dir.join(name));
            }
            for name in [
                "wa-native.sqlite",
                "wa-native.sqlite-wal",
                "wa-native.sqlite-shm",
            ] {
                remove_file(&s.data_dir.join(name));
            }
        }
        Platform::Instagram => {
            if let Some(provider) = s.instagram.take() {
                provider.stop();
            }
            remove_file(&sidecar_data_dir().join("instagram.cookies"));
        }
        Platform::Messenger => {
            if let Some(provider) = s.messenger.take() {
                provider.stop();
            }
            remove_file(&sidecar_data_dir().join("messenger.cookies"));
        }
        // Slack deletes its encrypted token file and stops the worker.
        Platform::Slack => sign_out_slack(s),
    }
    s.live_since.remove(&platform);
    s.app.reduce(ProviderEvent::AuthChanged {
        platform,
        state: AuthState::Disconnected,
        detail: None,
        flow_id: None,
    });
    s.screen = if welcome_start(s.settings.welcome_done, any_connected(&s.app)) {
        Screen::Welcome
    } else {
        Screen::Main
    };
}

/// One press restores a platform whose sync or auth reported an error. Each
/// provider is restarted through its own path; nothing is faked.
fn retry_platform(s: &mut Ui, platform: Platform) {
    s.auth_error = None;
    s.slack_auth_detail = None;
    match platform {
        Platform::Telegram => {
            // Dropping the handle closes the command channel: `run` sees
            // `commands.recv()` return None, breaks its loop and disconnects,
            // so a repeated Retry can never leave a second worker behind.
            s.telegram = None;
            let (telegram, error) = spawn_telegram(s.events_tx.clone());
            s.telegram = telegram;
            s.auth_error = error;
        }
        Platform::WhatsApp => {
            match s.wa_backend {
                WhatsAppBackend::Native => s.wa_native = None,
                WhatsAppBackend::Sidecar => {
                    if let Some(provider) = s.whatsapp.take() {
                        provider.stop();
                    }
                }
            }
            ensure_whatsapp(s);
        }
        Platform::Instagram => {
            if let Some(provider) = s.instagram.take() {
                provider.stop();
            }
            ensure_instagram(s);
        }
        Platform::Messenger => {
            if let Some(provider) = s.messenger.take() {
                provider.stop();
            }
            ensure_messenger(s);
        }
        Platform::Slack => sign_in_slack(s),
    }
}

pub(crate) fn retry_button(platform: Platform, t: Theme) -> El {
    row()
        .key("chat-retry")
        .role("button")
        .label("Retry")
        .h(30.0)
        .px(12.0)
        .center()
        .radius(radius::MD)
        .fill(t.card)
        .hover(t.hover)
        .on_press(move |s: &mut Ui| retry_platform(s, platform))
        .child(text("Retry").font(type_::LABEL).color(t.text))
}

/// T-33: one press logs the WhatsApp device out cleanly, deletes the local
/// session and shows a fresh QR. WhatsApp only sends history right after
/// linking, so this is the only way to import it after a missed sync.
fn relink_whatsapp(s: &mut Ui) {
    let had_device = s.app.auth_state(Platform::WhatsApp) == AuthState::Connected;
    let had_handle = match s.wa_backend {
        WhatsAppBackend::Native => s.wa_native.is_some(),
        WhatsAppBackend::Sidecar => s.whatsapp.is_some(),
    };
    if had_handle {
        match s.wa_backend {
            WhatsAppBackend::Native => {
                if let Some(provider) = s.wa_native.as_ref() {
                    let _ = provider.logout();
                }
            }
            WhatsAppBackend::Sidecar => {
                if let Some(provider) = s.whatsapp.as_ref() {
                    let _ = provider.relink();
                }
            }
        }
    } else {
        ensure_whatsapp(s);
    }
    // The local session is always cleared; a network logout failure arrives
    // later as a Notice from the sidecar. `logout_ok` is unknown at request
    // time, so the immediate plan assumes success.
    if relink_clears_local(had_device, true) {
        s.wa_history_missing = false;
        s.wa_history_deadline = None;
        s.wa_saw_history = false;
        s.wa_qr = None;
        s.active = Platform::WhatsApp;
        s.selected = None;
    }
    if relink_notifies_removal(true) {
        s.store_error = Some(String::from(
            "Couldn't sign out this device from WhatsApp. On your phone open Linked devices and remove ChatMux.",
        ));
    }
    s.app.reduce(ProviderEvent::AuthChanged {
        platform: Platform::WhatsApp,
        state: relink_next_auth(had_device, true),
        detail: None,
        flow_id: None,
    });
}

pub(crate) fn relink_button(t: Theme) -> El {
    row()
        .key("wa-relink")
        .role("button")
        .label("Re-link to import history")
        .h(20.0)
        .px(6.0)
        .center()
        .radius(radius::MD)
        .fill(tok::accent(1, true).alpha(0.25))
        .on_press(relink_whatsapp)
        .child(
            text("Re-link")
                .font(TextStyle::new(9.5, 600.0))
                .color(t.text),
        )
}

fn any_connected(app: &AppState) -> bool {
    ALL_PLATFORMS
        .iter()
        .any(|platform| app.auth_state(*platform) == AuthState::Connected)
}

/// T-34: pure mirror of the `auth_secret_cleared_on_switch` law. A changed
/// sign-in context clears the shared secret fields; an unchanged one keeps the
/// draft (and its reveal state).
///
/// LAW: auth_secret_cleared_on_switch
/// LAW: auth_secret_kept_on_same
fn auth_secret_cleared(old: AuthContext, new: AuthContext) -> bool {
    old != new
}

/// Zeroize both text models and drop the reveal state. Called on every sign-in
/// context change and after every submit.
pub(crate) fn clear_auth_secrets(s: &mut Ui) {
    s.auth_input.text.zeroize();
    s.auth_input.set_caret(0);
    s.auth_user.text.zeroize();
    s.auth_user.set_caret(0);
    s.auth_reveal_password = false;
    s.auth_field_error = None;
}

pub(crate) fn sync_auth_context(s: &mut Ui) {
    let current: AuthContext = (
        s.active,
        s.filter,
        s.screen,
        s.app.auth_state(s.active),
    );
    let cleared = s
        .auth_context
        .is_none_or(|old| auth_secret_cleared(old, current));
    if cleared {
        clear_auth_secrets(s);
    }
    s.auth_context = Some(current);
}

/// T-34: put focus on the first field of a sign-in form once per state, so the
/// user can type without clicking.
pub(crate) fn focus_auth_input(s: &mut Ui, tx: &mut Tx) {
    let platform = s.active;
    if !matches!(
        platform,
        Platform::Instagram | Platform::Messenger | Platform::Telegram
    ) {
        return;
    }
    let state = s.app.auth_state(platform);
    if s.auth_focus_state == Some((platform, state)) {
        return;
    }
    s.auth_focus_state = Some((platform, state));
    let key = match platform {
        Platform::Telegram => {
            if state == AuthState::Connected {
                None
            } else {
                Some(String::from("auth-input"))
            }
        }
        _ => match state {
            AuthState::Connected | AuthState::WaitingForQr | AuthState::Submitting => None,
            AuthState::WaitingForCode => Some(format!("{}-code-input", platform.as_str())),
            AuthState::WaitingForCookies => Some(format!("{}-cookie-input", platform.as_str())),
            _ => Some(format!("{}-user-input", platform.as_str())),
        },
    };
    if let Some(key) = key {
        tx.focus_when_shown(key, false);
    }
}

/// Starts the Telegram worker. On a config or runtime error the failure is
/// reported as an `AuthChanged(Error)` event (with detail) so the UI can show
/// it instead of silently sitting on Disconnected.
pub(crate) fn spawn_telegram(
    events: mpsc::Sender<ProviderEvent>,
) -> (Option<TelegramProvider>, Option<String>) {
    let config = match TelegramConfig::load() {
        Ok(config) => config,
        Err(error) => {
            // A baked build serves end users: keep credential names out of the
            // panel and leave the detailed error to the developer's console.
            let text = if provider_telegram::has_baked_credentials() {
                String::from("Telegram is not ready on this device. Try again later.")
            } else {
                format!("telegram setup failed: {error}")
            };
            let _ = events.try_send(ProviderEvent::AuthChanged {
                platform: Platform::Telegram,
                state: AuthState::Error,
                detail: Some(text.clone()),
                flow_id: None,
            });
            return (None, Some(text));
        }
    };
    let (command_tx, command_rx) =
        mpsc::channel::<TelegramCommand>(provider_telegram::CHANNEL_CAPACITY);
    let fetcher = TelegramFetcherHandle::new();
    let provider = TelegramProvider::with_fetcher(command_tx, fetcher.clone());
    let wake: provider_telegram::Wake = Arc::new(|| {
        if let Some(waker) = WAKER.get() {
            waker();
        }
    });
    let report_events = events.clone();
    let report_wake = wake.clone();
    let _handle = std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let text = format!("telegram runtime could not start: {error}");
                let _ = report_events.try_send(ProviderEvent::AuthChanged {
                    platform: Platform::Telegram,
                    state: AuthState::Error,
                    detail: Some(text),
                    flow_id: None,
                });
                return;
            }
        };
        runtime.block_on(async move {
            if let Err(error) =
                provider_telegram::run_with_fetcher(config, events, command_rx, wake, Some(fetcher))
                    .await
            {
                let text = format!("telegram provider stopped: {error}");
                eprintln!("chatmux: {text}");
                let _ = report_events
                    .send(ProviderEvent::AuthChanged {
                        platform: Platform::Telegram,
                        state: AuthState::Error,
                        detail: Some(text),
                        flow_id: None,
                    })
                    .await;
                report_wake();
            }
        });
    });
    (Some(provider), None)
}

/// Starts the Slack worker whenever this build has a developer app identity.
/// A stored OAuth token connects immediately; otherwise the worker waits for
/// the one-click sign-in and the UI shows the sign-in panel. Slack events are
/// plain `MessageReceived`, so the existing `poll` notification gate and live
/// watermark apply unchanged.
pub(crate) fn spawn_slack(events: mpsc::Sender<ProviderEvent>) -> Option<SlackProvider> {
    let app = match SlackAppConfig::load() {
        Ok(app) => app,
        Err(error) => {
            // A baked build serves end users: keep credential names out of the
            // panel and leave the detailed error to the developer's console.
            let text = if SlackAppConfig::has_baked_credentials() {
                String::from("Slack is not ready on this device. Try again later.")
            } else {
                format!("slack setup failed: {error}")
            };
            let _ = events.try_send(ProviderEvent::AuthChanged {
                platform: Platform::Slack,
                state: AuthState::Error,
                detail: Some(text),
                flow_id: None,
            });
            return None;
        }
    };
    let (command_tx, command_rx) = mpsc::channel::<SlackCommand>(provider_slack::CHANNEL_CAPACITY);
    let fetcher = SlackFetcherHandle::new();
    let provider = SlackProvider::with_fetcher(command_tx, fetcher.clone());
    let wake: provider_slack::Wake = Arc::new(|| {
        if let Some(waker) = WAKER.get() {
            waker();
        }
    });
    let report_events = events.clone();
    let report_wake = wake.clone();
    let _handle = std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let text = format!("slack runtime could not start: {error}");
                let _ = report_events.try_send(ProviderEvent::AuthChanged {
                    platform: Platform::Slack,
                    state: AuthState::Error,
                    detail: Some(text),
                    flow_id: None,
                });
                report_wake();
                return;
            }
        };
        runtime.block_on(async move {
            if let Err(error) =
                provider_slack::run_with_fetcher(app, events, command_rx, wake, fetcher).await
            {
                eprintln!("chatmux: slack provider stopped: {error}");
                let text = error.to_string();
                let _ = report_events
                    .send(ProviderEvent::AuthChanged {
                        platform: Platform::Slack,
                        state: AuthState::Error,
                        detail: Some(text),
                        flow_id: None,
                    })
                    .await;
                report_wake();
            }
        });
    });
    Some(provider)
}

/// Lazily starts the Slack worker (after sign-out the old one has ended).
fn ensure_slack(s: &mut Ui) {
    if s.slack.is_some() {
        return;
    }
    s.slack = spawn_slack(s.events_tx.clone());
}

/// Opens the system browser and starts the loopback OAuth flow.
fn sign_in_slack(s: &mut Ui) {
    s.auth_error = None;
    ensure_slack(s);
    let Some(slack) = s.slack.as_ref() else {
        s.auth_error = Some(String::from("Slack is not set up in this build."));
        return;
    };
    if slack.sign_in().is_err() {
        // The worker ended after sign-out or a fatal error: replace it once.
        s.slack = None;
        ensure_slack(s);
        if let Some(slack) = s.slack.as_ref() {
            let _ = slack.sign_in();
        }
    }
}

/// Sends sign-out; the worker deletes the encrypted token file and ends.
pub(crate) fn sign_out_slack(s: &mut Ui) {
    if let Some(slack) = s.slack.take() {
        let _ = slack.sign_out();
    }
    s.auth_error = None;
    s.slack_auth_detail = Some(String::from("Signed out."));
}

pub(crate) fn ensure_whatsapp(s: &mut Ui) {
    if s.wa_backend == WhatsAppBackend::Native {
        ensure_whatsapp_native(s);
        return;
    }
    let existing = s.whatsapp.as_ref().map(WhatsAppProvider::phase);
    // Mirrors `should_attach`: a Stopped/missing supervisor is replaced so
    // selecting WhatsApp again is a real retry; a Running/Backoff one is kept.
    if !provider_sidecar::should_attach(existing) {
        return;
    }
    s.whatsapp = None;
    let config = match SidecarConfig::resolve_embedded(SIDECAR_IMAGE) {
        Ok(config) => config,
        Err(error) => {
            report_whatsapp_error(s, &format!("whatsapp sidecar: {error}"));
            return;
        }
    };
    let data_dir = config.data_dir.clone();
    let wake: provider_sidecar::Wake = Arc::new(|| {
        if let Some(waker) = WAKER.get() {
            waker();
        }
    });
    match provider_sidecar::spawn(config, s.events_tx.clone(), wake) {
        Ok(provider) => {
            // T-33: seed the chat list from app-state contacts only when the
            // local store is (almost) empty; never flood a full account.
            let seed_contacts = s
                .store
                .as_ref()
                .and_then(|store| store.count_messages(Platform::WhatsApp).ok())
                .is_none_or(|rows| rows < 100);
            let started = if seed_contacts {
                provider.start_seeding_contacts(&data_dir)
            } else {
                provider.start(&data_dir)
            };
            if let Err(error) = started {
                report_whatsapp_error(s, &format!("whatsapp sidecar start: {error}"));
            }
            s.whatsapp = Some(provider);
        }
        Err(error) => report_whatsapp_error(s, &format!("whatsapp sidecar: {error}")),
    }
}

/// T-49: starts the native whatsapp-rust worker. Same shape as
/// [`spawn_telegram`]: a dedicated thread with its own runtime, bounded
/// channels, and owned events upward. A running worker is kept; Retry drops
/// the handle (closing the command channel) and calls this again.
fn ensure_whatsapp_native(s: &mut Ui) {
    if s.wa_native.is_some() {
        return;
    }
    let config = match provider_whatsapp::WhatsAppConfig::load() {
        Ok(config) => config,
        Err(error) => {
            report_whatsapp_error(s, &format!("whatsapp native: {error}"));
            return;
        }
    };
    let (command_tx, command_rx) =
        mpsc::channel::<NativeWhatsAppCommand>(provider_whatsapp::CHANNEL_CAPACITY);
    let provider = NativeWhatsAppProvider::new(command_tx);
    let wake: provider_whatsapp::Wake = Arc::new(|| {
        if let Some(waker) = WAKER.get() {
            waker();
        }
    });
    let report_events = s.events_tx.clone();
    let report_wake = wake.clone();
    let _handle = std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let text = format!("whatsapp native runtime could not start: {error}");
                let _ = report_events.try_send(ProviderEvent::AuthChanged {
                    platform: Platform::WhatsApp,
                    state: AuthState::Error,
                    detail: Some(text),
                    flow_id: None,
                });
                return;
            }
        };
        runtime.block_on(async move {
            if let Err(error) =
                provider_whatsapp::run(config, report_events, command_rx, report_wake).await
            {
                eprintln!("chatmux: whatsapp native provider stopped: {error}");
            }
        });
    });
    s.wa_native = Some(provider);
}

pub(crate) fn ensure_instagram(s: &mut Ui) {
    let existing = s.instagram.as_ref().map(InstagramProvider::phase);
    // Same supervisor rule as WhatsApp: a Stopped/missing one is replaced, a
    // Running/Backoff one is kept.
    if !provider_sidecar::should_attach(existing) {
        return;
    }
    s.instagram = None;
    let config = match SidecarConfig::resolve_embedded(SIDECAR_IMAGE) {
        Ok(config) => config,
        Err(error) => {
            report_sidecar_error(
                s,
                Platform::Instagram,
                &format!("instagram sidecar: {error}"),
            );
            return;
        }
    };
    let wake: provider_sidecar::Wake = Arc::new(|| {
        if let Some(waker) = WAKER.get() {
            waker();
        }
    });
    match provider_sidecar::spawn_instagram(config, s.events_tx.clone(), wake) {
        Ok(provider) => {
            if let Err(error) = provider.start_from_store() {
                report_sidecar_error(
                    s,
                    Platform::Instagram,
                    &format!("instagram sidecar start: {error}"),
                );
            }
            s.instagram = Some(provider);
        }
        Err(error) => report_sidecar_error(
            s,
            Platform::Instagram,
            &format!("instagram sidecar: {error}"),
        ),
    }
}

pub(crate) fn ensure_messenger(s: &mut Ui) {
    let existing = s.messenger.as_ref().map(MessengerProvider::phase);
    if !provider_sidecar::should_attach(existing) {
        return;
    }
    s.messenger = None;
    let config = match SidecarConfig::resolve_embedded(SIDECAR_IMAGE) {
        Ok(config) => config,
        Err(error) => {
            report_sidecar_error(
                s,
                Platform::Messenger,
                &format!("messenger sidecar: {error}"),
            );
            return;
        }
    };
    let wake: provider_sidecar::Wake = Arc::new(|| {
        if let Some(waker) = WAKER.get() {
            waker();
        }
    });
    match provider_sidecar::spawn_messenger(config, s.events_tx.clone(), wake) {
        Ok(provider) => {
            if let Err(error) = provider.start_from_store() {
                report_sidecar_error(
                    s,
                    Platform::Messenger,
                    &format!("messenger sidecar start: {error}"),
                );
            }
            s.messenger = Some(provider);
        }
        Err(error) => report_sidecar_error(
            s,
            Platform::Messenger,
            &format!("messenger sidecar: {error}"),
        ),
    }
}

fn report_whatsapp_error(s: &Ui, text: &str) {
    report_sidecar_error(s, Platform::WhatsApp, text);
}

fn report_sidecar_error(s: &Ui, platform: Platform, text: &str) {
    eprintln!("chatmux: {text}");
    let _ = s.events_tx.try_send(ProviderEvent::AuthChanged {
        platform,
        state: AuthState::Error,
        detail: Some(text.to_owned()),
        flow_id: None,
    });
}

fn send_auth_error(s: &Ui, platform: Platform, text: &str) {
    let _ = s.events_tx.try_send(ProviderEvent::AuthChanged {
        platform,
        state: AuthState::Error,
        detail: Some(text.to_owned()),
        flow_id: None,
    });
}

pub(crate) fn whatsapp_auth_area(s: &Ui, t: Theme) -> El {
    let state = s.app.auth_state(Platform::WhatsApp);
    let (title, hint) = match state {
        AuthState::WaitingForQr => (
            "Link WhatsApp",
            "Scan this code with WhatsApp on your phone: Linked devices, then Link a device.",
        ),
        AuthState::Error => (
            "WhatsApp sign-in error",
            s.auth_error
                .as_deref()
                .unwrap_or("The WhatsApp sidecar could not start."),
        ),
        AuthState::Disconnected => (
            "WhatsApp disconnected",
            "The sidecar reconnects with backoff. Select WhatsApp again to retry now.",
        ),
        AuthState::Connected => ("WhatsApp", "Connected."),
        _ => ("WhatsApp", "Waiting for the sidecar."),
    };
    let mut content = col().key("wa-auth-content").gap(space::S3).center();
    if let Some(qr) = s.wa_qr.as_ref() {
        match QrCode::encode_text(qr, QrCodeEcc::Medium) {
            Ok(code) => content = content.child(qr_grid(&code)),
            Err(_) => {
                content = content.child(
                    text("QR payload could not be encoded")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                );
            }
        }
    } else if state == AuthState::WaitingForQr {
        content = content.child(
            text("Fetching QR code...")
                .font(type_::LABEL)
                .color(t.text_secondary),
        );
    }
    col()
        .key("chat")
        .h_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .fill(t.bg.alpha(0.25))
        .child(
            row()
                .key("auth-header")
                .w_full()
                .h(58.0)
                .px(16.0)
                .center_y()
                .fill(t.card.alpha(0.4))
                .child(text("WhatsApp").font(type_::TITLE).color(t.text)),
        )
        .child(el().w_full().h(1.0).fill(t.separator))
        .child(
            col().w_full().grow(1.0).center().child(
                col()
                    .key("wa-auth-panel")
                    .w(460.0)
                    .padding(20.0)
                    .gap(space::S3)
                    .radius(radius::LG)
                    .fill(t.card)
                    .border(1.0, t.card_border)
                    .center()
                    .child(text(title.to_owned()).font(type_::TITLE).color(t.text))
                    .child(
                        text(hint.to_owned())
                            .font(type_::LABEL)
                            .color(t.text_secondary)
                            .wrap(),
                    )
                    .child(content),
            ),
        )
}

fn meta_detail_text(detail: Option<&str>) -> Option<String> {
    let detail = detail?;
    Some(match detail {
        "challenge:totp" => String::from("Enter the 6-digit code from your authenticator app."),
        "challenge:sms" => String::from("Enter the SMS code Meta sent to your phone."),
        "challenge:whatsapp" => String::from("Enter the WhatsApp code Meta sent you."),
        "challenge:email" => String::from("Enter the code Meta sent to your email."),
        "challenge:approve" => String::from(
            "Approve this sign-in in the official app on another device. This panel polls until it completes.",
        ),
        "bad_credentials" | "wrong_password" => String::from(
            "That username or password was rejected. Nothing was retried automatically; edit the fields and try again.",
        ),
        "unsupported" => String::from(
            "Meta requires a captcha, passkey or checkpoint this client cannot complete. Use the guided cookie fallback below.",
        ),
        value if value.starts_with("checkpoint") => String::from(
            "Meta needs an extra security check before this account can sign in. Approve it in the official app, or use the cookie fallback below.",
        ),
        "network" => String::from("The connection failed. Check your network and try again."),
        value if value.starts_with("rate_limited") => {
            let seconds = value.strip_prefix("rate_limited:").unwrap_or("60");
            format!(
                "Meta is rate-limiting login attempts. Wait {seconds} seconds before trying again; nothing is retried automatically."
            )
        }
        _ => detail.to_owned(),
    })
}

fn auth_label(label: &'static str, t: Theme) -> El {
    text(label)
        .font(TextStyle::new(10.5, 550.0))
        .color(t.text_secondary)
}

fn auth_field_error(s: &Ui, field: AuthField) -> El {
    match s.auth_field_error {
        Some((current, message)) if current == field => text(message)
            .font(type_::LABEL)
            .color(tok::accent(2, true))
            .wrap(),
        _ => el(),
    }
}

fn platform_mark(platform: Platform) -> El {
    row()
        .size(34.0, 34.0)
        .radius(17.0)
        .center()
        .fill(platform_accent(platform))
        .child(
            text(platform_short(platform))
                .font(TextStyle::new(11.5, 700.0))
                .color(rune::Color::WHITE),
        )
}

fn spinner(t: Theme) -> El {
    text("◌")
        .font(TextStyle::new(14.0, 600.0))
        .color(t.text_secondary)
        .looping(rune::LoopSpec::rotation(0.9))
}

pub(crate) fn meta_auth_area(s: &Ui, t: Theme, platform: Platform) -> El {
    let state = s.app.auth_state(platform);
    let label = platform_label(platform);
    let detail = meta_detail_text(s.auth_detail.as_deref());
    let cookie_view = matches!(state, AuthState::WaitingForCookies)
        || (state == AuthState::Error && s.auth_cookie_mode)
        || (state == AuthState::Error
            && s.auth_detail
                .as_deref()
                .is_some_and(|value| value == "unsupported"));
    let approve =
        state == AuthState::WaitingForCode && s.auth_detail.as_deref() == Some("challenge:approve");
    let code_view = state == AuthState::WaitingForCode && !approve;
    let submitting = state == AuthState::Submitting;
    let cooldown = s
        .meta_cooldown
        .get(&platform)
        .copied()
        .is_some_and(|until| !provider_sidecar::meta_retry_allowed(now_ms(), until));
    let (title, hint) = match state {
        AuthState::WaitingForUsername => (
            "Sign in with your password",
            "Use the username/email and password for this account. The password is used once, zeroized, and never stored.",
        ),
        AuthState::WaitingForPassword => (
            "Enter your password",
            "The password is used once, zeroized, and never stored.",
        ),
        AuthState::WaitingForCode => (
            "Two-factor verification",
            "Enter the 6-digit code from your authenticator app or SMS.",
        ),
        AuthState::WaitingForCookies => (
            "Import session cookies",
            "Paste a Cookie header, cookies.txt, a JSON export, or a Copy as cURL command.",
        ),
        AuthState::Submitting => (
            "Signing in",
            "Contacting Meta; this may take a few seconds.",
        ),
        AuthState::Error => (
            "Sign-in failed",
            "Review the reason below. The password is never retried automatically.",
        ),
        AuthState::Disconnected => (
            "Reconnect",
            "The sidecar reconnects with backoff. Enter your password to sign in again.",
        ),
        AuthState::Connected => (label, "Connected."),
        _ => (label, "Waiting for the sidecar."),
    };
    let mut panel = col()
        .key(format!("{}-auth-panel", platform.as_str()))
        .w(460.0)
        .padding(20.0)
        .gap(space::S3)
        .radius(radius::LG)
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(
            row()
                .w_full()
                .gap(space::S2)
                .center_y()
                .child(platform_mark(platform))
                .child(
                    text(title.to_owned())
                        .font(type_::TITLE)
                        .color(t.text)
                        .grow(1.0)
                        .min_w(0.0),
                ),
        )
        .child(
            text(hint.to_owned())
                .font(type_::LABEL)
                .color(t.text_secondary)
                .wrap(),
        )
        .child(
            row()
                .key(format!("{}-tos-warning", platform.as_str()))
                .w_full()
                .min_w(0.0)
                .gap(space::S2)
                .padding(10.0)
                .radius(radius::MD)
                .fill(tok::accent(3, true).alpha(0.12))
                .child(
                    text("!")
                        .font(TextStyle::new(11.5, 700.0))
                        .color(tok::accent(3, true)),
                )
                .child(
                    text("Unofficial client: Meta may flag, rate-limit or ban accounts using it. Enable 2FA and use a dedicated account.")
                        .font(type_::LABEL)
                        .color(t.text_secondary)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap(),
                ),
        );
    if let Some(detail) = detail {
        let color = if s
            .auth_detail
            .as_deref()
            .is_some_and(|value| value.starts_with("challenge:"))
        {
            t.text_secondary
        } else {
            tok::accent(2, true)
        };
        panel = panel.child(text(detail).font(type_::LABEL).color(color).wrap());
    }
    if let Some(until) = s.meta_cooldown.get(&platform).copied()
        && !provider_sidecar::meta_retry_allowed(now_ms(), until)
    {
        let seconds = until.saturating_sub(now_ms()).saturating_add(999) / 1000;
        panel = panel.child(
            text(format!("Retry available in {seconds}s."))
                .font(type_::LABEL)
                .color(t.text_secondary),
        );
    }
    if submitting {
        panel = panel.child(
            row().gap(space::S2).center_y().child(spinner(t)).child(
                text("Waiting for Meta…")
                    .font(type_::LABEL)
                    .color(t.text_secondary),
            ),
        );
    } else if approve {
        panel = panel.child(
            row().gap(space::S2).center_y().child(spinner(t)).child(
                text("Waiting for approval on your other device…")
                    .font(type_::LABEL)
                    .color(t.text_secondary),
            ),
        );
    } else if code_view {
        panel = panel
            .child(auth_label("Code from authenticator app or SMS", t))
            .child(
                el().key(format!("{}-code-shell", platform.as_str()))
                    .w_full()
                    .h(38.0)
                    .px(space::S3)
                    .center_y()
                    .radius(radius::MD)
                    .fill(t.bg)
                    .border(1.0, t.card_border)
                    .child(
                        text_input(&s.auth_input, type_::BODY)
                            .key(format!("{}-code-input", platform.as_str()))
                            .w_full()
                            .grow(1.0)
                            .min_w(0.0)
                            .single_line()
                            .secure()
                            .label("Verification code")
                            .placeholder("6-digit code", t.text_secondary)
                            .color(t.text)
                            .on_edit(|s: &mut Ui| {
                                s.auth_field_error = None;
                                &mut s.auth_input
                            })
                            .on_submit(|s: &mut Ui, _tx| submit_auth(s)),
                    ),
            )
            .child(auth_field_error(s, AuthField::Code))
            .child(meta_submit_button(
                platform,
                "Submit code",
                t,
                !s.auth_input.text.trim().is_empty() && !cooldown,
            ));
    } else if cookie_view {
        panel = panel
            .child(
                text("In your browser, copy the cookies.txt export or use Copy as cURL from the Network tab. Files are never read from your browser profile.")
                    .font(type_::LABEL)
                    .color(t.text_secondary)
                    .wrap(),
            )
            .child(
                text("Required cookies: Instagram sessionid, csrftoken, ds_user_id; Messenger xs, c_user, datr.")
                    .font(type_::LABEL)
                    .color(t.text_secondary)
                    .wrap(),
            )
            .child(auth_label("Cookie header, cookies.txt, JSON or cURL", t))
            .child(
                el().key(format!("{}-cookie-shell", platform.as_str()))
                    .w_full()
                    .h(38.0)
                    .px(space::S3)
                    .center_y()
                    .radius(radius::MD)
                    .fill(t.bg)
                    .border(1.0, t.card_border)
                    .child(
                        text_input(&s.auth_input, type_::BODY)
                            .key(format!("{}-cookie-input", platform.as_str()))
                            .w_full()
                            .grow(1.0)
                            .min_w(0.0)
                            .single_line()
                            .secure()
                            .label("Cookie header, cookies.txt, JSON or cURL")
                            .color(t.text)
                            .on_edit(|s: &mut Ui| {
                                s.auth_field_error = None;
                                &mut s.auth_input
                            })
                            .on_submit(|s: &mut Ui, _tx| submit_auth(s)),
                    ),
            )
            .child(auth_field_error(s, AuthField::Cookies))
            .child(meta_submit_button(
                platform,
                "Use cookies",
                t,
                !s.auth_input.text.trim().is_empty() && !cooldown,
            ))
            .child(meta_toggle_button("Use password instead", t));
    } else if state != AuthState::Connected {
        let username = !s.auth_user.text.trim().is_empty();
        let password = !s.auth_input.text.trim().is_empty();
        panel = panel
            .child(auth_label("Username, email or phone", t))
            .child(
                el().key(format!("{}-user-shell", platform.as_str()))
                    .w_full()
                    .h(38.0)
                    .px(space::S3)
                    .center_y()
                    .radius(radius::MD)
                    .fill(t.bg)
                    .border(1.0, t.card_border)
                    .child(
                        text_input(&s.auth_user, type_::BODY)
                            .key(format!("{}-user-input", platform.as_str()))
                            .w_full()
                            .grow(1.0)
                            .min_w(0.0)
                            .single_line()
                            .label("Username, email or phone")
                            .placeholder("Username, email or phone", t.text_secondary)
                            .color(t.text)
                            .on_edit(|s: &mut Ui| {
                                s.auth_field_error = None;
                                &mut s.auth_user
                            })
                            .on_submit(|s: &mut Ui, _tx| submit_auth(s)),
                    ),
            )
            .child(auth_field_error(s, AuthField::Username))
            .child(auth_label("Password", t))
            .child(
                row()
                    .key(format!("{}-password-shell", platform.as_str()))
                    .w_full()
                    .h(38.0)
                    .px(space::S3)
                    .gap(space::S2)
                    .center_y()
                    .radius(radius::MD)
                    .fill(t.bg)
                    .border(1.0, t.card_border)
                    .child(
                        text_input(&s.auth_input, type_::BODY)
                            .key(format!("{}-password-input", platform.as_str()))
                            .w_full()
                            .grow(1.0)
                            .min_w(0.0)
                            .single_line()
                            .secure()
                            .revealed(s.auth_reveal_password)
                            .label("Password")
                            .placeholder("Password", t.text_secondary)
                            .color(t.text)
                            .on_edit(|s: &mut Ui| {
                                s.auth_field_error = None;
                                &mut s.auth_input
                            })
                            .on_submit(|s: &mut Ui, _tx| submit_auth(s)),
                    )
                    .child(
                        row()
                            .key(format!("{}-password-reveal", platform.as_str()))
                            .role("button")
                            .label(if s.auth_reveal_password {
                                "Hide password"
                            } else {
                                "Show password"
                            })
                            .h(24.0)
                            .px(8.0)
                            .center()
                            .radius(radius::MD)
                            .hover(t.hover)
                            .on_press(|s: &mut Ui| s.auth_reveal_password = !s.auth_reveal_password)
                            .child(
                                text(if s.auth_reveal_password {
                                    "Hide"
                                } else {
                                    "Show"
                                })
                                .font(TextStyle::new(10.0, 600.0))
                                .color(t.text_secondary),
                            ),
                    ),
            )
            .child(auth_field_error(s, AuthField::Password))
            .child(meta_submit_button(
                platform,
                "Sign in",
                t,
                username && password && provider_sidecar::meta_start_allowed(state) && !cooldown,
            ))
            .child(meta_toggle_button("Use cookies instead", t));
    }
    col()
        .key("chat")
        .h_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .fill(t.bg.alpha(0.25))
        .child(
            row()
                .key("auth-header")
                .w_full()
                .h(58.0)
                .px(16.0)
                .center_y()
                .fill(t.card.alpha(0.4))
                .child(text(label).font(type_::TITLE).color(t.text)),
        )
        .child(el().w_full().h(1.0).fill(t.separator))
        .child(col().w_full().grow(1.0).center().child(panel))
}

fn meta_submit_button(platform: Platform, label: &'static str, t: Theme, enabled: bool) -> El {
    let mut button = row()
        .key(format!("{}-auth-submit", platform.as_str()))
        .role("button")
        .label(label)
        .h(38.0)
        .center()
        .radius(radius::MD)
        .fill(if enabled {
            tok::accent(0, true)
        } else {
            t.control_off
        });
    if enabled {
        button = button.hover(t.hover).on_press(submit_auth);
    }
    button.child(text(label).font(type_::LABEL).color(if enabled {
        rune::Color::WHITE
    } else {
        t.text_secondary
    }))
}

fn meta_toggle_button(label: &'static str, t: Theme) -> El {
    row()
        .key("meta-auth-toggle")
        .role("button")
        .label(label)
        .h(30.0)
        .center()
        .radius(radius::MD)
        .fill(t.card)
        .hover(t.hover)
        .on_press(|s: &mut Ui| {
            s.auth_cookie_mode = !s.auth_cookie_mode;
            s.auth_detail = None;
            clear_auth_secrets(s);
        })
        .child(text(label).font(type_::LABEL).color(t.text_secondary))
}

pub(crate) fn slack_auth_area(s: &Ui, t: Theme) -> El {
    let state = s.app.auth_state(Platform::Slack);
    let (title, hint) = match state {
        AuthState::Error => (
            "Slack sign-in error",
            s.auth_error
                .as_deref()
                .unwrap_or("Slack could not sign in. Try again."),
        ),
        AuthState::Disconnected => (
            "Sign in to Slack",
            s.slack_auth_detail.as_deref().unwrap_or(
                "One click. ChatMux opens your browser, then returns here with your token.",
            ),
        ),
        _ => (
            "Slack",
            s.slack_auth_detail
                .as_deref()
                .unwrap_or("Waiting for Slack."),
        ),
    };
    col()
        .key("chat")
        .h_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .fill(t.bg.alpha(0.25))
        .child(
            row()
                .key("auth-header")
                .w_full()
                .h(58.0)
                .px(16.0)
                .center_y()
                .fill(t.card.alpha(0.4))
                .child(text("Slack").font(type_::TITLE).color(t.text)),
        )
        .child(el().w_full().h(1.0).fill(t.separator))
        .child(
            col().w_full().grow(1.0).center().child(
                col()
                    .key("slack-auth-panel")
                    .w(440.0)
                    .padding(16.0)
                    .gap(space::S3)
                    .radius(radius::LG)
                    .fill(t.card)
                    .border(1.0, t.card_border)
                    .child(text(title.to_owned()).font(type_::TITLE).color(t.text))
                    .child(
                        text(hint.to_owned())
                            .font(type_::LABEL)
                            .color(t.text_secondary)
                            .wrap(),
                    )
                    .child(
                        row()
                            .key("slack-auth-sign-in")
                            .role("button")
                            .label("Sign in with Slack")
                            .h(38.0)
                            .center()
                            .radius(radius::MD)
                            .fill(tok::accent(0, true))
                            .hover(t.hover)
                            .on_press(sign_in_slack)
                            .child(
                                text("Sign in with Slack")
                                    .font(type_::LABEL)
                                    .color(rune::Color::WHITE),
                            ),
                    ),
            ),
        )
}

fn qr_grid(code: &QrCode) -> El {
    let size = code.size();
    let mut grid = col()
        .key("wa-qr")
        .gap(0.0)
        .padding(10.0)
        .radius(radius::MD)
        .fill(rune::Color::WHITE);
    for y in 0..size {
        let mut line = row().gap(0.0);
        for x in 0..size {
            let dark = code.get_module(x, y);
            line = line.child(el().size(4.0, 4.0).fill(if dark {
                rune::Color::BLACK
            } else {
                rune::Color::WHITE
            }));
        }
        grid = grid.child(line);
    }
    grid
}

pub(crate) fn telegram_auth_area(s: &Ui, t: Theme) -> El {
    let state = s.app.auth_state(Platform::Telegram);
    let (title, hint) = auth_copy(state);
    let hint = if state == AuthState::Error {
        s.auth_error.as_deref().unwrap_or(hint)
    } else {
        hint
    };
    let field = auth_field_label(state);
    let submitting = state == AuthState::Submitting;
    let can_submit = !submitting
        && !matches!(
            state,
            AuthState::Connected
                | AuthState::WaitingForQr
                | AuthState::WaitingForUsername
                | AuthState::WaitingForCookies
        )
        && !s.auth_input.text.trim().is_empty();
    let mut input = text_input(&s.auth_input, type_::BODY)
        .key("auth-input")
        .w_full()
        .grow(1.0)
        .min_w(0.0)
        .single_line()
        .label(field)
        .placeholder(field, t.text_secondary)
        .color(t.text)
        .on_edit(|s: &mut Ui| {
            s.auth_field_error = None;
            &mut s.auth_input
        })
        .on_submit(|s: &mut Ui, _tx| submit_auth(s));
    if state == AuthState::WaitingForPassword {
        input = input.secure().revealed(s.auth_reveal_password);
    }
    col()
        .key("chat")
        .h_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .fill(t.bg.alpha(0.25))
        .child(
            row()
                .key("auth-header")
                .w_full()
                .h(58.0)
                .px(16.0)
                .center_y()
                .fill(t.card.alpha(0.4))
                .child(text("Telegram").font(type_::TITLE).color(t.text)),
        )
        .child(el().w_full().h(1.0).fill(t.separator))
        .child(
            col().w_full().grow(1.0).center().child(
                col()
                    .key("auth-panel")
                    .w(460.0)
                    .padding(20.0)
                    .gap(space::S3)
                    .radius(radius::LG)
                    .fill(t.card)
                    .border(1.0, t.card_border)
                    .child(
                        row()
                            .w_full()
                            .gap(space::S2)
                            .center_y()
                            .child(platform_mark(Platform::Telegram))
                            .child(
                                text(title.to_owned())
                                    .font(type_::TITLE)
                                    .color(t.text)
                                    .grow(1.0)
                                    .min_w(0.0),
                            ),
                    )
                    .child(
                        text(hint.to_owned())
                            .font(type_::LABEL)
                            .color(t.text_secondary)
                            .wrap(),
                    )
                    .child(auth_label(field, t))
                    .child(
                        el().key("auth-input-shell")
                            .w_full()
                            .h(38.0)
                            .px(space::S3)
                            .center_y()
                            .radius(radius::MD)
                            .fill(t.bg)
                            .border(1.0, t.card_border)
                            .child(input),
                    )
                    .child(if submitting {
                        row().gap(space::S2).center_y().child(spinner(t)).child(
                            text("Signing in…")
                                .font(type_::LABEL)
                                .color(t.text_secondary),
                        )
                    } else {
                        let mut button = row()
                            .key("auth-submit")
                            .role("button")
                            .label("Continue")
                            .h(38.0)
                            .center()
                            .radius(radius::MD)
                            .fill(if can_submit {
                                tok::accent(0, true)
                            } else {
                                t.control_off
                            });
                        if can_submit {
                            button = button.hover(t.hover).on_press(submit_auth);
                        }
                        button.child(text("Continue").font(type_::LABEL).color(if can_submit {
                            rune::Color::WHITE
                        } else {
                            t.text_secondary
                        }))
                    }),
            ),
        )
}

fn auth_copy(state: AuthState) -> (&'static str, &'static str) {
    match state {
        AuthState::WaitingForPhone => (
            "Sign in to Telegram",
            "Enter the phone number in international format, e.g. +15551234567.",
        ),
        AuthState::WaitingForCode => (
            "Enter the login code",
            "Enter the 6-digit code Telegram sent to your other devices or by SMS.",
        ),
        AuthState::WaitingForPassword => (
            "Two-factor password",
            "This account has 2FA enabled. Enter the cloud password.",
        ),
        // Baked builds target end users: never mention api_id/api_hash here.
        AuthState::Error if provider_telegram::has_baked_credentials() => (
            "Telegram sign-in error",
            "Telegram could not sign in. Check your connection, then enter your phone number.",
        ),
        AuthState::Error => (
            "Telegram sign-in error",
            "This build has no Telegram app credentials. The developer sets CHATZ_TG_API_ID and CHATZ_TG_API_HASH when building.",
        ),
        AuthState::Disconnected => (
            "Telegram disconnected",
            "Enter your phone number to reconnect.",
        ),
        AuthState::WaitingForQr | AuthState::WaitingForUsername | AuthState::Connected => {
            ("Telegram", "Not waiting for auth input.")
        }
        AuthState::Submitting => ("Signing in", "Finishing Telegram sign-in…"),
        AuthState::WaitingForCookies => ("Instagram", "Paste session cookies."),
    }
}

fn auth_field_label(state: AuthState) -> &'static str {
    match state {
        AuthState::WaitingForPhone | AuthState::Error | AuthState::Disconnected => "Phone",
        AuthState::WaitingForCode => "Login code",
        AuthState::WaitingForPassword => "Password",
        AuthState::WaitingForQr
        | AuthState::WaitingForUsername
        | AuthState::WaitingForCookies
        | AuthState::Submitting
        | AuthState::Connected => "Input",
    }
}

fn submit_auth(s: &mut Ui) {
    let mut body = s.auth_input.text.trim().to_owned();
    if matches!(s.active, Platform::Instagram | Platform::Messenger) {
        let platform = s.active;
        let state = s.app.auth_state(platform);
        let unsupported = state == AuthState::Error
            && s.auth_detail
                .as_deref()
                .is_some_and(|detail| detail == "unsupported");
        let cookie_mode =
            s.auth_cookie_mode || state == AuthState::WaitingForCookies || unsupported;
        // T-34: validation errors appear only after a submit attempt, next to
        // the field that still needs input.
        if state == AuthState::WaitingForCode {
            if body.is_empty() {
                s.auth_field_error = Some((AuthField::Code, "Enter the 6-digit code."));
                return;
            }
        } else if cookie_mode {
            if body.is_empty() {
                s.auth_field_error = Some((AuthField::Cookies, "Paste the cookie values."));
                return;
            }
        } else {
            if s.auth_user.text.trim().is_empty() {
                s.auth_field_error =
                    Some((AuthField::Username, "Enter your username, email or phone."));
                return;
            }
            if body.is_empty() {
                s.auth_field_error = Some((AuthField::Password, "Enter your password."));
                return;
            }
        }
        // In-flight login/challenge states reject a new login_start. Code and
        // cookie submits are separate actions and stay allowed.
        if !matches!(
            state,
            AuthState::WaitingForCode | AuthState::WaitingForCookies
        ) && !provider_sidecar::meta_start_allowed(state)
        {
            return;
        }
        if let Some(until) = s.meta_cooldown.get(&platform).copied()
            && !provider_sidecar::meta_retry_allowed(now_ms(), until)
        {
            let seconds = until.saturating_sub(now_ms()).saturating_add(999) / 1000;
            s.auth_detail = Some(format!("rate_limited:{seconds}"));
            return;
        }
        if platform == Platform::Instagram && s.instagram.is_none() {
            ensure_instagram(s);
        }
        if platform == Platform::Messenger && s.messenger.is_none() {
            ensure_messenger(s);
        }
        let outcome = match (platform, state) {
            (Platform::Instagram, AuthState::WaitingForCode) => s
                .instagram
                .as_ref()
                .map(|provider| provider.login_code(&body)),
            (Platform::Messenger, AuthState::WaitingForCode) => s
                .messenger
                .as_ref()
                .map(|provider| provider.login_code(&body)),
            (Platform::Instagram, _) if cookie_mode => s
                .instagram
                .as_ref()
                .map(|provider| provider.login_cookies(&body)),
            (Platform::Messenger, _) if cookie_mode => s
                .messenger
                .as_ref()
                .map(|provider| provider.login_cookies(&body)),
            (Platform::Instagram, _) => {
                let username = s.auth_user.text.trim().to_owned();
                s.instagram
                    .as_ref()
                    .map(|provider| provider.login_start(&username, &body))
            }
            (Platform::Messenger, _) => {
                let username = s.auth_user.text.trim().to_owned();
                s.messenger
                    .as_ref()
                    .map(|provider| provider.login_start(&username, &body))
            }
            (_, _) => None,
        };
        if let Some(Err(error)) = outcome {
            send_auth_error(s, platform, &error.to_string());
        }
        body.zeroize();
        // T-34: a submitted secret never stays in UI state.
        clear_auth_secrets(s);
        s.auth_detail = None;
        return;
    }
    if s.telegram.is_none() {
        return;
    }
    if body.is_empty() {
        return;
    }
    let input = match s.app.auth_state(Platform::Telegram) {
        AuthState::WaitingForPhone | AuthState::Error => AuthInput::Phone(body),
        AuthState::WaitingForCode => AuthInput::Code(body),
        AuthState::WaitingForPassword => AuthInput::Password(body),
        AuthState::Disconnected
        | AuthState::WaitingForQr
        | AuthState::WaitingForUsername
        | AuthState::WaitingForCookies
        | AuthState::Submitting
        | AuthState::Connected => return,
    };
    // One mutation path: next_auth lives in chat-core and mirrors the Bend law.
    s.app.reduce(AppAction::AuthInput {
        platform: Platform::Telegram,
        input: input.clone(),
    });
    if let Some(telegram) = s.telegram.as_ref() {
        let _ = telegram.send_auth_input(input);
    }
    clear_auth_secrets(s);
}
