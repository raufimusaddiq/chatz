//! Windowed entry point. The whole UI lives in the library so the headless
//! smoke can render the real view.

#![forbid(unsafe_code)]

fn main() {
    app_ui::run();
}
