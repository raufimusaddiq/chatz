//! T-43 prototype gallery: renders every [`Icon`](app_ui::design::icons::Icon)
//! at 16/20/24 pt in the active theme.
//!
//! - `cargo run -p app-ui --example proto_icons` — windowed, try it live.
//! - `cargo run -p app-ui --example proto_icons -- --snap-all` — headless:
//!   layout check plus dark/light PNGs at 1440x900 and 1024x640 into
//!   `target/ux/`, one child process per shot (the ui_smoke approach).

use std::path::Path;
use std::process::{Command, ExitCode};

use app_ui::design::icons::Icon;
use rune::tok::{self, radius, space, type_};
use rune::{App, AppSpec, Cx, El, Env, col, row, text};

/// Gallery sizes, points: the three the screens will draw at.
const SIZES: [f32; 3] = [16.0, 20.0, 24.0];

/// Snapshot sizes and themes, in shot order.
const SHOTS: [(&str, u32, u32); 4] = [
    ("dark", 1440, 900),
    ("light", 1440, 900),
    ("dark", 1024, 640),
    ("light", 1024, 640),
];

fn unit() {}

fn gallery_spec() -> AppSpec<()> {
    AppSpec::new("ChatMux icons", (1440.0, 900.0), unit, gallery)
}

/// One captioned card per icon: the caption plus the icon at 16, 20 and 24 pt
/// in the theme's text colour (brand marks keep their own palette).
fn gallery(_s: &(), cx: &mut Cx<()>) -> El {
    let t = tok::theme(cx.system_dark());
    let mut grid = row().key("icons-grid").w_full().gap(space::S2).flex_wrap().items_start();
    for icon in Icon::ALL {
        grid = grid.child(
            col()
                .key(format!("icon-{}", icon.label()))
                .gap(space::S1)
                .px(space::S2)
                .py(space::S1)
                .radius(radius::MD)
                .fill(t.card)
                .border(1.0, t.card_border)
                .child(text(icon.label()).font(type_::SECTION).color(t.text_secondary))
                .child(
                    row()
                        .gap(space::S2)
                        .center_y()
                        .children(SIZES.iter().map(|&size| icon.element(size, t.text))),
                ),
        );
    }
    col()
        .key("icons-gallery")
        .w_full()
        .h_full()
        .fill(t.bg)
        .gap(space::S3)
        .px(space::S6)
        .py(space::S3)
        .child(text("ChatMux icon set").font(type_::TITLE).color(t.text))
        .child(grid)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--snap") {
        return child();
    }
    if args.iter().any(|arg| arg == "--snap-all") {
        return shots();
    }
    App::new(gallery_spec()).run();
    ExitCode::SUCCESS
}

/// Child mode: one headless PNG at the size and theme the parent passed.
fn child() -> ExitCode {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let mut parsed = rune::tooling::Args::parse_from(args);
    // 1x keeps the PNGs small and matches the windowed default.
    parsed.scale = Some(1.0);
    rune::tooling::headless(App::new(gallery_spec()), parsed);
    ExitCode::SUCCESS
}

/// Parent mode: the layout check, then one child process per shot.
fn shots() -> ExitCode {
    if let Err(reason) = layout_check() {
        eprintln!("proto_icons: {reason}");
        return ExitCode::FAILURE;
    }
    let Ok(exe) = std::env::current_exe() else {
        eprintln!("proto_icons: no current exe");
        return ExitCode::FAILURE;
    };
    let dir = Path::new("target").join("ux");
    if std::fs::create_dir_all(&dir).is_err() {
        eprintln!("proto_icons: cannot create {}", dir.display());
        return ExitCode::FAILURE;
    }
    let mut failed = false;
    for (theme, width, height) in SHOTS {
        let path = dir.join(format!("t43-icons-{theme}-{width}x{height}.png"));
        let status = Command::new(&exe)
            .arg("--snap")
            .arg(&path)
            .arg("--size")
            .arg(format!("{width}x{height}"))
            .arg("--theme")
            .arg(theme)
            .arg("--scale")
            .arg("1.0")
            .status();
        match status {
            Ok(status) if status.success() => println!("proto_icons: wrote {}", path.display()),
            _ => {
                eprintln!("proto_icons: {} skipped (headless GPU unavailable)", path.display());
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
            App::new(gallery_spec()).headless_runtime((1440.0, 900.0), Env::new(dark, 1.0));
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
        if runtime.find("icons-grid").is_none() {
            return Err(String::from("icons-grid: gallery did not lay out"));
        }
        for icon in Icon::ALL {
            let key = format!("icon-{}", icon.label());
            if runtime.find(&key).is_none() {
                return Err(format!("{key}: missing icon card"));
            }
        }
    }
    Ok(())
}