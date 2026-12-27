# Fast start for the Airlink node daemon on Windows.
# Normally started by start-windows.bat (double-click).
#
#   start-windows.bat                 build if needed, then run airlinkd serve
#   start-windows.bat dev             rebuild and restart on source changes
#   start-windows.bat --port 3002     extra flags go to airlinkd serve
#
# The script creates .env with a random key on the first run.

$ErrorActionPreference = "Stop"

$Mode = "serve"
$Rest = @()
for ($i = 0; $i -lt $args.Count; $i++) {
    $arg = [string]$args[$i]
    if ($i -eq 0 -and ($arg -eq "dev" -or $arg -eq "help" -or $arg -eq "-h" -or $arg -eq "--help")) {
        $Mode = $arg
    } else {
        $Rest += $arg
    }
}

if ($Mode -eq "help" -or $Mode -eq "-h" -or $Mode -eq "--help") {
    Write-Host "Usage: start-windows.bat [dev] [airlinkd flags]"
    Write-Host ""
    Write-Host "  (no args)   Build when no binary exists, then start the daemon."
    Write-Host "  dev         Build, then rebuild and restart on source changes."
    Write-Host "  --port N    Serve flags (--port, --data-dir, --debug, --compat, --skip-docker)."
    Write-Host ""
    Write-Host "The daemon reads its settings from .env in the daemon-v2 folder."
    exit 0
}

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$Root = (Resolve-Path (Join-Path $ScriptDir "..")).Path
Set-Location $Root

if (-not (Test-Path ".env")) {
    if (-not (Test-Path "example.env")) {
        Write-Host "example.env is missing in $Root"
        exit 1
    }
    $bytes = New-Object byte[] 16
    [System.Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
    $key = -join ($bytes | ForEach-Object { $_.ToString("x2") })
    $lines = Get-Content "example.env" | ForEach-Object {
        if ($_ -match "^key=") { "key=$key" } else { $_ }
    }
    Set-Content -Path ".env" -Value $lines -Encoding ASCII
    Write-Host "Created .env with a new random key."
}

if ($Mode -eq "dev") {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        Write-Host "cargo is needed to build the daemon in dev mode."
        Write-Host "Install Rust from https://rustup.rs, open a new terminal and run this script again."
        exit 1
    }
    Write-Host "Building Airlinkd (debug)..."
    cargo build
    if ($LASTEXITCODE -ne 0) {
        Write-Host "Build failed."
        exit 1
    }
    $devBin = Join-Path $Root "target\debug\airlinkd.exe"
    Write-Host "Starting Airlinkd dev watch on Windows. Press Ctrl+C to stop."
    & $devBin dev watch
    exit $LASTEXITCODE
}

$bin = $null
foreach ($candidate in @("target\release\airlinkd.exe", "target\debug\airlinkd.exe", "airlinkd.exe")) {
    if (Test-Path $candidate) {
        $bin = Join-Path $Root $candidate
        break
    }
}

if (-not $bin) {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        Write-Host "No airlinkd.exe was found in $Root."
        Write-Host "Install Rust from https://rustup.rs, open a new terminal and run this script again."
        exit 1
    }
    Write-Host "No airlinkd.exe yet. Building Airlinkd (debug)..."
    cargo build
    if ($LASTEXITCODE -ne 0) {
        Write-Host "Build failed."
        exit 1
    }
    $bin = Join-Path $Root "target\debug\airlinkd.exe"
}

foreach ($dir in @("volumes", "backups", "storage", "logs")) {
    if (-not (Test-Path $dir)) {
        New-Item -ItemType Directory -Path $dir | Out-Null
    }
}

Write-Host "Starting Airlinkd on Windows with $bin. Press Ctrl+C to stop."
& $bin serve @Rest
exit $LASTEXITCODE
