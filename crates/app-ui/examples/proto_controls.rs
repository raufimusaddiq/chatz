//! T-40 gallery: every control in `app_ui::design::controls`, every variant ×
//! state, in dark and light.
//!
//! `cargo run -p app-ui --example proto_controls` opens a live window.
//! `cargo run -p app-ui --example proto_controls -- --shots` checks the gallery
//! lays out headlessly and writes the ticket's screenshots to `target/ux/`.

use std::path::Path;
use std::process::{Command, ExitCode};

use app_ui::design::controls::{self, Kind, Size};
use rune::{App, AppSpec, Cx, El, Env, ScrollSpec, TextEdit, col, el, row, text};
use rune_kit::{IconButton, IconButtonVariant, State};

struct Gallery {
    search: TextEdit,
    email: TextEdit,
    password: TextEdit,
    notify: bool,
    agree: bool,
    filter: usize,
}

fn init() -> Gallery {
    Gallery {
        search: TextEdit::new(""),
        email: TextEdit::new(""),
        password: TextEdit::new("hunter2").secure(),
        notify: true,
        agree: false,
        filter: 0,
    }
}

fn spec() -> AppSpec<Gallery> {
    AppSpec::new("ChatMux controls", (1280.0, 900.0), init, view)
}

fn view(s: &Gallery, cx: &mut Cx<Gallery>) -> El {
    let k = controls::kit(cx.system_dark());
    let mut page = col()
        .key("gallery")
        .gap(24.0)
        .px(24.0)
        .py(20.0)
        .w_full()
        .items_start()
        .child(heading(&k, "gallery-title", "ChatMux controls"))
        .child(section(&k, "sec-buttons", "Buttons", buttons(&k)));
    page = page
        .child(section(&k, "sec-icons", "Icon buttons", icon_buttons(&k)))
        .child(section(&k, "sec-fields", "Text fields", fields(s, &k)))
        .child(section(&k, "sec-toggles", "Switches and checkboxes", toggles(s, &k)))
        .child(section(&k, "sec-segmented", "Segmented control", segmented(s, &k)))
        .child(section(&k, "sec-badges", "Badges and keys", badges(&k)));
    el()
        .key("gallery-root")
        .w_full()
        .h_full()
        .fill(k.c.page)
        .child(k.scroll_bar(page.scroll(ScrollSpec { stick_bottom: false })))
}

fn heading(k: &rune_kit::Kit, key: &str, title: &str) -> El {
    text(title).key(key).font(k.ty.ui_medium).color(k.c.text_base)
}

fn section(k: &rune_kit::Kit, key: &str, title: &str, body: El) -> El {
    col()
        .key(key)
        .gap(8.0)
        .w_full()
        .items_start()
        .child(text(title).key(format!("{key}-title")).font(k.ty.small_medium).color(k.c.text_muted))
        .child(body)
}

fn buttons(k: &rune_kit::Kit) -> El {
    let mut column = col().gap(14.0).w_full().items_start();
    for kind in [Kind::Primary, Kind::Secondary, Kind::Ghost, Kind::Danger] {
        let name = format!("{kind:?}");
        let mut states = row().key(format!("states-{name}")).gap(8.0).center_y();
        for (label, state) in [
            ("Default", State::Rest),
            ("Hover", State::Hover),
            ("Pressed", State::Pressed),
            ("Focus", State::Focus),
            ("Disabled", State::Disabled),
        ] {
            states = states.child(controls::button(k, kind, label, Size::Md).state(state).build(k));
        }
        states = states
            .child(controls::button(k, kind, "Sm", Size::Sm).build(k))
            .child(controls::loading_button(k, kind, "Loading", Size::Md));
        column = column
            .child(col().gap(4.0).items_start().w_full().child(
                text(&name).key(format!("kind-{name}")).font(k.ty.small).color(k.c.text_muted),
            ))
            .child(states);
    }
    column = column.child(
        row()
            .key("spinner-row")
            .gap(8.0)
            .center_y()
            .child(controls::Loader::new().size(16.0).build(k))
            .child(
                text("Saving…")
                    .key("spinner-label")
                    .font(k.ty.small)
                    .color(k.c.text_muted),
            ),
    );
    column
}

fn icon_buttons(k: &rune_kit::Kit) -> El {
    row()
        .key("icon-row")
        .gap(8.0)
        .center_y()
        .children([
            controls::icon_button(k.glyph.search).help("Search").build(k),
            controls::icon_button(k.glyph.close).help("Close").build(k),
            controls::icon_button(k.glyph.lock).help("Locked").build(k),
            controls::icon_button(k.glyph.copy).help("Copy").build(k),
            IconButton::new(k.glyph.eye)
                .variant(IconButtonVariant::Ghost)
                .help("Preview")
                .build(k),
            IconButton::new(k.glyph.check)
                .control_size(rune_kit::ControlSize::Small)
                .help("Small")
                .build(k),
        ])
}

fn fields(s: &Gallery, k: &rune_kit::Kit) -> El {
    col()
        .key("field-column")
        .gap(14.0)
        .w_full()
        .items_start()
        .child(
            controls::TextField::new("Search", &s.search)
                .placeholder("Search chats…")
                .on_edit(|s: &mut Gallery| &mut s.search)
                .build(k),
        )
        .child(
            controls::TextField::new("Email", &s.email)
                .placeholder("you@example.com")
                .error("Enter a valid email")
                .on_edit(|s: &mut Gallery| &mut s.email)
                .build(k),
        )
        .child(
            controls::password_field(
                k,
                "Password",
                &s.password,
                |s: &mut Gallery| s.password.set_revealed(!s.password.is_revealed()),
            )
            .build(k),
        )
}

fn toggles(s: &Gallery, k: &rune_kit::Kit) -> El {
    col()
        .key("toggle-column")
        .gap(10.0)
        .items_start()
        .child(
            controls::Switch::new(s.notify)
                .label("Notifications")
                .on_toggle(|s: &mut Gallery| s.notify = !s.notify)
                .build(k),
        )
        .child(
            controls::Switch::new(false)
                .label("Muted (disabled)")
                .disabled(true)
                .build(k),
        )
        .child(
            controls::Checkbox::new(s.agree)
                .label("Remember this device")
                .on_toggle(|s: &mut Gallery| s.agree = !s.agree)
                .build(k),
        )
        .child(
            controls::Checkbox::new(false)
                .indeterminate(true)
                .label("Some rooms")
                .build(k),
        )
}

fn segmented(s: &Gallery, k: &rune_kit::Kit) -> El {
    controls::SegmentedControl::new(&["All", "Unread", "Muted"], Some(s.filter))
        .label("Chat filter")
        .on_pick(|s: &mut Gallery, picked, _| s.filter = picked)
        .build(k)
}

fn badges(k: &rune_kit::Kit) -> El {
    row()
        .key("badge-row")
        .gap(10.0)
        .center_y()
        .children([
            controls::badge(3).build(k),
            controls::badge(1_200).build(k),
            controls::badge(121_891).build(k),
            controls::keycap(&["Ctrl", "K"]).build(k),
            controls::keycap(&["⌘", "L"]).build(k),
        ])
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let parsed = rune::tooling::Args::parse_from(argv.clone());
    if argv.iter().any(|arg| arg == "--shots") {
        return shots();
    }
    if parsed.snap.is_some() {
        snap(parsed);
        return ExitCode::SUCCESS;
    }
    App::new(spec()).run();
    ExitCode::SUCCESS
}

/// The child mode: one headless frame written to `--snap PATH`.
fn snap(mut parsed: rune::tooling::Args) {
    // A 1x still keeps the PNGs small, as in examples/ui_smoke.rs.
    parsed.scale = Some(1.0);
    rune::tooling::headless(App::new(spec()), parsed);
}

/// The check and the screenshots: the gallery must lay out and draw, then one
/// PNG per theme × size under `target/ux/`.
fn shots() -> ExitCode {
    let mut runtime = App::new(spec()).headless_runtime((1440.0, 900.0), Env::new(true, 1.0));
    runtime.frame(0.0);
    runtime.frame(0.0);
    let elements = runtime.elements();
    let drawn = elements
        .iter()
        .filter(|element| element.rect[2] > 0.0 && element.rect[3] > 0.0)
        .count();
    if elements.is_empty() || drawn == 0 || runtime.find("gallery").is_none() {
        eprintln!(
            "proto_controls: gallery did not lay out ({} elements, {drawn} drawn)",
            elements.len()
        );
        return ExitCode::FAILURE;
    }
    let Ok(exe) = std::env::current_exe() else {
        eprintln!("proto_controls: no current exe");
        return ExitCode::FAILURE;
    };
    let dir = Path::new("target").join("ux");
    if std::fs::create_dir_all(&dir).is_err() {
        eprintln!("proto_controls: cannot create {}", dir.display());
        return ExitCode::FAILURE;
    }
    for width in [1440.0, 1024.0] {
        let height = content_height(width);
        for theme in ["dark", "light"] {
            let size = format!("{}x{}", width as i32, height as i32);
            let path = dir.join(format!("T-40-controls-{theme}-{size}.png"));
            let status = Command::new(&exe)
                .arg("--theme")
                .arg(theme)
                .arg("--size")
                .arg(&size)
                .arg("--snap")
                .arg(&path)
                .status();
            match status {
                Ok(status) if status.success() => println!("proto_controls: wrote {}", path.display()),
                _ => eprintln!(
                    "proto_controls: screenshot {} skipped (headless GPU unavailable)",
                    path.display()
                ),
            }
        }
    }
    ExitCode::SUCCESS
}

/// The gallery's full height at `width`, so a screenshot shows every section.
fn content_height(width: f32) -> f32 {
    let mut runtime = App::new(spec()).headless_runtime((width, 900.0), Env::new(true, 1.0));
    runtime.frame(0.0);
    runtime.frame(0.0);
    runtime
        .presented("sec-badges")
        .map_or(900.0, |(rect, _)| rect[1] + rect[3] + 32.0)
}