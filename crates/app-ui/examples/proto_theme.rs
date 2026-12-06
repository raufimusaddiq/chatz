//! T-37: the design-token gallery (crates/app-ui/src/design/).
//!
//! - `cargo run -p app-ui --example proto_theme` — windowed: try the
//!   appearance switcher live.
//! - `--check` — assert every text pair clears 4.5:1 (ring and chip inks
//!   3:1), check the layout, and write target/ux/t37-*.png (dark and light,
//!   1440x900 and 1024x640).
//! - `--snap PATH --size WxH --theme dark|light` — the child: one headless
//!   PNG of the gallery.

use std::path::Path;
use std::process::{Command, ExitCode};

use app_ui::design::{gallery, theme};
use rune::{App, Env};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--snap") {
        return snap();
    }
    if args.iter().any(|arg| arg == "--check") {
        return check();
    }
    App::new(gallery::spec()).run();
    ExitCode::SUCCESS
}

/// The child: one headless PNG, theme and size from Rune's own tooling args.
fn snap() -> ExitCode {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let mut parsed = rune::tooling::Args::parse_from(args);
    parsed.scale = Some(1.0);
    rune::tooling::headless(App::new(gallery::spec()), parsed);
    ExitCode::SUCCESS
}

/// The checks: contrast audit, layout, screenshots.
fn check() -> ExitCode {
    if let Err(reason) = audit() {
        eprintln!("proto_theme: {reason}");
        return ExitCode::FAILURE;
    }
    if let Err(reason) = layout_check() {
        eprintln!("proto_theme: {reason}");
        return ExitCode::FAILURE;
    }
    screenshots();
    println!("proto_theme: tokens OK");
    ExitCode::SUCCESS
}

/// Every text pair at 4.5:1, the ring and chip inks at 3:1; prints the ratios
/// for docs/design/theme-tokens.md.
fn audit() -> Result<(), String> {
    for dark in [true, false] {
        let appearance = if dark { "dark" } else { "light" };
        // The OS accent, a second one, and bright OS accents: the fill maths
        // must hold for any.
        let vivid = |hex: &str| rune::color::hex(hex).unwrap_or(rune::Color::WHITE);
        for (label, accent) in [
            ("os", rune::SystemAccent::DEFAULT.accent(dark)),
            ("alt", rune::tok::accent(1, dark)),
            ("yellow", vivid("#ffcc00")),
            ("green", vivid("#34c759")),
            ("orange", vivid("#ff9500")),
        ] {
            let kit = theme::kit(dark, accent);
            let roles = theme::Roles::of(&kit);
            println!(
                "proto_theme: {appearance} {label} accent {} fill {}",
                accent.hex(),
                theme::accent_fill(accent).hex()
            );
            for (name, ink, surface) in theme::text_pairs(&roles) {
                let ratio = theme::contrast(ink, surface);
                println!(
                    "proto_theme: {appearance} {label} {name} {} on {} = {ratio:.2}:1",
                    ink.hex(),
                    surface.hex()
                );
                if ratio < 4.5 {
                    return Err(format!("{appearance} {label} {name}: {ratio:.2}:1 < 4.5:1"));
                }
            }
            for (name, ink, surface) in theme::ring_and_brand_pairs(&roles) {
                let ratio = theme::contrast(ink, surface);
                println!("proto_theme: {appearance} {label} {name} = {ratio:.2}:1");
                if ratio < 3.0 {
                    return Err(format!("{appearance} {label} {name}: {ratio:.2}:1 < 3:1"));
                }
            }
        }
    }
    Ok(())
}

/// The gallery must lay out and draw its four cards.
fn layout_check() -> Result<(), String> {
    let mut runtime =
        App::new(gallery::spec()).headless_runtime((1440.0, 900.0), Env::new(true, 1.0));
    runtime.frame(0.0);
    runtime.frame(0.0);
    let elements = runtime.elements();
    let drawn = elements
        .iter()
        .filter(|element| element.rect[2] > 0.0 && element.rect[3] > 0.0)
        .count();
    if elements.is_empty() || drawn == 0 {
        return Err(format!("empty frame ({} elements, {drawn} drawn)", elements.len()));
    }
    for key in [
        "gallery-appearance",
        "gallery-swatches",
        "gallery-type",
        "gallery-chat",
        "gallery-theme-switch",
    ] {
        if runtime.find(key).is_none() {
            return Err(format!("{key}: gallery did not lay out"));
        }
    }
    Ok(())
}

/// Best effort: a machine without a headless GPU renderer still passes the
/// checks above; the PNGs are for the ticket report.
fn screenshots() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let dir = Path::new("target").join("ux");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    for theme in ["dark", "light"] {
        for size in ["1440x900", "1024x640"] {
            let path = dir.join(format!("t37-{theme}-{size}.png"));
            let status = Command::new(&exe)
                .arg("--snap")
                .arg(&path)
                .arg("--size")
                .arg(size)
                .arg("--theme")
                .arg(theme)
                .status();
            match status {
                Ok(status) if status.success() => println!("proto_theme: wrote {}", path.display()),
                _ => eprintln!(
                    "proto_theme: screenshot {} skipped (headless GPU unavailable)",
                    path.display()
                ),
            }
        }
    }
}