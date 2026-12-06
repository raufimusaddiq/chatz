//! Runs the Go sidecar's `CHATMUX_TEST_MEDIA_CAP` self-check through the real
//! capped-writer path: an over-cap body must abort and leave no destination.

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
        .env("CHATMUX_TEST_MEDIA_CAP", "1")
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "go media cap check failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !stdout.contains("MEDIA CAP OK") {
        return Err("go media cap check did not print MEDIA CAP OK".into());
    }
    println!("go media cap smoke: OK");
    Ok(())
}
