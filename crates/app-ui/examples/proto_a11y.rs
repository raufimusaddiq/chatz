//! T-44 prototype gallery: the keyboard walkthrough. Roving focus over a room
//! list, the focus-visible ring from the kit's tokens, a trapped modal that
//! returns focus to its trigger, the skip-to-composer shortcut, accessible
//! row names and text zoom — all built on [`app_ui::design::a11y`].
//!
//! - `cargo run -p app-ui --example proto_a11y` — windowed, try it live
//!   (Tab into the list, arrows rove, Escape closes the dialog).
//! - `cargo run -p app-ui --example proto_a11y -- --snap-all` — headless:
//!   layout check plus PNGs into `target/ux/`, one child process per shot
//!   (the ui_smoke approach). Scenes: focus, modal, zoom, contrast.

use std::path::Path;
use std::process::{Command, ExitCode};

use app_ui::design::a11y::{
    RING_OFFSET, RING_WIDTH, clamp_zoom, focus_overlay, high_contrast, is_skip_composer,
    list_row, ring_color, roving_list, roving_target, row_label, scaled_font,
};
use app_ui::design::icons::Icon;
use chat_core::compact_badge_label;
use rune::tok::{space, type_};
use rune::{
    App, AppSpec, Color, Cx, El, Env, KeyEvent, LiveRegion, TextEdit, Tx, col, row, text,
    text_input,
};
use rune_kit::{Button, IconButton, Kit, root};

/// One seeded room: the gallery's stand-in for a real `UnifiedRoom`.
#[derive(Debug)]
struct Room {
    name: &'static str,
    platform: &'static str,
    unread: u32,
    preview: Option<&'static str>,
}

/// The seeded list, richest first (the screenshots open on it).
const ROOMS: &[Room] = &[
    Room { name: "Family", platform: "WhatsApp", unread: 2, preview: Some("See you at 8?") },
    Room { name: "Daily News", platform: "Telegram", unread: 1250, preview: Some("Today's headlines") },
    Room { name: "Design team", platform: "Slack", unread: 0, preview: Some("ships tonight") },
    Room { name: "Anna K", platform: "Telegram", unread: 7, preview: None },
    Room { name: "Support", platform: "Instagram", unread: 0, preview: None },
];

/// The modal trigger's key: focus returns here when the dialog closes.
const MODAL_TRIGGER: &str = "open-modal";
/// The composer card's key: the skip shortcut focuses it.
const COMPOSER: &str = "composer";
/// Row height and list viewport the page jump is sized from (rune-kit's
/// `page_size` takes both).
const ROW_H: f32 = 50.0;
const LIST_VIEWPORT: f32 = 300.0;

/// The gallery's state: the roving cursor, the dialog, the text zoom and the
/// composer's text.
struct Gallery {
    cursor: usize,
    modal_open: bool,
    zoom: u16,
    composer: TextEdit,
}

impl std::fmt::Debug for Gallery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gallery")
            .field("cursor", &self.cursor)
            .field("modal_open", &self.modal_open)
            .field("zoom", &self.zoom)
            .finish_non_exhaustive()
    }
}

fn init() -> Gallery {
    Gallery { cursor: 1, modal_open: false, zoom: 100, composer: TextEdit::new("") }
}

fn row_key(i: usize) -> String {
    format!("room-row-{i}")
}

/// The platform chip icon for a seeded room, or None for an unknown name.
fn platform_icon(name: &str) -> Option<Icon> {
    match name {
        "WhatsApp" => Some(Icon::WhatsApp),
        "Telegram" => Some(Icon::Telegram),
        "Slack" => Some(Icon::Slack),
        "Instagram" => Some(Icon::Instagram),
        "Messenger" => Some(Icon::Messenger),
        _ => None,
    }
}

/// Keys: while the dialog is open it traps them; otherwise Ctrl/Cmd+Enter
/// skips to the composer and the list keys move the roving cursor (announcing
/// the row it lands on) and focus it.
fn on_key(s: &mut Gallery, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if s.modal_open {
        return false;
    }
    if is_skip_composer(&ev.key, &ev.mods) {
        tx.focus(COMPOSER, true);
        return true;
    }
    let Some(target) = roving_target(Some(s.cursor), ev, ROOMS.len(), LIST_VIEWPORT, ROW_H) else {
        return false;
    };
    s.cursor = target;
    if let Some(room) = ROOMS.get(target) {
        tx.focus(row_key(target), true);
        tx.announce(row_label(room.name, room.platform, room.unread, room.preview), LiveRegion::Polite);
    }
    true
}

/// The room list: one roving focus group; the cursor row paints the
/// focus-visible ring and fill (the walkthrough's exhibit), every row carries
/// its accessible name and place in the set, and a press moves the cursor.
fn room_list(s: &Gallery, kit: &Kit, ring: Color) -> El {
    let body = scaled_font(kit.ty.body, s.zoom);
    let small = scaled_font(kit.ty.small, s.zoom);
    let mut list = col().key("room-list").gap(2.0).w_full();
    for (i, room) in ROOMS.iter().enumerate() {
        let cursor = i == s.cursor;
        let label = row_label(room.name, room.platform, room.unread, room.preview);
        let mut content = col().gap(2.0).w_full();
        let mut head = row().gap(space::S1).center_y();
        if let Some(icon) = platform_icon(room.platform) {
            head = head.child(icon.element(16.0, kit.c.icon_muted));
        }
        head = head
            .child(text(room.name).font(body).color(kit.c.text_base))
            .child(text(room.platform).font(small).color(kit.c.text_muted));
        if room.unread > 0 {
            head = head.child(text(compact_badge_label(room.unread)).font(small).color(kit.c.text_accent));
        }
        content = content.child(head);
        if let Some(preview) = room.preview {
            content = content.child(text(preview).font(small).color(kit.c.text_muted));
        }
        let row_el = list_row(
            row()
                .key(row_key(i))
                .gap(space::S2)
                .center_y()
                .px(space::S2)
                .py(space::S2)
                .w_full()
                .child(content),
            label.clone(),
            i + 1,
            ROOMS.len(),
            cursor,
        );
        let row_el = if cursor {
            row_el.fill(kit.c.layer_02).outline(RING_WIDTH, RING_OFFSET, ring)
        } else {
            row_el.hover(kit.c.layer_01)
        };
        let row_el = row_el.on_press_tx(move |st: &mut Gallery, tx: &mut Tx| {
            st.cursor = i;
            tx.announce(label.clone(), LiveRegion::Polite);
        });
        list = list.child(row_el);
    }
    roving_list(list)
}

/// The controls card: icon buttons with accessible names and shortcut hints,
/// the modal trigger, and the text-zoom buttons.
fn controls(s: &Gallery, kit: &Kit, contrast: bool) -> El {
    let icon_button = |icon: Icon, label: &'static str, shortcut: &'static str| {
        IconButton::new(icon.glyph())
            .label(label)
            .shortcut(shortcut)
            .on_press(|_: &mut Gallery| {})
            .build(kit)
    };
    let zoom_button = |pct: u16| {
        Button::new(format!("{pct}%"))
            .on_press(move |st: &mut Gallery| st.zoom = pct)
            .build(kit)
    };
    let open_dialog = Button::new("Open dialog")
        .on_press(|st: &mut Gallery| st.modal_open = true)
        .build(kit)
        .key(MODAL_TRIGGER);
    col()
        .key("a11y-controls")
        .gap(space::S3)
        .px(space::S3)
        .py(space::S3)
        .radius(kit.radius.md)
        .fill(kit.c.layer_01)
        .border(1.0, kit.c.border_base)
        .items_start()
        .child(text("Controls").font(scaled_font(kit.ty.ui_medium, s.zoom)).color(kit.c.text_base))
        .child(
            row()
                .gap(space::S2)
                .child(icon_button(Icon::Search, "Search", "ctrl+f"))
                .child(icon_button(Icon::Mute, "Mute room", "ctrl+shift+m"))
                .child(icon_button(Icon::Settings, "Settings", "ctrl+,")),
        )
        .child(open_dialog)
        .child(text("Text size").font(scaled_font(kit.ty.small, s.zoom)).color(kit.c.text_muted))
        .child(row().gap(space::S2).child(zoom_button(90)).child(zoom_button(100)).child(zoom_button(150)))
        .child(
            text(format!(
                "Sample text at {}% — row labels scale with the zoom",
                clamp_zoom(s.zoom)
            ))
            .font(scaled_font(kit.ty.body, s.zoom))
            .color(kit.c.text_base),
        )
        .child(
            text(format!("Focus ring: {RING_WIDTH} pt at +{RING_OFFSET} pt")).font(kit.ty.small).color(kit.c.text_muted),
        )
        .child(a11y_status(kit, contrast))
}

/// The high-contrast status line: role `status`, so a reader hears the flip.
fn a11y_status(kit: &Kit, contrast: bool) -> El {
    text(if contrast { "High contrast: on" } else { "High contrast: off" })
        .font(kit.ty.small)
        .color(kit.c.text_muted)
        .role("status")
}

/// The composer card: the skip shortcut's target, with its hint read aloud.
fn composer(s: &Gallery, kit: &Kit) -> El {
    col()
        .key(COMPOSER)
        .gap(space::S2)
        .px(space::S3)
        .py(space::S2)
        .radius(kit.radius.md)
        .fill(kit.c.layer_01)
        .border(1.0, kit.c.border_base)
        .shortcut_hint("Ctrl+Enter")
        .description("Message box — press Ctrl+Enter to jump here")
        .child(text("Message").font(kit.ty.small).color(kit.c.text_muted))
        .child(text_input(&s.composer, scaled_font(kit.ty.body, s.zoom)))
        .child(
            row()
                .justify_end()
                .child(
                    IconButton::new(Icon::Send.glyph())
                        .label("Send")
                        .shortcut("ctrl+enter")
                        .on_press(|_: &mut Gallery| {})
                        .build(kit),
                ),
        )
}

/// The trapped dialog: a scrim over the gallery, a card that takes focus,
/// Escape and outside presses dismiss it, and Cancel returns focus to the
/// trigger that opened it.
fn modal_layer(kit: &Kit) -> El {
    let card = col()
        .key("modal-card")
        .role("dialog")
        .label("Clear history?")
        .gap(space::S2)
        .px(space::S3)
        .py(space::S3)
        .radius(kit.radius.lg)
        .fill(kit.c.layer_01)
        .border(1.0, kit.c.border_base)
        .child(text("Clear history?").font(kit.ty.body_medium).color(kit.c.text_base))
        .child(
            text("Removes the downloaded messages for this room. They come back on the next sync.")
                .font(kit.ty.small)
                .color(kit.c.text_muted),
        )
        .child(
            row()
                .justify_end()
                .child(
                    Button::new("Cancel")
                        .on_press_tx(|st: &mut Gallery, tx: &mut Tx| {
                            st.modal_open = false;
                            focus_overlay(false, MODAL_TRIGGER, tx);
                        })
                        .build(kit)
                        .autofocus(),
                ),
        );
    col()
        .key("modal-layer")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(kit.c.scrim)
        .center()
        .child(card)
        .modal_tx(true, |st: &mut Gallery, tx: &mut Tx| {
            st.modal_open = false;
            focus_overlay(false, MODAL_TRIGGER, tx);
        })
}

fn view(s: &Gallery, cx: &mut Cx<Gallery>) -> El {
    // T-37's theme (merged): the OS accent seeds the kit, and the focus ring
    // is the theme's `Roles::focus_ring`.
    let dark = cx.system_dark();
    let kit = app_ui::design::theme::kit(dark, cx.accent());
    let roles = app_ui::design::theme::Roles::of(&kit);
    let ring = ring_color(cx, &roles);
    let title = scaled_font(type_::TITLE, s.zoom);
    let base = col()
        .key("a11y-gallery")
        .w_full()
        .h_full()
        .fill(kit.c.page)
        .gap(space::S3)
        .px(space::S6)
        .py(space::S3)
        .child(
            row()
                .gap(space::S2)
                .center_y()
                .child(text("ChatMux keyboard walkthrough").font(title).color(kit.c.text_base))
                .child(text("Tab into the list; Up/Down rove, Home/End jump").font(kit.ty.small).color(kit.c.text_muted)),
        )
        .child(
            row()
                .gap(space::S3)
                .equal_columns(2)
                .child(
                    col()
                        .key("a11y-rooms")
                        .w_full()
                        .gap(space::S2)
                        .px(space::S3)
                        .py(space::S3)
                        .radius(kit.radius.md)
                        .fill(kit.c.layer_01)
                        .border(1.0, kit.c.border_base)
                        .items_start()
                        .child(text("Rooms").font(scaled_font(kit.ty.ui_medium, s.zoom)).color(kit.c.text_base))
                        .child(room_list(s, &kit, ring)),
                )
                .child(controls(s, &kit, high_contrast(cx))),
        )
        .child(composer(s, &kit));
    let overlays: Vec<El> = if s.modal_open { vec![modal_layer(&kit)] } else { Vec::new() };
    root(base, overlays)
}

fn spec() -> AppSpec<Gallery> {
    AppSpec {
        scenes: &[
            ("focus", |s: &mut Gallery| {
                s.cursor = 1;
                s.modal_open = false;
                s.zoom = 100;
            }),
            ("modal", |s: &mut Gallery| {
                s.modal_open = true;
            }),
            ("zoom", |s: &mut Gallery| {
                s.zoom = 150;
            }),
            ("contrast", |s: &mut Gallery| {
                s.cursor = 1;
            }),
        ],
        on_key: Some(on_key),
        ..AppSpec::new("ChatMux a11y", (1440.0, 900.0), init, view)
    }
}

// ---------------------------------------------------------------------------
// Snapshots
// ---------------------------------------------------------------------------

/// One shot: a scene, a theme, a size and an optional contrast preset.
#[derive(Debug)]
struct Shot {
    scene: &'static str,
    theme: &'static str,
    width: u32,
    height: u32,
    contrast: Option<&'static str>,
}

const SHOTS: &[Shot] = &[
    Shot { scene: "focus", theme: "dark", width: 1440, height: 900, contrast: None },
    Shot { scene: "focus", theme: "light", width: 1440, height: 900, contrast: None },
    Shot { scene: "focus", theme: "dark", width: 1024, height: 640, contrast: None },
    Shot { scene: "focus", theme: "light", width: 1024, height: 640, contrast: None },
    Shot { scene: "modal", theme: "dark", width: 1440, height: 900, contrast: None },
    Shot { scene: "zoom", theme: "light", width: 1440, height: 900, contrast: None },
    Shot { scene: "contrast", theme: "dark", width: 1440, height: 900, contrast: Some("night-sky") },
];

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--snap") {
        return child();
    }
    if args.iter().any(|arg| arg == "--snap-all") {
        return shots();
    }
    App::new(spec()).run();
    ExitCode::SUCCESS
}

/// Child mode: one headless PNG at the size, theme and scene the parent passed.
fn child() -> ExitCode {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let mut parsed = rune::tooling::Args::parse_from(args);
    // 1x keeps the PNGs small and matches the windowed default.
    parsed.scale = Some(1.0);
    rune::tooling::headless(App::new(spec()), parsed);
    ExitCode::SUCCESS
}

/// Parent mode: the layout check, then one child process per shot.
fn shots() -> ExitCode {
    if let Err(reason) = layout_check() {
        eprintln!("proto_a11y: {reason}");
        return ExitCode::FAILURE;
    }
    let Ok(exe) = std::env::current_exe() else {
        eprintln!("proto_a11y: no current exe");
        return ExitCode::FAILURE;
    };
    let dir = Path::new("target").join("ux");
    if std::fs::create_dir_all(&dir).is_err() {
        eprintln!("proto_a11y: cannot create {}", dir.display());
        return ExitCode::FAILURE;
    }
    let mut failed = false;
    for shot in SHOTS {
        let path = dir.join(format!("t44-a11y-{}-{}-{}x{}.png", shot.scene, shot.theme, shot.width, shot.height));
        let mut command = Command::new(&exe);
        command
            .arg("--snap")
            .arg(&path)
            .arg("--size")
            .arg(format!("{}x{}", shot.width, shot.height))
            .arg("--theme")
            .arg(shot.theme)
            .arg("--scene")
            .arg(shot.scene)
            .arg("--scale")
            .arg("1.0");
        if let Some(preset) = shot.contrast {
            command.env("RUNE_CONTRAST", preset);
        }
        match command.status() {
            Ok(status) if status.success() => println!("proto_a11y: wrote {}", path.display()),
            _ => {
                eprintln!("proto_a11y: {} skipped (headless GPU unavailable)", path.display());
                failed = true;
            }
        }
    }
    if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS }
}

/// Every card must lay out with a drawn frame, in both appearances.
fn layout_check() -> Result<(), String> {
    for dark in [true, false] {
        let mut runtime =
            App::new(spec()).headless_runtime((1440.0, 900.0), Env::new(dark, 1.0));
        runtime.frame(0.0);
        runtime.frame(0.0);
        let elements = runtime.elements();
        let drawn = elements
            .iter()
            .filter(|element| element.rect[2] > 0.0 && element.rect[3] > 0.0)
            .count();
        if elements.is_empty() || drawn == 0 {
            return Err(format!("empty frame ({drawn} drawn)"));
        }
        if runtime.find("a11y-gallery").is_none() {
            return Err(String::from("a11y-gallery: gallery did not lay out"));
        }
        for i in 0..ROOMS.len() {
            if runtime.find(&row_key(i)).is_none() {
                return Err(format!("room-row-{i}: missing room row"));
            }
        }
        if runtime.find("a11y-controls").is_none() {
            return Err(String::from("a11y-controls: controls card missing"));
        }
        if runtime.find(COMPOSER).is_none() {
            return Err(String::from("composer: composer card missing"));
        }
    }
    Ok(())
}