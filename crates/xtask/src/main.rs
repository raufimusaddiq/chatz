#![forbid(unsafe_code)]

//! Cross-platform verification gate. Run with `cargo xtask check`.
//!
//! Ports the old `spec/check.ps1` step for step: Bend proof, clippy, go vet,
//! build, then every `crates/*/examples/*_smoke.rs`. A missing tool fails the
//! gate; nothing is skipped. Bend runs through WSL on Windows and natively
//! elsewhere. On Windows the MSYS2 binutils directory joins `PATH` for every
//! child when it exists.

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// The MSYS2 binutils dir Rune's Windows GNU build needs on `PATH`.
#[cfg(windows)]
const MSYS_BIN: &str = r"C:\msys64\ucrt64\bin";

#[derive(Debug)]
struct GateError {
    step: String,
    code: i32,
}

impl GateError {
    fn new(step: impl Into<String>, code: i32) -> Self {
        Self {
            step: step.into(),
            code,
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => {
            println!("GATE PASSED");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("GATE FAILED: {} (exit {})", error.step, error.code);
            ExitCode::from(u8::try_from(error.code).unwrap_or(1))
        }
    }
}

fn run() -> Result<(), GateError> {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        Some("check") => {}
        Some(other) => {
            eprintln!("unknown xtask: {other}");
            return Err(GateError::new("xtask", 2));
        }
        None => {
            eprintln!("usage: cargo xtask check");
            return Err(GateError::new("xtask", 2));
        }
    }

    let root = workspace_root();
    step_bend(&root)?;
    step_clippy()?;
    step_go_vet(&root)?;
    step_build()?;
    step_smoke(&root)?;
    Ok(())
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Builds a child command with the MSYS2 binutils dir prepended to `PATH` on
/// Windows when it exists. The rest of the environment is inherited.
#[cfg(windows)]
fn child(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    let msys = Path::new(MSYS_BIN);
    if msys.is_dir() {
        let mut paths = vec![msys.to_path_buf()];
        if let Some(existing) = env::var_os("PATH") {
            paths.extend(env::split_paths(&existing));
        }
        if let Ok(joined) = env::join_paths(paths) {
            command.env("PATH", joined);
        }
    }
    command
}

#[cfg(not(windows))]
fn child(program: impl AsRef<OsStr>) -> Command {
    Command::new(program)
}

fn run_status(command: &mut Command, step: &str) -> Result<(), GateError> {
    match command.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(GateError::new(step, status.code().unwrap_or(1))),
        Err(error) => {
            eprintln!("{step}: {error}");
            Err(GateError::new(step, 1))
        }
    }
}

// 1. Prove the laws first. Bend is required.

#[cfg(windows)]
fn step_bend(root: &Path) -> Result<(), GateError> {
    let wsl_root = wsl_path(root);
    let script = format!(
        "if command -v bend >/dev/null 2>&1; then BEND=bend;          elif [ -x \"$HOME/.bend/bin/bend\" ]; then BEND=\"$HOME/.bend/bin/bend\";          else echo 'bend not found (bend on PATH or ~/.bend/bin/bend)' >&2; exit 127; fi;          cd {} && \"$BEND\" spec/PROOF.bend",
        shell_quote(&wsl_root)
    );
    let output = match child("wsl").args(["-e", "bash", "-c"]).arg(script).output() {
        Ok(output) => output,
        Err(error) => {
            eprintln!("bend (wsl): {error}");
            return Err(GateError::new("bend spec/PROOF.bend (wsl)", 1));
        }
    };
    finish_bend(output)
}

#[cfg(not(windows))]
fn step_bend(root: &Path) -> Result<(), GateError> {
    let home_bend = env::var_os("HOME").map(|home| PathBuf::from(home).join(".bend/bin/bend"));
    let mut program = PathBuf::from("bend");
    let mut tried_home = false;
    loop {
        let output = child(&program)
            .current_dir(root)
            .arg("spec/PROOF.bend")
            .output();
        match output {
            Ok(output) => return finish_bend(output),
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound && !tried_home =>
            {
                match home_bend.as_ref() {
                    Some(home) => {
                        program = home.clone();
                        tried_home = true;
                    }
                    None => {
                        eprintln!("bend not found (bend on PATH or ~/.bend/bin/bend)");
                        return Err(GateError::new("bend spec/PROOF.bend", 1));
                    }
                }
            }
            Err(error) => {
                eprintln!("bend: {error}");
                return Err(GateError::new("bend spec/PROOF.bend", 1));
            }
        }
    }
}

fn finish_bend(output: std::process::Output) -> Result<(), GateError> {
    print!("{}", String::from_utf8_lossy(&output.stdout));
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    if !output.status.success() {
        return Err(GateError::new(
            "bend spec/PROOF.bend",
            output.status.code().unwrap_or(1),
        ));
    }
    if !String::from_utf8_lossy(&output.stdout).contains("ALL PROOFS CHECK") {
        eprintln!("bend did not print ALL PROOFS CHECK");
        return Err(GateError::new("bend spec/PROOF.bend", 1));
    }
    Ok(())
}

/// Translate `D:\repo` to the WSL `/mnt/d/repo` form without slicing.
#[cfg(windows)]
fn wsl_path(root: &Path) -> String {
    let text = root.to_string_lossy();
    let mut chars = text.chars();
    let drive = chars.next().unwrap_or('c');
    let rest = chars.as_str().trim_start_matches(':').replace('\\', "/");
    format!("/mnt/{}/{rest}", drive.to_ascii_lowercase())
}

/// POSIX single-quote a string for `bash -c`.
#[cfg(windows)]
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

// 2. Strict static analysis, zero-panic lints included.

fn step_clippy() -> Result<(), GateError> {
    run_status(
        child("cargo").args([
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
            "-D",
            "clippy::unwrap_used",
            "-D",
            "clippy::expect_used",
            "-D",
            "clippy::panic",
            "-D",
            "clippy::indexing_slicing",
        ]),
        "cargo clippy",
    )
}

// 3. Go sidecar vet. Go is required.

fn step_go_vet(root: &Path) -> Result<(), GateError> {
    run_status(
        child("go")
            .args(["vet", "./..."])
            .current_dir(root.join("sidecar-go")),
        "go vet ./...",
    )
}

// 4. Build the workspace.

fn step_build() -> Result<(), GateError> {
    run_status(
        child("cargo").args(["build", "--workspace"]),
        "cargo build --workspace",
    )
}

// 5. Every `crates/*/examples/*_smoke.rs`, discovered at run time.

#[derive(Debug)]
struct Smoke {
    package: String,
    example: String,
}

fn step_smoke(root: &Path) -> Result<(), GateError> {
    let smokes = smoke_examples(root)?;
    if smokes.is_empty() {
        eprintln!("no smoke examples found");
        return Err(GateError::new("smoke examples", 1));
    }
    for smoke in smokes {
        run_status(
            child("cargo").args([
                "run",
                "-p",
                &smoke.package,
                "--example",
                &smoke.example,
            ]),
            &format!("cargo run -p {} --example {}", smoke.package, smoke.example),
        )?;
    }
    Ok(())
}

fn smoke_examples(root: &Path) -> Result<Vec<Smoke>, GateError> {
    let mut found = Vec::new();
    let crates = read_dir(&root.join("crates"), "crates/")?;
    for entry in crates {
        let entry = entry.map_err(|error| gate_io("crates/", error))?;
        let crate_dir = entry.path();
        if !crate_dir.is_dir() {
            continue;
        }
        let Some(package) = crate_dir.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        let examples_dir = crate_dir.join("examples");
        if !examples_dir.is_dir() {
            continue;
        }
        for example in read_dir(&examples_dir, "examples/")? {
            let example = example.map_err(|error| gate_io("examples/", error))?;
            let path = example.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            let Some(example) = name.strip_suffix("_smoke.rs") else {
                continue;
            };
            found.push(Smoke {
                package: package.to_owned(),
                example: format!("{example}_smoke"),
            });
        }
    }
    found.sort_by(|left, right| {
        (&left.package, &left.example).cmp(&(&right.package, &right.example))
    });
    Ok(found)
}

fn read_dir(path: &Path, step: &str) -> Result<fs::ReadDir, GateError> {
    fs::read_dir(path).map_err(|error| gate_io(step, error))
}

fn gate_io(step: &str, error: std::io::Error) -> GateError {
    eprintln!("{step}: {error}");
    GateError::new(format!("read {step}"), 1)
}
