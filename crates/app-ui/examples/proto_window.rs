//! T-38 gallery: ChatMux's titlebar band, the caption hover palette and the
//! geometry-restore law. Windowed by default (`cargo run -p app-ui --example
//! proto_window`); `--snapshots` checks the layout headless and writes the
//! screenshots under `target/ux/` (the ui_smoke child-process approach);
//! `--snap-child` is the screenshot child mode.
//!
//! Fails when a frame is empty, the band, search slot or panels did not lay
//! out, or a restore case disagrees with the law.

use std::path::Path;
use std::process::{Command, ExitCode};

use app_ui::design::window::{
    self, DEFAULT_SIZE, MIN_SIZE, TITLEBAR_HEIGHT, WorkArea, WindowGeometry, restored_geometry,
};
use rune::{App, AppSpec, Color, Cx, El, Env, TextEdit, Titlebar, col, el, row, text};
use rune_kit::Kit;

/// Rune's close-button red (`window/titlebar/caption.rs:13`).
const CLOSE: Color = Color {
    r: 0.8075,
    g: 0.0058,
    b: 0.0169,
    a: 1.0,
};

/// The caption overlays are symbol alpha x N/255 (`caption.rs:15-21`).
fn overlay_alpha(bytes: u8) -> f32 {
    bytes as f32 / 255.0
}

struct Proto {
    search: TextEdit,
}

fn init() -> Proto {
    Proto {
        search: TextEdit::new(""),
    }
}

fn spec() -> AppSpec<Proto> {
    AppSpec {
        min_size: Some(MIN_SIZE),
        ..AppSpec::new("ChatMux chrome proto", DEFAULT_SIZE, init, view)
    }
}

fn app() -> App<Proto> {
    App::new(spec()).titlebar(Titlebar::new(TITLEBAR_HEIGHT))
}

fn view(s: &Proto, cx: &mut Cx<Proto>) -> El {
    let kit = Kit::neutral(cx.system_dark());
    let root = col()
        .key("proto-root")
        .w_full()
        .h_full()
        .child(window::titlebar(
            cx,
            &kit,
            "ChatMux",
            Some(window::search_field(&s.search, &kit, |s: &mut Proto| &mut s.search)),
        ))
        .child(
            col()
                .padding(24.0)
                .gap(20.0)
                .child(text("Window chrome (T-38)").font(kit.ty.ui_medium).color(kit.c.text_base))
                .child(caption_legend(&kit))
                .child(geometry_panel(&kit)),
        );
    window::backdrop(root, kit.c.bg_base)
}

/// `overlay` composited over `base`, the way the caption palette paints its
/// hover and press overlays (`window/titlebar/caption.rs:15-21`).
fn over(base: Color, overlay: Color) -> Color {
    base.mix(overlay, overlay.a)
}

/// The caption palette as a legend: the runtime draws the real buttons, the
/// constants are `pub(crate)`, so the values are repeated here.
fn caption_legend(kit: &Kit) -> El {
    let ink = if kit.dark { Color::WHITE } else { Color::BLACK };
    let swatch = |key: &'static str, label: &'static str, fill: Color| {
        row()
            .key(key)
            .center_y()
            .gap(6.0)
            .child(el().size(18.0, 18.0).radius(9.0).fill(fill))
            .child(text(label).font(kit.ty.small).color(kit.c.text_muted))
    };
    let legend = row()
        .key("caption-legend")
        .gap(16.0)
        .child(swatch("cap-idle", "idle", kit.c.bg_deep))
        .child(swatch(
            "cap-hover",
            "hover",
            over(kit.c.bg_deep, ink.alpha(overlay_alpha(0x1A))),
        ))
        .child(swatch(
            "cap-press",
            "press",
            over(kit.c.bg_deep, ink.alpha(overlay_alpha(0x33))),
        ))
        .child(swatch(
            "cap-close",
            "close hover",
            over(kit.c.bg_deep, CLOSE.alpha(overlay_alpha(0x1A))),
        ))
        .child(swatch(
            "cap-close-press",
            "close press",
            over(kit.c.bg_deep, CLOSE.alpha(overlay_alpha(0x98))),
        ))
        .child(swatch("cap-disabled", "disabled", ink.alpha(overlay_alpha(0x5C))));
    col().key("caption-panel").gap(6.0).child(
        text("Caption palette (rune window/titlebar/caption.rs)").font(kit.ty.ui_medium).color(kit.c.text_base),
    ).child(legend)
}

/// The restore law, run on three saved rectangles plus the missing-file case.
fn geometry_panel(kit: &Kit) -> El {
    let area = WorkArea {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };
    let default = WindowGeometry {
        x: 320,
        y: 140,
        width: 1280,
        height: 800,
        maximized: false,
    };
    let min = (MIN_SIZE.0 as u32, MIN_SIZE.1 as u32);
    let offscreen = WindowGeometry {
        x: 2400,
        y: 900,
        width: 2400,
        height: 1800,
        maximized: false,
    };
    let too_small = WindowGeometry {
        x: 400,
        y: 300,
        width: 400,
        height: 300,
        maximized: false,
    };
    let line = |label: &'static str, g: &WindowGeometry| {
        text(format!(
            "{label}: {}x{} @ ({}, {})",
            g.width, g.height, g.x, g.y
        ))
        .font(kit.ty.mono)
        .color(kit.c.text_base)
    };
    let secondary = WorkArea {
        x: 1920,
        y: 0,
        width: 1920,
        height: 1080,
    };
    let areas = [area, secondary];
    let on_second = WindowGeometry {
        x: 2400,
        y: 200,
        width: 800,
        height: 600,
        maximized: false,
    };
    let monitor_x = window::pick_work_area(&on_second, &areas).map_or(-1, |pick| pick.x);
    col()
        .key("geometry-panel")
        .gap(4.0)
        .child(
            text("Geometry restore (law window_geometry_restore_clamped)")
                .font(kit.ty.ui_medium)
                .color(kit.c.text_base),
        )
        .child(line("saved off-screen ", &offscreen))
        .child(line("restored clamped   ", &restored_geometry(Some(&offscreen), &area, min, &default)))
        .child(line("saved too small  ", &too_small))
        .child(line("restored default  ", &restored_geometry(Some(&too_small), &area, min, &default)))
        .child(
            text(format!("saved on second monitor -> work area x = {monitor_x}"))
                .font(kit.ty.mono)
                .color(kit.c.text_base),
        )
}

fn main() -> ExitCode {
    if snap_child().is_some() {
        return ExitCode::SUCCESS;
    }
    if std::env::args().any(|arg| arg == "--snapshots") {
        return snapshot_run();
    }
    app().run();
    ExitCode::SUCCESS
}

/// The child mode: `--snap-child` plus Rune's own args (`--snap`, `--size`,
/// `--scale`, `--theme`), like ui_smoke's snapshot child.
fn snap_child() -> Option<()> {
    let args = std::env::args().skip(1);
    let mut seen = false;
    let mut rest = Vec::new();
    for arg in args {
        if arg == "--snap-child" {
            seen = true;
            continue;
        }
        rest.push(arg);
    }
    if !seen {
        return None;
    }
    let mut parsed = rune::tooling::Args::parse_from(rest);
    // A 1x still keeps the PNG small and matches the windowed default.
    parsed.scale = Some(1.0);
    rune::tooling::headless(app(), parsed);
    Some(())
}

fn snapshot_run() -> ExitCode {
    if let Err(reason) = checks().and_then(|_| layout_check()) {
        eprintln!("proto_window: {reason}");
        return ExitCode::FAILURE;
    }
    screenshots();
    println!("proto_window: titlebar, caption palette and geometry restore OK");
    ExitCode::SUCCESS
}

/// The law, as runnable cases: off-screen clamps, too-small defaults, a
/// fitting rectangle kept, and the missing-file case.
fn checks() -> Result<(), String> {
    let area = WorkArea {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };
    let default = WindowGeometry {
        x: 320,
        y: 140,
        width: 1280,
        height: 800,
        maximized: false,
    };
    let min = (MIN_SIZE.0 as u32, MIN_SIZE.1 as u32);
    let cases = [
        (
            WindowGeometry {
                x: 2400,
                y: 900,
                width: 2400,
                height: 1800,
                maximized: false,
            },
            WindowGeometry {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                maximized: false,
            },
        ),
        (
            WindowGeometry {
                x: 400,
                y: 300,
                width: 400,
                height: 300,
                maximized: false,
            },
            WindowGeometry {
                x: 400,
                y: 280,
                width: 1280,
                height: 800,
                maximized: false,
            },
        ),
        (
            WindowGeometry {
                x: 100,
                y: 50,
                width: 1024,
                height: 768,
                maximized: true,
            },
            WindowGeometry {
                x: 100,
                y: 50,
                width: 1024,
                height: 768,
                maximized: true,
            },
        ),
    ];
    for (saved, want) in cases {
        let got = restored_geometry(Some(&saved), &area, min, &default);
        if got != want {
            return Err(format!("restore {saved:?} gave {got:?}, want {want:?}"));
        }
    }
    if restored_geometry(None, &area, min, &default) != default {
        return Err(String::from("missing saved geometry must default"));
    }
    // The reviewer's case: a 1366x728 work area must clamp the 1280x800
    // default down to fit, not return it unclamped.
    let laptop = WorkArea {
        x: 0,
        y: 0,
        width: 1366,
        height: 728,
    };
    let clamped_default = WindowGeometry {
        x: 86,
        y: 0,
        width: 1280,
        height: 728,
        maximized: false,
    };
    if restored_geometry(None, &laptop, min, &default) != clamped_default {
        return Err(String::from("missing saved geometry must clamp to the work area"));
    }
    let secondary = WorkArea {
        x: 1920,
        y: 0,
        width: 1920,
        height: 1080,
    };
    let areas = [area, secondary];
    let on_second = WindowGeometry {
        x: 2400,
        y: 200,
        width: 800,
        height: 600,
        maximized: false,
    };
    if window::pick_work_area(&on_second, &areas).map(|pick| pick.x) != Some(1920) {
        return Err(String::from("pick_work_area must choose the overlapping monitor"));
    }
    let far = WindowGeometry {
        x: 4000,
        y: 4000,
        width: 100,
        height: 100,
        maximized: false,
    };
    if window::pick_work_area(&far, &areas).map(|pick| pick.x) != Some(0) {
        return Err(String::from("disjoint saved geometry must fall back to the primary"));
    }
    // Huge hand-edited values: capped on load, i64 edge math, still contained.
    let dir = std::env::temp_dir().join(format!("chatmux-t38-{}", std::process::id()));
    let path = dir.join("window.json");
    let huge = WindowGeometry {
        x: 2_000_000_000,
        y: 1_000_000_000,
        width: 4_000_000_000,
        height: 4_000_000_000,
        maximized: false,
    };
    huge.save(&path).map_err(|error| error.to_string())?;
    let loaded = WindowGeometry::load(&path).ok_or(String::from("saved geometry must load"))?;
    if !window::rect_inside(&window::restored_geometry(Some(&loaded), &area, min, &default), &area) {
        return Err(String::from("huge saved geometry must still land inside the work area"));
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

fn layout_check() -> Result<(), String> {
    let mut runtime = app().headless_runtime((1440.0, 900.0), Env::new(true, 1.0));
    runtime.frame(0.0);
    runtime.frame(0.0);
    let elements = runtime.elements();
    let drawn = elements
        .iter()
        .filter(|element| element.rect[2] > 0.0 && element.rect[3] > 0.0)
        .count();
    if elements.is_empty() || drawn == 0 {
        return Err(format!(
            "empty frame ({} elements, {drawn} drawn)",
            elements.len()
        ));
    }
    for key in [
        "proto-root",
        "design-titlebar",
        "titlebar-search",
        "caption-legend",
        "geometry-panel",
    ] {
        if runtime.find(key).is_none() {
            return Err(format!("{key}: did not lay out"));
        }
    }
    Ok(())
}

/// Best effort: a machine without a headless GPU renderer still passes the
/// checks above; the PNGs are for the ticket report and the design note.
fn screenshots() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let dir = Path::new("target").join("ux");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    for (theme, size) in [
        ("dark", "1440x900"),
        ("light", "1440x900"),
        ("dark", "1024x640"),
        ("light", "1024x640"),
    ] {
        let path = dir.join(format!("T-38-{theme}-{size}.png"));
        let status = Command::new(&exe)
            .arg("--snap-child")
            .arg("--snap")
            .arg(&path)
            .arg("--size")
            .arg(size)
            .arg("--theme")
            .arg(theme)
            .status();
        match status {
            Ok(status) if status.success() => println!("proto_window: wrote {}", path.display()),
            _ => eprintln!(
                "proto_window: screenshot {} skipped (headless GPU unavailable)",
                path.display()
            ),
        }
    }
}