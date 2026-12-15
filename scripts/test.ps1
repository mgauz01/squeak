# Runs every check CI runs, locally. Safe to run while Squeak is open: tests use
# the debug build, never the running release executable.
#
#   .\scripts\test.ps1              # format, lint, unit + integration tests
#   .\scripts\test.ps1 -RealModel   # ... plus end-to-end tests on the real speech model
param([switch]$RealModel)

$ErrorActionPreference = 'Stop'
Set-Location (Split-Path -Parent $PSScriptRoot)

function Invoke-Step([string]$Name, [scriptblock]$Command) {
    Write-Host "=== $Name ===" -ForegroundColor Cyan
    & $Command
    if ($LASTEXITCODE -ne 0) { throw "$Name failed" }
}

Invoke-Step 'Formatting' { cargo fmt -- --check }
Invoke-Step 'Clippy' { cargo clippy --target-dir target/clippy --all-targets -- -D warnings }
Invoke-Step 'Unit and integration tests' { cargo test }
if ($RealModel) {
    Invoke-Step 'Real speech model tests' { cargo test --test real_model -- --ignored --nocapture }
}

Write-Host 'All checks passed.' -ForegroundColor Green
