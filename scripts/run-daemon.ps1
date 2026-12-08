<#
.SYNOPSIS
    Build and run the whatsrust daemon, with the variables from `.env` loaded.

.DESCRIPTION
    - Loads KEY=VALUE lines from `.env` in the repo root (variables already set in the shell win).
    - Sets a default RUST_LOG when none is set.
    - Builds the daemon (cargo build), then runs it. Extra arguments go to whatsrust.exe.

.EXAMPLE
    .\scripts\run-daemon.ps1            # build (debug) and run
    .\scripts\run-daemon.ps1 -Restart   # stop a running daemon first
    .\scripts\run-daemon.ps1 -NoBuild   # run the last build as is
    .\scripts\run-daemon.ps1 -Release   # optimized build
#>
param(
    [switch]$Release,
    [switch]$NoBuild,
    [switch]$Restart,
    [Parameter(ValueFromRemainingArguments = $true)][string[]]$DaemonArgs
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

# --- .env ------------------------------------------------------------------------------
$envFile = Join-Path $root '.env'
if (Test-Path $envFile) {
    foreach ($line in Get-Content $envFile) {
        $t = $line.Trim()
        if (-not $t -or $t.StartsWith('#') -or -not $t.Contains('=')) { continue }
        $name, $value = $t.Split('=', 2)
        $name = $name.Trim() -replace '^export\s+', ''
        $value = $value.Trim().Trim('"').Trim("'")
        if (-not [Environment]::GetEnvironmentVariable($name)) {
            [Environment]::SetEnvironmentVariable($name, $value)
        }
    }
    Write-Host "Loaded .env" -ForegroundColor DarkGray
}

if (-not $env:RUST_LOG) {
    $env:RUST_LOG = 'info,whatsapp_rust::pdo=debug,whatsapp_rust::history_sync=debug,whatsapp_rust::message=debug'
}

# --- a daemon already running locks the .exe and the database --------------------------
$profileDir = if ($Release) { 'release' } else { 'debug' }
$exe = Join-Path $root "target\$profileDir\whatsrust.exe"
$running = Get-Process whatsrust -ErrorAction SilentlyContinue | Where-Object { $_.Path -like "$root\target\*" }
if ($running) {
    if (-not $Restart) {
        Write-Host "whatsrust is already running (PID $($running.Id -join ', '))." -ForegroundColor Yellow
        Write-Host "Stop it (Ctrl+C in its window) or run again with -Restart." -ForegroundColor Yellow
        exit 1
    }
    Write-Host "Stopping running daemon (PID $($running.Id -join ', '))..." -ForegroundColor Yellow
    $running | Stop-Process -Force
    $running | Wait-Process -Timeout 15 -ErrorAction SilentlyContinue
}

# --- build ------------------------------------------------------------------------------
if (-not $NoBuild) {
    $cargoArgs = @('build', '-p', 'whatsrust', '--bin', 'whatsrust')
    if ($Release) { $cargoArgs += '--release' }
    & cargo @cargoArgs
    if ($LASTEXITCODE -ne 0) { Write-Host 'Build failed.' -ForegroundColor Red; exit $LASTEXITCODE }
}

# --- transcription status ---------------------------------------------------------------
$whisperKey = if ($env:WHISPER_API_KEY) { $env:WHISPER_API_KEY } else { $env:OPENAI_API_KEY }
if ($env:WHISPER_AUTO -in @('0', 'false', 'off', 'no')) {
    Write-Host 'Audio transcription: off (WHISPER_AUTO)' -ForegroundColor DarkGray
} elseif ($whisperKey -or $env:WHISPER_CMD) {
    $url = if ($env:WHISPER_API_URL) { $env:WHISPER_API_URL } else { 'OpenAI Whisper' }
    Write-Host "Audio transcription: on ($url)" -ForegroundColor DarkGray
} else {
    Write-Host 'Audio transcription: not configured (set WHISPER_API_URL / WHISPER_API_KEY in .env)' -ForegroundColor DarkGray
}

& $exe @DaemonArgs
exit $LASTEXITCODE
