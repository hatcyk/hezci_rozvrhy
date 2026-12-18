#!/bin/bash
# Takes this deployment back from the Rust server to the Node server on Firestore.
#
#   deploy/hestia/rust-back.sh --confirm
#
# Firestore is as the switch left it (plus what another deployment wrote): everything the
# visitors did on the Rust server since (subscriptions, favourites, settings, new users)
# stays only in the SQLite file and does not come back with the Node server. The file is
# kept where it is.
. "$(dirname "$0")/rust-lib.sh"

[ "${1:-}" = "--confirm" ] || fail "this returns to the Node server and to the data of the day of the switch: rust-back.sh --confirm"
need curl "$PM2"
cd "$APP_DIR"
port="$(live_port)"
[ "$(env_value SERVER_IMPL)" = rust ] || fail ".env does not say SERVER_IMPL=rust: this deployment runs the Node server already"
mkdir -p "$LOG_DIR"
log="$LOG_DIR/rust-back-$(timestamp).log"
start_log "$log"
trap 'code=$?; trap - EXIT; printf "Log: %s\n" "$log"; finish_log; exit "$code"' EXIT

say "Stop the Rust server"
"$PM2" stop "$PM2_NAME" >/dev/null
wait_for_port_closed "$port" 30 || fail "port $port is still open after pm2 stop"

say "Settings"
backup="$PRIVATE_DIR/env-before-back-$(timestamp)"
cp -p .env "$backup"
grep -v -E '^SERVER_IMPL=' "$backup" > .env
info "SERVER_IMPL removed from .env (the previous file is $backup); DATABASE_PATH stays, the Node server ignores it"

say "Start the Node server"
"$PM2" restart "$PM2_NAME" >/dev/null
wait_for_http "http://127.0.0.1:$port/api/status" "$NODE_START_WAIT" || fail "the Node server does not answer on port $port: see $LOG_DIR/nodejs-out.log"
info "the Node server answers on port $port"
info "The SQLite file stays in $DATA_DIR. A later switch needs it moved away first."
