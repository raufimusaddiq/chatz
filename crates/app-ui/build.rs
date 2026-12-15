//! Builds the Go sidecar for this host and stages it in `OUT_DIR` so app-ui can
//! `include_bytes!` it (T-16, BLUEPRINT 8C.4). A missing Go toolchain fails the
//! build loudly instead of producing an app that cannot start a sidecar.
//!
//! Release CI builds, signs and verifies the sidecar first, then points
//! `CHATZ_SIDECAR_IMAGE` at it; this script copies those exact (signed) bytes so
//! the embedded sha256 matches the signed file. Otherwise it runs `go build`.

use std::env;
use std::fs;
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

    println!("cargo:rerun-if-env-changed=CHATZ_SIDECAR_IMAGE");
    println!("cargo:rerun-if-changed={}", go_dir.join("main.go").display());
    println!("cargo:rerun-if-changed={}", go_dir.join("appstate.go").display());
    println!("cargo:rerun-if-changed={}", go_dir.join("history.go").display());
    println!("cargo:rerun-if-changed={}", go_dir.join("logging.go").display());
    println!("cargo:rerun-if-changed={}", go_dir.join("go.mod").display());
    println!("cargo:rerun-if-changed={}", go_dir.join("go.sum").display());

    // Release CI signs the sidecar before embedding so the signature and the
    // embedded sha256 cover the same bytes.
    if let Some(prebuilt) = env::var_os("CHATZ_SIDECAR_IMAGE") {
        let prebuilt = PathBuf::from(prebuilt);
        if !prebuilt.is_file() {
            eprintln!(
                "app-ui build: CHATZ_SIDECAR_IMAGE points to a missing file: {}",
                prebuilt.display()
            );
            return ExitCode::FAILURE;
        }
        return match fs::copy(&prebuilt, &image) {
            Ok(_) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("app-ui build: cannot copy the prebuilt sidecar: {error}");
                ExitCode::FAILURE
            }
        };
    }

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
