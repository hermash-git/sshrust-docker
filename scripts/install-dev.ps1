# Builds this plugin and copies it where Roselet (formerly SSHRUST) looks for plugins on Windows.
# For testing before it is published. Run from the repository root:
#   powershell -ExecutionPolicy Bypass -File scripts\install-dev.ps1
$ErrorActionPreference = "Stop"
Set-Location (Split-Path -Parent $PSScriptRoot)

rustup target add wasm32-unknown-unknown
cargo build --release --target wasm32-unknown-unknown
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

# At its first start, Roselet copies the SSHRUST folder, but only if its own is absent or empty.
# Creating it here first would make Roselet skip the user's data.
function Test-Content($path) {
    (Test-Path $path) -and [bool](Get-ChildItem -Force $path | Select-Object -First 1)
}
$new = Join-Path $env:APPDATA "roselet\data"
$old = Join-Path $env:APPDATA "sshrust\data"
$data = $new
if (-not (Test-Content $new) -and (Test-Content $old)) { $data = $old }

$dir = Join-Path $data "plugins\docker"
New-Item -ItemType Directory -Force $dir | Out-Null
Copy-Item "plugin.toml" (Join-Path $dir "plugin.toml") -Force
Copy-Item "target\wasm32-unknown-unknown\release\sshrust_plugin_docker.wasm" (Join-Path $dir "plugin.wasm") -Force
Write-Host "Installed in $dir"
Write-Host "Open the app > Plugins > Refresh, then authorise the plugin."
