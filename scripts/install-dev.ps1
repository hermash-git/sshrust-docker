# Builds this plugin and copies it where SSHRUST looks for plugins on Windows.
# For testing before it is published. Run from the repository root:
#   powershell -ExecutionPolicy Bypass -File scripts\install-dev.ps1
$ErrorActionPreference = "Stop"
Set-Location (Split-Path -Parent $PSScriptRoot)

rustup target add wasm32-unknown-unknown
cargo build --release --target wasm32-unknown-unknown
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

$dir = Join-Path $env:APPDATA "sshrust\data\plugins\docker"
New-Item -ItemType Directory -Force $dir | Out-Null
Copy-Item "plugin.toml" (Join-Path $dir "plugin.toml") -Force
Copy-Item "target\wasm32-unknown-unknown\release\sshrust_plugin_docker.wasm" (Join-Path $dir "plugin.wasm") -Force
Write-Host "Installed in $dir"
Write-Host "Open SSHRUST > Plugins > Refresh, then authorise the plugin."
