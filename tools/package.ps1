# Builds a portable release package: runs release tests, compiles an optimized binary,
# and creates dist\Clipr-<version>.zip (clipr.exe + README.txt + CHANGELOG.md).
# Usage: powershell -ExecutionPolicy Bypass -File tools\package.ps1 [-SkipTests]
param([switch]$SkipTests)
$ErrorActionPreference = "Stop"
$root = Resolve-Path "$PSScriptRoot\.."
Push-Location $root
try {
    $version = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"').Matches[0].Groups[1].Value
    if (-not $SkipTests) {
        cargo test --release --quiet
        if ($LASTEXITCODE -ne 0) { throw "tests failed" }
    }
    cargo build --release --quiet
    if ($LASTEXITCODE -ne 0) { throw "build failed" }

    $stage = Join-Path $root "dist\Clipr-$version"
    if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
    New-Item -ItemType Directory -Force $stage | Out-Null
    Copy-Item target\release\clipr.exe $stage
    Copy-Item CHANGELOG.md (Join-Path $stage "CHANGELOG.md")
    @"
Clipr $version — lightweight native game replay recorder for Windows 11

1. Place clipr.exe anywhere you like (e.g. Documents\Clipr) and run it.
2. Press Alt+F10 in-game to save the last 30 seconds to Videos\Clipr.
   Press Alt+F11 to save a full-resolution PNG screenshot.
   If a hotkey is already taken (e.g. NVIDIA Overlay), change it in Settings.
3. Open Settings to configure video codec (H.264/HEVC/AV1), audio devices,
   game-only audio (Process Loopback), Push-to-Talk, auto-record, storage cap,
   link sharing, Start Menu shortcut, and Windows autostart.

Uninstall: disable Autostart and Start Menu in Settings, quit Clipr from the
system tray icon, then delete clipr.exe and %APPDATA%\Clipr.

Portable, local-first, zero telemetry, zero forced accounts.
"@ | Set-Content -Encoding utf8 (Join-Path $stage "README.txt")

    $zip = Join-Path $root "dist\Clipr-$version.zip"
    if (Test-Path $zip) { Remove-Item $zip -Force }
    Compress-Archive -Path "$stage\*" -DestinationPath $zip
    $hash = (Get-FileHash $zip -Algorithm SHA256).Hash
    "{0}  ({1:N1} MB)`nSHA-256 : {2}" -f $zip, ((Get-Item $zip).Length / 1MB), $hash
}
finally {
    Pop-Location
}
