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
    // A no-proofs run never prints the full-gate verdict, so nobody can quote it
    // as a green gate.
    match run() {
        Ok(true) => {
            println!("GATE PASSED (NO PROOFS)");
            ExitCode::SUCCESS
        }
        Ok(false) => {
            println!("GATE PASSED");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("GATE FAILED: {} (exit {})", error.step, error.code);
            ExitCode::from(u8::try_from(error.code).unwrap_or(1))
        }
    }
}

fn run() -> Result<bool, GateError> {
    let mut args = env::args().skip(1);
    let command = match args.next().as_deref() {
        Some(command) => command.to_owned(),
        None => {
            eprintln!("usage: cargo xtask check [--no-proofs] | scan");
            return Err(GateError::new("xtask", 2));
        }
    };
    let mut no_proofs = false;
    for arg in args {
        match arg.as_str() {
            "--no-proofs" => no_proofs = true,
            other => {
                eprintln!("unknown argument: {other}");
                return Err(GateError::new("xtask", 2));
            }
        }
    }
    let root = workspace_root();
    match command.as_str() {
        "check" => {
            // `--no-proofs` exists for hosted Windows runners, which cannot run
            // Bend: it drops only the Bend proof, never the scans or the smokes.
            // Refuse it anywhere but CI so a local run cannot hide a broken law.
            if no_proofs && !ci_allows_no_proofs() {
                eprintln!(
                    "--no-proofs is only allowed when CI=true and GITHUB_ACTIONS=true; \
                     run the full proof locally"
                );
                return Err(GateError::new("xtask", 2));
            }
            if no_proofs {
                eprintln!(
                    "WARNING: --no-proofs: Bend proofs SKIPPED. This is NOT a full gate; \
                     gate-linux is the required proof."
                );
            }
            step_laws(&root)?;
            step_no_tests(&root)?;
            step_banned(&root)?;
            step_relay_allow_list(&root)?;
            if !no_proofs {
                step_bend(&root)?;
            }
            step_clippy()?;
            step_go_vet(&root)?;
            step_build()?;
            step_smoke(&root)?;
            Ok(no_proofs)
        }
        // The source scans alone: fast, no build, so a deliberate violation in a
        // scratch copy can be shown failing.
        "scan" => {
            step_laws(&root)?;
            step_no_tests(&root)?;
            step_banned(&root)?;
            step_relay_allow_list(&root)?;
            println!("SCAN PASSED");
            Ok(false)
        }
        other => {
            eprintln!("unknown xtask: {other}");
            Err(GateError::new("xtask", 2))
        }
    }
}

/// The only place `--no-proofs` may run: a hosted CI job that cannot install
/// Bend (Windows), which still runs every scan, lint, build and smoke.
fn ci_allows_no_proofs() -> bool {
    env::var("CI").as_deref() == Ok("true")
        && env::var("GITHUB_ACTIONS").as_deref() == Ok("true")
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

// 1. Source scans. All fail closed, naming the file/line/law.

struct SourceFile {
    path: PathBuf,
    text: String,
    lines: Vec<String>,
}

fn read_sources(root: &Path) -> Result<Vec<SourceFile>, GateError> {
    let mut paths = Vec::new();
    collect_rust(&root.join("crates"), &mut paths)?;
    paths.sort();
    let mut sources = Vec::with_capacity(paths.len());
    for path in paths {
        let text = fs::read_to_string(&path).map_err(|error| gate_io(&path.display().to_string(), error))?;
        let lines = text.lines().map(str::to_owned).collect();
        sources.push(SourceFile { path, text, lines });
    }
    Ok(sources)
}

fn collect_rust(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), GateError> {
    for entry in read_dir(dir, "crates/")? {
        let entry = entry.map_err(|error| gate_io("crates/", error))?;
        let path = entry.path();
        if path.is_dir() {
            collect_rust(&path, out)?;
        } else if path.extension() == Some(OsStr::new("rs")) {
            out.push(path);
        }
    }
    Ok(())
}

fn read_lines(path: &Path) -> Result<Vec<String>, GateError> {
    let text = fs::read_to_string(path).map_err(|error| gate_io(&path.display().to_string(), error))?;
    Ok(text.lines().map(str::to_owned).collect())
}

fn fail(file: &str, line: usize, message: &str) -> GateError {
    eprintln!("{file}:{line}: {message}");
    GateError::new(format!("{file}:{line}"), 1)
}

/// The declared function name on a `fn` line, if this line declares one.
fn fn_name(line: &str) -> Option<String> {
    let mut tokens = line.split_whitespace();
    while let Some(token) = tokens.next() {
        if token == "fn" {
            let next = tokens.next()?;
            return Some(next.split('(').next().unwrap_or(next).trim().to_owned());
        }
    }
    None
}

fn display(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

struct Tag {
    law: String,
    function: String,
    file: PathBuf,
    line: usize,
    /// Tagged fn lives in an `impl`, so it is called as a method/associated fn.
    method: bool,
}

fn step_laws(root: &Path) -> Result<(), GateError> {
    let laws = read_lines(&root.join("spec/LAWS.bend"))?;
    let proofs = read_lines(&root.join("spec/PROOF.bend"))?;

    let mut law_names: Vec<(usize, String)> = Vec::new();
    for (index, line) in laws.iter().enumerate() {
        if let Some(rest) = line.trim().strip_prefix("law ") {
            let name = rest.trim_end_matches(':').trim();
            if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                law_names.push((index + 1, name.to_owned()));
            }
        }
    }
    let mut proof_names: Vec<(usize, String)> = Vec::new();
    for (index, line) in proofs.iter().enumerate() {
        if let Some(rest) = line.trim_start().strip_prefix("def Laws.") {
            let name = rest.split('(').next().unwrap_or(rest).trim();
            proof_names.push((index + 1, name.to_owned()));
        }
    }

    for (line, name) in &law_names {
        if !proof_names.iter().any(|(_, proof)| proof == name) {
            return Err(fail("spec/LAWS.bend", *line, &format!("law {name} has no `def Laws.{name}` proof")));
        }
    }
    for (line, name) in &proof_names {
        if !law_names.iter().any(|(_, law)| law == name) {
            return Err(fail("spec/PROOF.bend", *line, &format!("proof {name} has no `law {name}`")));
        }
    }

    let sources = read_sources(root)?;
    let mut tags = Vec::new();
    for source in &sources {
        let code = code_only(&source.text);
        let impls = impl_ranges(&code);
        let mut pending: Vec<(String, usize)> = Vec::new();
        for (index, line) in source.lines.iter().enumerate() {
            let text = line.trim();
            if let Some(doc) = text.strip_prefix("///") {
                if let Some(name) = doc.trim().strip_prefix("LAW:") {
                    pending.push((name.trim().to_owned(), index + 1));
                }
                continue;
            }
            if text.starts_with("#[") {
                continue;
            }
            if let Some(function) = fn_name(text) {
                let at = index + 1;
                let method = impls
                    .iter()
                    .any(|(start, end)| at >= *start && at <= *end);
                for (law, line) in pending.drain(..) {
                    tags.push(Tag {
                        law,
                        function: function.clone(),
                        file: source.path.clone(),
                        line,
                        method,
                    });
                }
                continue;
            }
            pending.clear();
        }
        if let Some((law, line)) = pending.first() {
            return Err(fail(
                &display(root, &source.path),
                *line,
                &format!("LAW: {law} is not directly above a function"),
            ));
        }
    }

    for tag in &tags {
        if !law_names.iter().any(|(_, law)| law == &tag.law) {
            return Err(fail(
                &display(root, &tag.file),
                tag.line,
                &format!("tag for unknown law {}", tag.law),
            ));
        }
    }

    for (line, name) in &law_names {
        let tagged: Vec<&Tag> = tags.iter().filter(|tag| &tag.law == name).collect();
        let Some(tag) = tagged.first() else {
            return Err(fail(
                "spec/LAWS.bend",
                *line,
                &format!("law {name} has no `/// LAW: {name}` tag on a Rust function"),
            ));
        };
        if tagged.len() > 1 {
            return Err(fail(
                &display(root, &tag.file),
                tag.line,
                &format!("law {name} is tagged on more than one function"),
            ));
        }
        let calls = call_sites(root, &sources, &tag.function, tag.method);
        let Some(site) = calls.iter().find(|site| site.production) else {
            let only = calls
                .first()
                .map(|call| format!("{}:{}", display(root, &call.file), call.line))
                .unwrap_or_else(|| String::from("nowhere"));
            return Err(fail(
                &display(root, &tag.file),
                tag.line,
                &format!(
                    "law {name}: `{}` has no call site in production src (only {only}; examples do not count)",
                    tag.function
                ),
            ));
        };
        println!(
            "{name} -> {} -> {}:{}",
            tag.function,
            display(root, &site.file),
            site.line
        );
        for call in calls.iter().filter(|call| !call.production) {
            println!(
                "    example: {}:{}",
                display(root, &call.file),
                call.line
            );
        }
    }
    Ok(())
}

struct CallSite {
    file: PathBuf,
    line: usize,
    production: bool,
}

/// A call in `crates/*/src/**`, excluding the gate's own sources.
fn is_production(rel: &str) -> bool {
    rel.starts_with("crates/") && rel.contains("/src/") && !rel.starts_with("crates/xtask/")
}

fn call_sites(
    root: &Path,
    sources: &[SourceFile],
    function: &str,
    method: bool,
) -> Vec<CallSite> {
    let mut found = Vec::new();
    for source in sources {
        let code = code_only(&source.text);
        let impls = impl_ranges(&code);
        let bodies: Vec<(usize, usize)> = code
            .iter()
            .enumerate()
            .filter(|(_, line)| fn_name(line).is_some_and(|name| name == function))
            .filter(|(index, _)| {
                let at = index + 1;
                let def_is_method = impls
                    .iter()
                    .any(|(start, end)| at >= *start && at <= *end);
                def_is_method == method
            })
            .filter_map(|(index, _)| body_range(&code, index))
            .collect();
        let rel = display(root, &source.path);
        for (index, line) in code.iter().enumerate() {
            let line_no = index + 1;
            if bodies
                .iter()
                .any(|(start, end)| line_no >= *start && line_no <= *end)
            {
                continue;
            }
            if fn_name(line).is_some_and(|name| name == function) {
                continue;
            }
            // Calls in comments and strings were blanked out by `code_only`.
            if find_call(line, function, method) {
                found.push(CallSite {
                    file: source.path.clone(),
                    line: line_no,
                    production: is_production(&rel),
                });
            }
        }
    }
    found
}

/// `impl` block line ranges (1-based, inclusive).
fn impl_ranges(code: &[String]) -> Vec<(usize, usize)> {
    code.iter()
        .enumerate()
        .filter(|(_, line)| {
            let text = line.trim_start();
            text.starts_with("impl ") || text.starts_with("impl<")
        })
        .filter_map(|(index, _)| body_range(code, index))
        .collect()
}

/// A free fn is called by name or path, never after `.`; a method needs `.` or
/// `::` before it. A same-named method can never satisfy a free-fn law.
fn find_call(line: &str, name: &str, method: bool) -> bool {
    let mut from = 0;
    while let Some(at) = next_match(line, name, from) {
        from = at + 1;
        let before = line.get(..at).and_then(|head| head.chars().next_back());
        if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
            continue;
        }
        let after = line.get(at + name.len()..).unwrap_or("");
        if !after.trim_start().starts_with('(') {
            continue;
        }
        let before = line.get(..at).unwrap_or("").trim_end();
        let receiver_ok = if method {
            before.ends_with('.') || before.ends_with("::")
        } else {
            !before.ends_with('.')
        };
        if receiver_ok {
            return true;
        }
    }
    false
}

/// 1-based inclusive line range of the function body that opens at `fn_line`
/// (0-based). Recursive calls in this range are the fn's own body, not callers.
fn body_range(code: &[String], fn_line: usize) -> Option<(usize, usize)> {
    let mut depth = 0_i32;
    let mut started = false;
    for (index, line) in code.iter().enumerate().skip(fn_line) {
        for c in line.chars() {
            if c == '{' {
                depth += 1;
                started = true;
            } else if c == '}' && started {
                depth -= 1;
                if depth == 0 {
                    return Some((fn_line + 1, index + 1));
                }
            }
        }
    }
    None
}

fn next_match(haystack: &str, needle: &str, from: usize) -> Option<usize> {
    haystack.get(from..)?.find(needle).map(|offset| from + offset)
}

fn has_word(line: &str, word: &str) -> bool {
    let mut from = 0;
    while let Some(at) = next_match(line, word, from) {
        let before = line.get(..at).and_then(|head| head.chars().next_back());
        let after = line
            .get(at + word.len()..)
            .and_then(|tail| tail.chars().next());
        let boundary =
            |c: Option<char>| c.is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        if boundary(before) && boundary(after) {
            return true;
        }
        from = at + 1;
    }
    false
}

/// Source with comments blanked out, one entry per input line. Strings are kept.
fn code_only(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut line = String::new();
    let mut chars = source.chars().peekable();
    let mut in_block = false;
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if c == '\n' {
            out.push(std::mem::take(&mut line));
            continue;
        }
        if in_block {
            if c == '*' && chars.peek() == Some(&'/') {
                chars.next();
                in_block = false;
            }
            line.push(' ');
            continue;
        }
        if in_string {
            if c == '\\' {
                if chars.next().is_some() {
                    line.push(' ');
                }
            } else if c == '"' {
                in_string = false;
            }
            line.push(' ');
            continue;
        }
        if c == '/' {
            match chars.peek() {
                Some('/') => {
                    for rest in chars.by_ref() {
                        if rest == '\n' {
                            break;
                        }
                    }
                    out.push(std::mem::take(&mut line));
                    continue;
                }
                Some('*') => {
                    chars.next();
                    in_block = true;
                    line.push(' ');
                    continue;
                }
                _ => {}
            }
        }
        if c == '"' {
            in_string = true;
        }
        line.push(c);
    }
    out.push(line);
    out
}

fn step_no_tests(root: &Path) -> Result<(), GateError> {
    for source in read_sources(root)? {
        let code = code_only(&source.text);
        if let Some((line, pattern)) = banned_test_attribute(&code) {
            return Err(fail(
                &display(root, &source.path),
                line,
                &format!("unit-test attribute `{pattern}` is banned"),
            ));
        }
        let flat: String = code.join("\n");
        if flat.contains(concat!("prop", "test")) {
            return Err(fail(
                &display(root, &source.path),
                1,
                "unit-test crate `proptest` is banned",
            ));
        }
    }
    let crates = read_dir(&root.join("crates"), "crates/")?;
    for entry in crates {
        let entry = entry.map_err(|error| gate_io("crates/", error))?;
        let tests = entry.path().join("tests");
        if tests.is_dir() {
            return Err(fail(
                &display(root, &tests),
                1,
                "no `tests/` directory under crates/",
            ));
        }
    }
    let mut go_tests = Vec::new();
    collect_named(&root.join("sidecar-go"), "_test.go", &mut go_tests)?;
    if let Some(path) = go_tests.first() {
        return Err(fail(&display(root, path), 1, "no Go `_test.go` files"));
    }
    Ok(())
}

/// First banned test attribute in comment/string-free code, with its 1-based
/// line. Whitespace is removed first, so `#[ test ]` and friends still match.
fn banned_test_attribute(code: &[String]) -> Option<(usize, String)> {
    let mut flat = String::new();
    let mut ends: Vec<usize> = Vec::new();
    for line in code {
        for c in line.chars().filter(|c| !c.is_whitespace()) {
            flat.push(c);
        }
        ends.push(flat.len());
    }
    let line_of = |pos: usize| {
        ends.iter()
            .position(|end| *end > pos)
            .map_or(ends.len(), |index| index + 1)
    };

    for prefix in [
        concat!("#[te", "st"),
        concat!("#[tokio::te", "st"),
        concat!("#[async_std::te", "st"),
    ] {
        if let Some(at) = flat.find(prefix) {
            return Some((line_of(at), prefix.to_owned()));
        }
    }

    for prefix in ["#[cfg(", "#[cfg_attr("] {
        let mut from = 0;
        while let Some(at) = next_match(&flat, prefix, from) {
            from = at + 1;
            let open = at + prefix.len() - 1;
            let Some(close) = matching_paren(&flat, open) else {
                continue;
            };
            let Some(args) = flat.get(open + 1..close) else {
                continue;
            };
            if has_word(args, "test") {
                return Some((line_of(at), format!("{prefix}...test...)")));
            }
        }
    }
    None
}

/// Index of the `)` that closes the `(` at `open`.
fn matching_paren(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0_i32;
    for (offset, c) in text.get(open..)?.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + offset);
                }
            }
            _ => {}
        }
    }
    None
}

fn collect_named(dir: &Path, suffix: &str, out: &mut Vec<PathBuf>) -> Result<(), GateError> {
    for entry in read_dir(dir, "sidecar-go/")? {
        let entry = entry.map_err(|error| gate_io("sidecar-go/", error))?;
        let path = entry.path();
        if path.is_dir() {
            collect_named(&path, suffix, out)?;
        } else if path.file_name().and_then(OsStr::to_str).is_some_and(|name| name.ends_with(suffix)) {
            out.push(path);
        }
    }
    Ok(())
}

fn step_banned(root: &Path) -> Result<(), GateError> {
    const BANNED: [&str; 3] = [
        concat!("unbounded", "_channel"),
        concat!("RefCell", "<"),
        concat!("Arc<Mutex<", "AppState"),
    ];
    const ALLOW_UNSAFE: &str = concat!("#[allow(unsafe", "_code)]");
    const CRATE_FORBID: &str = concat!("#![forbid(unsafe", "_code)]");
    const UNSAFE_FILES: [&str; 2] = [
        "crates/provider-sidecar/src/win32_job.rs",
        "crates/provider-sidecar/src/linux_job.rs",
    ];

    for source in read_sources(root)? {
        let code = code_only(&source.text);
        let file = display(root, &source.path);
        let unsafe_allowed = UNSAFE_FILES.contains(&file.as_str());
        for (index, line) in code.iter().enumerate() {
            for pattern in BANNED {
                if line.contains(pattern) {
                    return Err(fail(&file, index + 1, &format!("banned pattern `{pattern}`")));
                }
            }
            let text = line.trim_start();
            if text.starts_with("#[") {
                if line.contains(ALLOW_UNSAFE) && !unsafe_allowed {
                    return Err(fail(&file, index + 1, "`#[allow(unsafe_code)]` is not allowed here"));
                }
                continue;
            }
            if !has_word(line, "unsafe") {
                continue;
            }
            if !unsafe_allowed {
                return Err(fail(&file, index + 1, "`unsafe` is only allowed in crates/provider-sidecar/src/{win32_job,linux_job}.rs"));
            }
            if !safety_above(&source.lines, index) {
                return Err(fail(
                    &file,
                    index + 1,
                    "every `unsafe` needs a `// SAFETY:` comment directly above it",
                ));
            }
        }
    }

    let crates = read_dir(&root.join("crates"), "crates/")?;
    for entry in crates {
        let entry = entry.map_err(|error| gate_io("crates/", error))?;
        let dir = entry.path();
        let Some(package) = dir.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        if !dir.is_dir() || package == "provider-sidecar" {
            continue;
        }
        let lib = dir.join("src/lib.rs");
        let root_file = if lib.is_file() { lib } else { dir.join("src/main.rs") };
        let text = fs::read_to_string(&root_file).map_err(|error| gate_io(&root_file.display().to_string(), error))?;
        // Comments must not satisfy the attribute: scan the stripped code.
        let code: String = code_only(&text).join("\n");
        if !code.contains(CRATE_FORBID) {
            return Err(fail(
                &display(root, &root_file),
                1,
                "crate root must contain `#![forbid(unsafe_code)]`",
            ));
        }
    }
    Ok(())
}

/// True when the contiguous comment block directly above line `index` starts
/// with `// SAFETY:`.
fn safety_above(lines: &[String], index: usize) -> bool {
    let mut cursor = index;
    let mut top: Option<&str> = None;
    while cursor > 0 {
        cursor -= 1;
        let Some(line) = lines.get(cursor) else {
            break;
        };
        let text = line.trim_start();
        if text.starts_with("//") {
            top = Some(text);
            continue;
        }
        break;
    }
    top.is_some_and(|text| text.starts_with("// SAFETY:"))
}

const RELAY_PAGE: &str = "docs/slack-callback/index.html";
const OAUTH_SOURCE: &str = "crates/provider-slack/src/oauth.rs";

/// The relay page's inline JS allow-list must match `LOOPBACK_PORTS` exactly.
/// The page is static, so a drifting list is the only way its guard can rot.
fn step_relay_allow_list(root: &Path) -> Result<(), GateError> {
    let page = fs::read_to_string(root.join(RELAY_PAGE))
        .map_err(|error| gate_io(RELAY_PAGE, error))?;
    let oauth = fs::read_to_string(root.join(OAUTH_SOURCE))
        .map_err(|error| gate_io(OAUTH_SOURCE, error))?;

    let page_marker = page
        .find("ALLOWED_PORTS")
        .ok_or_else(|| fail(RELAY_PAGE, 1, "no `ALLOWED_PORTS` allow-list"))?;
    let page_ports = numbers_between(&page, page_marker, RELAY_PAGE)
        .map_err(|message| fail(RELAY_PAGE, 1, &message))?;

    let rust_marker = oauth
        .find("pub const LOOPBACK_PORTS")
        .ok_or_else(|| fail(OAUTH_SOURCE, 1, "no `LOOPBACK_PORTS` allow-list"))?;
    let equals = oauth
        .get(rust_marker..)
        .and_then(|tail| tail.find('='))
        .map(|at| rust_marker + at)
        .ok_or_else(|| fail(OAUTH_SOURCE, 1, "`LOOPBACK_PORTS` has no value"))?;
    let rust_ports = numbers_between(&oauth, equals, OAUTH_SOURCE)
        .map_err(|message| fail(OAUTH_SOURCE, 1, &message))?;

    if page_ports != rust_ports {
        return Err(fail(
            RELAY_PAGE,
            1,
            &format!(
                "ALLOWED_PORTS {page_ports:?} does not match LOOPBACK_PORTS {rust_ports:?}"
            ),
        ));
    }
    Ok(())
}

/// Numbers inside the first `[...]` after `start_at`, e.g. a JS or Rust array.
fn numbers_between(text: &str, start_at: usize, what: &str) -> Result<Vec<u16>, String> {
    let open = text
        .get(start_at..)
        .and_then(|tail| tail.find('['))
        .map(|at| start_at + at)
        .ok_or_else(|| format!("{what}: no `[` after the allow-list marker"))?;
    let close = text
        .get(open..)
        .and_then(|tail| tail.find(']'))
        .map(|at| open + at)
        .ok_or_else(|| format!("{what}: no `]` closing the allow-list"))?;
    let inner = text
        .get(open + 1..close)
        .ok_or_else(|| format!("{what}: malformed allow-list"))?;
    let mut ports = Vec::new();
    for part in inner.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let port = part
            .parse::<u16>()
            .map_err(|_| format!("{what}: `{part}` is not a port"))?;
        ports.push(port);
    }
    Ok(ports)
}

// 2. Prove the laws first. Bend is required.


#[cfg(windows)]
fn step_bend(root: &Path) -> Result<(), GateError> {
    let wsl_root = wsl_path(root);
    let script = format!(
        "if command -v bend >/dev/null 2>&1; then BEND=bend;          elif [ -x \"$HOME/.bend/bin/bend\" ]; then BEND=\"$HOME/.bend/bin/bend\";          else echo 'bend not found (bend on PATH or ~/.bend/bin/bend)' >&2; exit 127; fi;          cd {} && \"$BEND\" spec/PROOF.bend --verdict",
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
            .args(["spec/PROOF.bend", "--verdict"])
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
