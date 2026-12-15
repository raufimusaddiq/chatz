//! Runs the Go sidecar's `CHATMUX_TEST_META_UPLOAD` self-check: the
//! Instagram/Messenger upload protocol (media send task + echo content
//! mapping) without dialing Meta.

use std::error::Error;
use std::path::Path;
use std::process::Command;

fn main() -> Result<(), Box<dyn Error>> {
    let sidecar = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("sidecar-go");
    let output = Command::new("go")
        .arg("run")
        .arg(".")
        .current_dir(&sidecar)
        .env("CHATMUX_TEST_META_UPLOAD", "1")
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "go meta upload check failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !stdout.contains("META UPLOAD OK") {
        return Err("go meta upload check did not print META UPLOAD OK".into());
    }
    println!("go meta upload smoke: OK");
    Ok(())
}