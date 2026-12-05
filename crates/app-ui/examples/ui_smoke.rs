//! Headless render of the real main view: seeded state, no window.
//!
//! Fails when the frame is empty (no element with a positive size) or the
//! platform sidebar did not lay out. A render panic exits non-zero on its own.

use std::process::ExitCode;

use app_ui::headless_spec;
use rune::{App, Env};

fn main() -> ExitCode {
    let mut runtime = App::new(headless_spec()).headless_runtime((1280.0, 800.0), Env::new(false, 1.0));
    runtime.frame(0.0);
    runtime.frame(0.0);

    let elements = runtime.elements();
    let drawn = elements
        .iter()
        .filter(|element| element.rect[2] > 0.0 && element.rect[3] > 0.0)
        .count();
    if elements.is_empty() || drawn == 0 {
        eprintln!("ui_smoke: empty frame ({} elements, {drawn} drawn)", elements.len());
        return ExitCode::FAILURE;
    }
    if runtime.find("platforms").is_none() {
        eprintln!("ui_smoke: the platform sidebar did not render");
        return ExitCode::FAILURE;
    }
    println!("ui_smoke: {} elements, {drawn} drawn", elements.len());
    println!("ui_smoke: OK");
    ExitCode::SUCCESS
}
