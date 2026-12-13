//! System tray icon, desktop notifications, and unread badge publishing.

use chat_core::{
    AppState, MessageContent, Settings, UnifiedMessage, burst_individual, burst_summary,
    toast_body, toast_preview,
};
use rune::{Taskbar, Tray, TrayEvent, TrayIcon, TrayItem, TraySpec, WindowHandle};

use crate::{Ui, app_spec, now_ms, quit_flush};

/// Runs the real app on this machine's window server.
///
/// Closing the window keeps the process alive and hides to the tray; Quit from
/// the tray (or the menu) ends the loop, which drops the supervisors so the
/// sidecar's job object kills it (BLUEPRINT 8C).
pub fn run() {
    let app = rune::App::new(app_spec())
        .keep_running()
        // T-29 + T-36: quitting writes the composer's draft book, then
        // flushes the batched writer with held jobs drained.
        .on_quit(quit_flush)
        .on_close(|s: &mut Ui, _tx| {
            if let Some(window) = s.window.as_ref() {
                window.hide();
            }
        });
    let app_handle = app.handle();
    let ready = app_handle.clone();
    let app = app.on_ready(move |window: &WindowHandle| {
        let owned = window.clone();
        ready.update(move |s, _| {
            s.window = Some(owned.clone());
            // Settings: "start minimized to tray" hides before the first paint.
            if s.settings.start_minimized {
                owned.hide();
            }
        });
        let tray_handle = app_handle.clone();
        ready.update(move |s, _| {
            if s.tray.is_none() {
                // ponytail: macOS has no tray in this rune revision; the app
                // still runs, with close-to-tray behaving as hide.
                match make_tray(tray_handle.clone()) {
                    Ok(tray) => {
                        let total = s.app.total_unread(now_ms());
                        s.last_unread = total;
                        tray.set_tooltip(unread_tooltip(total));
                        publish_badge(s.window.as_ref(), total);
                        s.tray = Some(tray);
                    }
                    Err(error) => eprintln!("chatmux: tray unavailable: {error}"),
                }
            }
        });
    });
    app.run();
}

/// Builds the system tray: primary click and "Show" reopen, "Quit" exits.
pub(crate) fn make_tray(handle: rune::AppHandle<Ui>) -> Result<Tray, rune::TrayError> {
    let spec = TraySpec::new("chatmux", "ChatMux", tray_icon())
        .tooltip("ChatMux")
        .menu(vec![
            TrayItem::action("show", "Show ChatMux"),
            TrayItem::action("quit", "Quit ChatMux"),
        ]);
    Tray::new(spec, move |event| match event {
        TrayEvent::Activate { .. } => {
            handle.show();
            handle.focus();
        }
        TrayEvent::Menu(id) => match id.as_str() {
            "show" => {
                handle.show();
                handle.focus();
            }
            "quit" => handle.quit(),
            _ => {}
        },
        _ => {}
    })
}

/// A small opaque disc, built in-process so no asset pipeline is needed.
pub(crate) fn tray_icon() -> TrayIcon {
    const SIZE: u32 = 16;
    let mut pixels = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    let center = (SIZE as i32 - 1) / 2;
    for y in 0..SIZE as i32 {
        for x in 0..SIZE as i32 {
            let dx = x - center;
            let dy = y - center;
            let inside = dx * dx + dy * dy <= 49;
            let (r, g, b, a) = if inside {
                (82_u8, 156_u8, 255_u8, 255_u8)
            } else {
                (0, 0, 0, 0)
            };
            pixels.extend_from_slice(&[r, g, b, a]);
        }
    }
    TrayIcon::rgba(SIZE, SIZE, pixels)
}

/// Shows at most `INDIVIDUAL_TOASTS` individual toasts and collapses the rest
/// into one summary, so a poll produces `TOAST_BUDGET` toasts at most.
pub(crate) fn show_notifications(app: &AppState, settings: Settings, messages: &[UnifiedMessage]) {
    let mut shown = 0_usize;
    for (index, message) in messages.iter().enumerate() {
        if burst_individual(index) {
            notify_incoming(app, settings, message);
            shown = shown.saturating_add(1);
        }
    }
    if burst_summary(messages.len()) {
        notify_summary(messages.len().saturating_sub(shown));
    }
}

/// Pushes the summed unread count to the tray tooltip and the taskbar badge.
/// Runs on the UI thread, only when the number changed.
pub(crate) fn publish_unread(s: &mut Ui) {
    let total = s.app.total_unread(now_ms());
    if total == s.last_unread {
        return;
    }
    s.last_unread = total;
    if let Some(tray) = s.tray.as_ref() {
        tray.set_tooltip(unread_tooltip(total));
    }
    publish_badge(s.window.as_ref(), total);
}

pub(crate) fn unread_tooltip(total: u32) -> String {
    if total == 0 {
        String::from("ChatMux")
    } else {
        format!("ChatMux - {total} unread")
    }
}

pub(crate) fn publish_badge(window: Option<&WindowHandle>, total: u32) {
    if let Some(window) = window {
        window.set_taskbar(Taskbar::new().badge(total, format!("{total} unread messages")));
    }
}

/// Shows one native toast for a message the gate already allowed. Failures are
/// visible on the console but never log message bodies.
fn notify_incoming(app: &AppState, settings: Settings, message: &UnifiedMessage) {
    let sender = app
        .rooms()
        .find(|room| {
            room.platform == message.platform() && room.id.as_str() == message.room_id().as_str()
        })
        .map_or_else(|| message.room_id().to_string(), |room| room.name.clone());
    let body = match message.content() {
        MessageContent::Text(text) => text.clone(),
        MessageContent::Image { .. } => String::from("[image]"),
        MessageContent::File { name, .. } => format!("[file {name}]"),
        MessageContent::Sticker { .. } => String::from("[sticker]"),
        MessageContent::Voice { .. } => String::from("[voice message]"),
        MessageContent::Unsupported => String::from("New message"),
    };
    // Only the sender and a stripped, capped preview ever reach the toast.
    let sender = toast_preview(&sender);
    let body = toast_preview(&body);
    // Settings: previews off keeps the sender and sends an empty body.
    let body = toast_body(settings.previews, &body);
    if let Err(error) = notify_rust::Notification::new()
        .appname("ChatMux")
        .summary(&sender)
        .body(body)
        .show()
    {
        eprintln!("chatmux: notification failed: {error}");
    }
}

/// One toast for everything a burst collapsed.
fn notify_summary(count: usize) {
    if count == 0 {
        return;
    }
    let body = format!("{count} new messages");
    if let Err(error) = notify_rust::Notification::new()
        .appname("ChatMux")
        .summary("ChatMux")
        .body(&body)
        .show()
    {
        eprintln!("chatmux: notification failed: {error}");
    }
}
