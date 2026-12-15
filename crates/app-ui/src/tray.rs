//! System tray icon, desktop notifications, and unread badge publishing.

use chat_core::{
    AppState, FoldRoomKey, MessageContent, Platform, RoomId, Settings, UnifiedMessage,
    burst_individual, burst_summary, toast_body, toast_preview, tray_route_opens_room,
};
use rune::{Taskbar, Titlebar, Tray, TrayEvent, TrayIcon, TrayItem, TraySpec, WindowHandle, WindowOptions};
use rune_kit::shell::TOOLBAR_HEIGHT;

use crate::design::window::{
    DEFAULT_SIZE, MIN_SIZE, WindowGeometry, WorkArea, pick_work_area, restored_geometry,
};
use crate::{Ui, app_data_dir, app_spec, now_ms, quit_flush};

const WINDOW_FILE: &str = "window.json";

/// Runs the real app on this machine's window server.
///
/// Closing the window keeps the process alive and hides to the tray; Quit from
/// the tray (or the menu) ends the loop, which drops the supervisors so the
/// sidecar's job object kills it (BLUEPRINT 8C).
pub fn run() {
    let saved_geometry = WindowGeometry::load(&app_data_dir().join(WINDOW_FILE));
    let app = rune::App::new(app_spec())
        .titlebar(Titlebar::new(TOOLBAR_HEIGHT).traffic_lights(16.0, 25.0))
        .tab_visits_controls(true)
        .window_options(WindowOptions {
            min_size: Some(MIN_SIZE),
            ..WindowOptions::default()
        })
        .maximized(saved_geometry.is_some_and(|geom| geom.maximized))
        .keep_running()
        // T-29 + T-36: quitting writes the composer's draft book, then
        // flushes the batched writer with held jobs drained.
        .on_quit(|s: &mut Ui, tx| {
            save_window_geometry(s);
            quit_flush(s, tx);
        })
        .on_close(|s: &mut Ui, _tx| {
            save_window_geometry(s);
            if let Some(window) = s.window.as_ref() {
                window.hide();
            }
        });
    let app_handle = app.handle();
    register_app_handle(app_handle.clone());
    let ready = app_handle.clone();
    let app = app.on_ready(move |window: &WindowHandle| {
        if let Some(saved) = saved_geometry
            && !saved.maximized
        {
            apply_restored_geometry(window, saved);
        }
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

fn apply_restored_geometry(window: &WindowHandle, saved: WindowGeometry) {
    let Some(placement) = window.placement() else {
        return;
    };
    let scale = if placement.scale > 0.0 {
        placement.scale as f32
    } else {
        1.0
    };
    let work_areas: Vec<WorkArea> = placement
        .display
        .map(|((x, y), (w, h))| {
            vec![WorkArea {
                x: i64::from(x),
                y: i64::from(y),
                width: w,
                height: h,
            }]
        })
        .unwrap_or_default();
    let fallback = WorkArea {
        x: 0,
        y: 0,
        width: (DEFAULT_SIZE.0 * scale) as u32,
        height: (DEFAULT_SIZE.1 * scale) as u32,
    };
    let area = pick_work_area(&saved, &work_areas).unwrap_or(&fallback);
    let min_px = ((MIN_SIZE.0 * scale) as u32, (MIN_SIZE.1 * scale) as u32);
    let default_geom = WindowGeometry {
        x: area.x,
        y: area.y,
        width: (DEFAULT_SIZE.0 * scale) as u32,
        height: (DEFAULT_SIZE.1 * scale) as u32,
        maximized: false,
    };
    let rect = restored_geometry(Some(&saved), area, min_px, &default_geom);
    if let (Ok(x), Ok(y)) = (i32::try_from(rect.x), i32::try_from(rect.y)) {
        window.set_position((x, y));
    }
    if rect.width > 0 && rect.height > 0 {
        window.resize_instant((rect.width as f32 / scale, rect.height as f32 / scale));
    }
}

fn save_window_geometry(s: &Ui) {
    let Some(placement) = s.window.as_ref().and_then(WindowHandle::placement) else {
        return;
    };
    let (pos, size) = placement
        .restore
        .unwrap_or((placement.position, placement.content_size));
    let geom = WindowGeometry {
        x: i64::from(pos.0),
        y: i64::from(pos.1),
        width: size.0,
        height: size.1,
        maximized: placement.maximized,
    };
    if let Err(error) = geom.save(&s.data_dir.join(WINDOW_FILE)) {
        eprintln!("chatmux: window geometry save failed: {error}");
    }
}

/// Item 20: tray/notification activation goes through the same explicit
/// room-opening route as a row click. Only a live bound key opens; a vanished
/// room opens nothing and substitutes nothing. The `tray_route_*` laws are
/// tagged on the chat-core mirror.
pub(crate) fn tray_activate(s: &mut Ui, platform: Platform, room: &RoomId) -> bool {
    let key = FoldRoomKey::new(platform, room.clone());
    let live = crate::room_list::inbox_entries(s)
        .iter()
        .map(|entry| crate::room_list::fold_row_facts(s, entry))
        .find(|facts| facts.key == key);
    let Some(open_key) = tray_route_opens_room(live.as_ref()) else {
        return false;
    };
    crate::conversation::open_room(s, open_key.platform, open_key.room);
    true
}

/// Builds the system tray: primary click and "Show" reopen the previous
/// surface (a focused expanded room if one is open, else Chats); "Quit" exits.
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
            handle.update(|s: &mut Ui, _tx| {
                s.screen = crate::Screen::Main;
            });
        }
        TrayEvent::Menu(id) => match id.as_str() {
            "show" => {
                handle.show();
                handle.focus();
                handle.update(|s: &mut Ui, _tx| {
                    s.screen = crate::Screen::Main;
                });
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

pub(crate) fn show_notifications(
    app: &AppState,
    settings: Settings,
    messages: &[UnifiedMessage],
) {
    let handle = WINDOW_HANDLE.get().cloned();
    show_notifications_with(app, settings, messages, handle.as_ref());
}

fn show_notifications_with(
    app: &AppState,
    settings: Settings,
    messages: &[UnifiedMessage],
    handle: Option<&rune::AppHandle<Ui>>,
) {
    let mut shown = 0_usize;
    for (index, message) in messages.iter().enumerate() {
        if burst_individual(index) {
            notify_incoming(app, settings, message, handle);
            shown = shown.saturating_add(1);
        }
    }
    if burst_summary(messages.len()) {
        notify_summary(messages.len().saturating_sub(shown));
    }
}

static WINDOW_HANDLE: std::sync::OnceLock<rune::AppHandle<Ui>> = std::sync::OnceLock::new();

pub(crate) fn register_app_handle(handle: rune::AppHandle<Ui>) {
    let _ = WINDOW_HANDLE.set(handle);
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
/// visible on the console but never log message bodies. A click routes to the
/// same explicit room-opening route as a tray activation.
fn notify_incoming(
    app: &AppState,
    settings: Settings,
    message: &UnifiedMessage,
    handle: Option<&rune::AppHandle<Ui>>,
) {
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
    let platform = message.platform();
    let room_id = message.room_id().clone();
    let mut notification = notify_rust::Notification::new();
    notification.appname("ChatMux").summary(&sender).body(body);
    if handle.is_some() {
        // The default action id opens the bound room on click.
        notification.action("default", "Open");
    }
    match notification.show() {
        Ok(toast) => {
            if let Some(handle) = handle.cloned() {
                let room_id = room_id.clone();
                std::thread::spawn(move || {
                    toast.wait_for_action(move |action| {
                        if action == "default" || action == "__closed" {
                            handle.show();
                            handle.focus();
                            handle.update(move |s: &mut Ui, _tx| {
                                tray_activate(s, platform, &room_id);
                            });
                        }
                    });
                });
            }
        }
        Err(error) => eprintln!("chatmux: notification failed: {error}"),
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
