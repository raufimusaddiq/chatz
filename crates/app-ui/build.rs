//! Builds the Go sidecar for this host and stages it in `OUT_DIR` so app-ui can
//! `include_bytes!` it (T-16, BLUEPRINT 8C.4). A missing Go toolchain fails the
//! build loudly instead of producing an app that cannot start a sidecar.

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let root = manifest
        .ancestors()
        .nth(2)
        .map(Path::to_path_buf)
        .unwrap_or(manifest);
    let go_dir = root.join("sidecar-go");
    let Some(out_dir) = env::var_os("OUT_DIR").map(PathBuf::from) else {
        eprintln!("app-ui build: OUT_DIR is not set");
        return ExitCode::FAILURE;
    };
    let image = out_dir.join("wa-sidecar-image");

    println!("cargo:rerun-if-changed={}", go_dir.join("main.go").display());
    println!("cargo:rerun-if-changed={}", go_dir.join("go.mod").display());
    println!("cargo:rerun-if-changed={}", go_dir.join("go.sum").display());

    match Command::new("go")
        .arg("build")
        .arg("-trimpath")
        .arg("-o")
        .arg(&image)
        .arg(".")
        .current_dir(&go_dir)
        .status()
    {
        Ok(status) if status.success() => ExitCode::SUCCESS,
        Ok(status) => {
            eprintln!(
                "app-ui build: `go build` failed ({status}). Go 1.26+ is required: \
                 the WhatsApp/Instagram sidecar is embedded in the app."
            );
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!(
                "app-ui build: cannot run `go`: {error}. Go 1.26+ is required: \
                 the WhatsApp/Instagram sidecar is embedded in the app."
            );
            ExitCode::FAILURE
        }
    }
}
