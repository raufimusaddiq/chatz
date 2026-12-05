# Phase 0 verification gate. Runs the four BLUEPRINT section 9 steps in order
# and exits non-zero on the first failure. Missing optional tools are skipped
# with a clear warning so the Rust gate can still run.

Set-Location (Split-Path -Parent $PSScriptRoot)

function Stop-Gate([string] $step, [int] $code) {
    Write-Host "GATE FAILED: $step (exit $code)" -ForegroundColor Red
    exit $code
}

# 1. Prove the laws first (step 1 of the workflow).
if (Get-Command bend -ErrorAction SilentlyContinue) {
    & bend check spec/LAWS.bend
    if ($LASTEXITCODE -ne 0) { Stop-Gate 'bend check spec/LAWS.bend' $LASTEXITCODE }
} else {
    Write-Warning 'SKIPPED: bend not installed'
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

Write-Host 'GATE PASSED' -ForegroundColor Green
exit 0
