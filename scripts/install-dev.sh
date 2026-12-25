#!/bin/sh
# Builds this plugin and copies it where SSHRUST looks for plugins on Linux and macOS.
# For testing before it is published. Run from anywhere:  sh scripts/install-dev.sh
set -eu
cd "$(dirname "$0")/.."

rustup target add wasm32-unknown-unknown
cargo build --release --target wasm32-unknown-unknown

if [ "$(uname)" = Darwin ]; then
    root="$HOME/Library/Application Support/sshrust/plugins"
else
    root="${XDG_DATA_HOME:-$HOME/.local/share}/sshrust/plugins"
fi
mkdir -p "$root/docker"
cp plugin.toml "$root/docker/plugin.toml"
cp target/wasm32-unknown-unknown/release/sshrust_plugin_docker.wasm "$root/docker/plugin.wasm"
echo "Installed in $root/docker"
echo "Open SSHRUST > Plugins > Refresh, then authorise the plugin."
