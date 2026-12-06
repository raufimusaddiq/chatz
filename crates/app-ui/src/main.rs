//! Windowed entry point. The whole UI lives in the library so the headless
//! smoke can render the real view.

#![forbid(unsafe_code)]
// Release builds are GUI apps on Windows: no console window opens next to the
// app. Debug builds keep the console for logs.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    app_ui::run();
}
