#!/bin/bash
# Shared by the rust-*.sh scripts of this directory (sourced, never run).
#
# Layout of a deployment on the hosting (DEPLOYMENT.md 4.13), APP = private/nodeapp:
#   APP/.env                          settings of both servers
#   APP/../rust/releases/<build>/     installed builds of the Rust server
#   APP/../rust/current               -> the build in use
#   APP/../data/lepsi-rozvrh.db       the SQLite file of the Rust server
#   APP/../backups/                   copies of that file (rust-backup.sh)
#   APP/../logs/                      logs of the hosting and of these scripts
# Everything outside APP is outside the git checkout and outside the web root.

set -euo pipefail
umask 077

APP_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
PRIVATE_DIR="$(dirname "$APP_DIR")"
RUST_DIR="${RUST_DIR:-$PRIVATE_DIR/rust}"
BIN_DIR="$RUST_DIR/current"
DATA_DIR="${DATA_DIR:-$PRIVATE_DIR/data}"
DB_FILE="$DATA_DIR/lepsi-rozvrh.db"
BACKUP_DIR="${BACKUP_DIR:-$PRIVATE_DIR/backups}"
LOG_DIR="${LOG_DIR:-$PRIVATE_DIR/logs}"
# The process of this deployment in pm2 and its public address: the hosting names both after
# the domain directory (~/web/<domain>/private/nodeapp).
PM2_NAME="${PM2_NAME:-$(basename "$(dirname "$PRIVATE_DIR")")}"
SITE_ORIGIN="${SITE_ORIGIN:-https://$PM2_NAME}"
PM2="${PM2:-pm2}"
# How long a restarted server may take to answer (seconds). A plain restart takes a second
# or two; the Node server gets more, as the hosting may reinstall its dependencies first.
RUST_START_WAIT="${RUST_START_WAIT:-60}"
NODE_START_WAIT="${NODE_START_WAIT:-240}"

say()  { printf '\n== %s\n' "$*"; }
info() { printf '   %s\n' "$*"; }
fail() { printf '\nFAILED: %s\n' "$*" >&2; exit 1; }
need() { local c; for c in "$@"; do command -v "$c" >/dev/null 2>&1 || fail "the command '$c' is missing"; done; }

# start_log <file>: from here on everything the script prints goes to the file and to the
# terminal. The copy is made by a process that ignores a lost connection and an interrupt,
# so a terminal that went away can never stop the script half-way (a write to a closed
# terminal would end it between two steps). A hang-up does not stop the script either: it
# finishes, and the file tells how.
LOG_PID=""
start_log() {
    : > "$1"
    trap '' HUP
    exec > >(trap '' INT HUP TERM PIPE
             while IFS= read -r line || [ -n "$line" ]; do
                 printf '%s\n' "$line" >> "$1"
                 printf '%s\n' "$line" 2>/dev/null || true
             done) 2>&1
    LOG_PID="${!:-}"
}
# finish_log: lets the copy catch up with the last lines before the script ends.
finish_log() {
    exec >&- 2>&-
    if [ -n "$LOG_PID" ]; then wait "$LOG_PID" 2>/dev/null || true; else sleep 0.3; fi
}

# The value of a simple setting in .env (a port, a word): the last line of the key, without
# quotes around it, a trailing comment or a carriage return; empty when the key is absent.
# Not for secrets or values with spaces: those are read by the servers themselves.
env_value() {
    [ -f "$APP_DIR/.env" ] || return 0
    sed -n "s/^$1=//p" "$APP_DIR/.env" | tail -n 1 | sed 's/[[:space:]]*#.*$//' | tr -d "\"'\r" | sed 's/[[:space:]]*$//'
}
env_has() { [ -f "$APP_DIR/.env" ] && grep -Eq "^$1=" "$APP_DIR/.env"; }

# The port the hosting gives this deployment (its line in .env).
live_port() {
    local port="${PORT_LIVE:-$(env_value PORT)}"
    [ -n "$port" ] || fail "PORT is not in .env; pass PORT_LIVE=<port of the deployment>"
    printf '%s' "$port"
}

port_open() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }

# wait_for_http <url> <seconds>: true once the URL answers 200.
wait_for_http() {
    local tries=$(( $2 * 2 )) i
    for (( i = 0; i < tries; i++ )); do
        [ "$(curl -s -o /dev/null -m 3 -w '%{http_code}' "$1" 2>/dev/null || true)" = 200 ] && return 0
        sleep 0.5
    done
    return 1
}

# wait_for_port_closed <port> <seconds>
wait_for_port_closed() {
    local tries=$(( $2 * 2 )) i
    for (( i = 0; i < tries; i++ )); do
        port_open "$1" || return 0
        sleep 0.5
    done
    return 1
}

# Node of the application, for the export (the Node reader of Firestore). The system `node`
# may be too old for the dependencies, so in this order: NODE, the directory the hosting's
# process runs with (PATH in its ecosystem.config.js), the hosting's Node of the version
# package.json asks for, and only then whatever `node` is on the PATH.
node_cmd() {
    if [ -n "${NODE:-}" ]; then printf '%s' "$NODE"; return; fi
    local dir="" file major
    for file in "$APP_DIR/ecosystem.config.js" "$PRIVATE_DIR/ecosystem.config.js"; do
        [ -f "$file" ] || continue
        dir="$(sed -n 's#.*PATH: *["'"'"']\(/opt/nodejs/[0-9]*/bin\).*#\1#p' "$file" | head -n 1)"
        [ -n "$dir" ] && break
    done
    if [ -z "$dir" ]; then
        major="$(sed -n 's/.*"node": *"[^0-9]*\([0-9][0-9]*\).*/\1/p' "$APP_DIR/package.json" 2>/dev/null | head -n 1)"
        [ -n "$major" ] && dir="/opt/nodejs/$major/bin"
    fi
    if [ -n "$dir" ] && [ -x "$dir/node" ]; then printf '%s' "$dir/node"; else printf 'node'; fi
}

# The configuration the hosting starts the process from, if one names it.
ecosystem_file() {
    local file
    for file in "${PM2_ECOSYSTEM:-}" "$APP_DIR/ecosystem.config.js" "$PRIVATE_DIR/ecosystem.config.js"; do
        [ -n "$file" ] && [ -f "$file" ] && grep -q -F "$PM2_NAME" "$file" || continue
        printf '%s' "$file"
        return 0
    done
    return 1
}

# Starts the process that `pm2 stop` stopped. A stop also ends pm2's watch of files (the
# hosting restarts the application when restart.txt changes) and no restart starts it
# again, not even one from the configuration: only a process created from it watches. So
# the process is deleted and created from the hosting's configuration. Where no such file
# is found it is restarted and watch_note tells that the watch, if there was one, is gone.
WATCH_LOST=0
start_process() {
    local file
    if file="$(ecosystem_file)"; then
        "$PM2" delete "$PM2_NAME" >/dev/null 2>&1 || true
        if ! "$PM2" start "$file" --only "$PM2_NAME" >/dev/null; then
            info "pm2 did not create the process: by hand, pm2 start $file --only $PM2_NAME"
            return 1
        fi
    else
        WATCH_LOST=1
        "$PM2" restart "$PM2_NAME" >/dev/null
    fi
}
watch_note() {
    [ "$WATCH_LOST" = 1 ] || return 0
    info "NOTE: pm2 stop ended pm2's watch of files and no ecosystem.config.js that names '$PM2_NAME' was found."
    info "  If the hosting restarts the application when restart.txt changes, create the process again:"
    info "  pm2 delete $PM2_NAME && pm2 start <its configuration> --only $PM2_NAME"
}

# The installed build, or a failure that says how to install one.
require_build() {
    [ -x "$BIN_DIR/server" ] || fail "no build of the Rust server is installed ($BIN_DIR): run deploy/hestia/rust-install.sh <archive>"
    local tool
    for tool in server import_firestore check_push run_prefetch; do
        [ -x "$BIN_DIR/$tool" ] || fail "the installed build has no '$tool'"
    done
    "$BIN_DIR/server" --version || fail "the installed server does not run on this machine"
}

# The process of this deployment that runs the Rust server: its pid, or nothing.
# start-rust.sh writes its pid to ../rust/server.pid before it becomes the server, so the
# file names the process that `npm start` turned into the Rust server. The command line
# cannot tell (the server is started through the `current` link) and the name neither (a
# neighbour may run a `server` too).
running_rust_server() {
    local pid
    pid="$(cat "$RUST_DIR/server.pid" 2>/dev/null || true)"
    case "$pid" in ''|*[!0-9]*) return 0 ;; esac
    kill -0 "$pid" 2>/dev/null || return 0
    if [ -e "/proc/$pid/cwd" ] && [ "$(readlink "/proc/$pid/cwd")" != "$APP_DIR" ]; then return 0; fi
    printf '%s' "$pid"
}

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

timestamp() { date +%Y%m%d-%H%M%S; }

# The mode of a file as three octal digits (GNU and BSD stat).
file_mode() { stat -c '%a' "$1" 2>/dev/null || stat -f '%Lp' "$1"; }
