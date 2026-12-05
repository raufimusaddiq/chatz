# Phase 0 verification gate. Runs the BLUEPRINT section 9 steps in order,
# plus a runtime SQL smoke check, and exits non-zero on the first failure.
# Bend 2 runs inside WSL (it does not run natively on Windows); missing
# optional tools are skipped with a warning so the rest of the gate can run.

# Rune's Windows GNU build needs MSYS2 binutils (dlltool) on PATH. The MSVC
# toolchain does not, so this is a no-op there; it never overrides an existing entry.
$msysBin = 'C:\msys64\ucrt64\bin'
if ((Test-Path $msysBin) -and (($env:PATH -split ';') -notcontains $msysBin)) {
    $env:PATH = "$msysBin;$env:PATH"
}

$root = (Resolve-Path (Split-Path -Parent $PSScriptRoot)).Path
Set-Location $root

# Translate C:\... (or D:\...) to the WSL /mnt/<drive>/... form.
$drive = $root.Substring(0, 1).ToLower()
$tail = $root.Substring(2) -replace '\\', '/'
$wslRoot = "/mnt/$drive$tail"

function Stop-Gate([string] $step, [int] $code) {
    Write-Host "GATE FAILED: $step (exit $code)" -ForegroundColor Red
    exit $code
}

# 1. Prove the laws first (step 1 of the workflow). Bend lives in WSL.
if (Get-Command wsl -ErrorAction SilentlyContinue) {
    & wsl -e bash -c 'test -x ~/.bend/bin/bend'
    if ($LASTEXITCODE -eq 0) {
        & wsl -e bash -c "cd '$wslRoot' && ~/.bend/bin/bend spec/PROOF.bend"
        if ($LASTEXITCODE -ne 0) { Stop-Gate 'bend spec/PROOF.bend' $LASTEXITCODE }
    } else {
        Write-Warning 'SKIPPED: bend not installed'
    }
} else {
    Write-Warning 'SKIPPED: bend not installed (WSL unavailable)'
}

# 2. Strict static analysis, zero-panic lints included.
& cargo clippy --workspace --all-targets -- -D warnings -D clippy::unwrap_used -D clippy::expect_used -D clippy::panic -D clippy::indexing_slicing
if ($LASTEXITCODE -ne 0) { Stop-Gate 'cargo clippy' $LASTEXITCODE }

# 3. Go sidecar vet.
if (Get-Command go -ErrorAction SilentlyContinue) {
    Push-Location sidecar-go
    & go vet ./...
    $goCode = $LASTEXITCODE
    Pop-Location
    if ($goCode -ne 0) { Stop-Gate 'go vet ./...' $goCode }
} else {
    Write-Warning 'SKIPPED: go not installed'
}

# 4. Release the workspace build.
& cargo build --workspace
if ($LASTEXITCODE -ne 0) { Stop-Gate 'cargo build --workspace' $LASTEXITCODE }

# 5. Runtime SQL self-check (schema, L1 guard, L2 upsert, FTS5, paging).
& cargo run -p chat-core --example store_smoke
if ($LASTEXITCODE -ne 0) { Stop-Gate 'cargo run -p chat-core --example store_smoke' $LASTEXITCODE }

# 6. Runtime auth state machine + provider wiring check (LDD rule -> reducer).
& cargo run -p provider-telegram --example auth_flow_smoke
if ($LASTEXITCODE -ne 0) { Stop-Gate 'cargo run -p provider-telegram --example auth_flow_smoke' $LASTEXITCODE }

Write-Host 'GATE PASSED' -ForegroundColor Green
exit 0
