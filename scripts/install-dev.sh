#!/bin/sh
# Builds this plugin and copies it where Roselet (formerly SSHRUST) looks for plugins on Linux
# and macOS. For testing before it is published. Run from anywhere:  sh scripts/install-dev.sh
set -eu
cd "$(dirname "$0")/.."

rustup target add wasm32-unknown-unknown
cargo build --release --target wasm32-unknown-unknown

if [ "$(uname)" = Darwin ]; then
    base="$HOME/Library/Application Support"
else
    base="${XDG_DATA_HOME:-$HOME/.local/share}"
fi
# At its first start, Roselet copies the SSHRUST folder, but only if its own is absent or empty.
# Creating it here first would make Roselet skip the user's data.
has_content() { [ -n "$(ls -A "$1" 2>/dev/null)" ]; }
app=roselet
if ! has_content "$base/roselet" && has_content "$base/sshrust"; then
    app=sshrust
fi
dir="$base/$app/plugins/docker"
mkdir -p "$dir"
cp plugin.toml "$dir/plugin.toml"
cp target/wasm32-unknown-unknown/release/roselet_plugin_docker.wasm "$dir/plugin.wasm"
echo "Installed in $dir"
echo "Open the app > Plugins > Refresh, then authorise the plugin."
