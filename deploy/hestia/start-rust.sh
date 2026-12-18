#!/bin/sh
# Starts the Rust server of this deployment: the build that ../rust/current points at
# (installed by rust-install.sh), in the application directory, where it reads .env and
# serves public/. Run by start.sh (`npm start`) or directly by the process manager.
cd "$(dirname "$0")/../.." || exit 1
BIN="${RUST_SERVER_BIN:-../rust/current/server}"
if [ ! -x "$BIN" ]; then
    echo "[rust] $BIN is missing: install a build with deploy/hestia/rust-install.sh (DEPLOYMENT.md 4.13)" >&2
    sleep 30    # the process manager restarts at once: do not spin
    exit 1
fi
# The pid stays the same across exec: the file names the server (rust-lib.sh, running_rust_server).
echo $$ > ../rust/server.pid 2>/dev/null || true
exec "$BIN"
