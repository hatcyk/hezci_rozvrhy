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
# One malloc arena. glibc gives every thread an arena of its own and returns little of a
# freed one to the system. A collection needs tens of MB for a few seconds, each time on
# other threads, so the process went from 78 MB after the first collection to 171 MB after
# ten (19 December 2026) with nothing live behind it: the same cycles repeated locally keep
# the live heap flat. With one arena a collection reuses what the previous one freed.
export MALLOC_ARENA_MAX="${MALLOC_ARENA_MAX:-1}"
# The pid stays the same across exec: the file names the server (rust-lib.sh, running_rust_server).
echo $$ > ../rust/server.pid 2>/dev/null || true
exec "$BIN"
