#!/bin/bash
# Moves this deployment from the Node server on Firestore to the Rust server on SQLite.
#
#   deploy/hestia/rust-switch.sh --confirm [--accept-differences] [--allow-prefetch-failure]
#
# Run rust-rehearsal.sh first. The site is down from step 1 until step 6 (about a minute;
# visitors who have the application get its saved copy meanwhile). Steps:
#   1. stop the old server (and with it its scheduler),
#   2. export Firestore to a file with the Node reader,
#   3. import the file into the SQLite database,
#   4. compare the database with Firestore read by the Rust reader (must be equal),
#   5. run one prefetch of the Rust server (must end ok),
#   6. write SERVER_IMPL=rust and DATABASE_PATH to .env and start the Rust server,
#   7. smoke test with the sign-in of a new visitor through Firebase,
#   8. delete the export file (it holds every push token).
# A failure of any step from 1 on undoes everything: .env is restored, the new database is
# moved aside and the old server is started again. Firestore is never written.
# The process is started again by creating it from the hosting's ecosystem.config.js
# (start_process in rust-lib.sh): after `pm2 stop` nothing else brings back pm2's watch of
# restart.txt, and a later deploy would change the files without restarting the server.
#
# --accept-differences       go on when step 4 finds differences (after reading them in
#                            a rehearsal: documents another deployment wrote meanwhile)
# --allow-prefetch-failure   go on when step 5 does not end ok (Bakaláři is down)
. "$(dirname "$0")/rust-lib.sh"

confirm=0; accept_differences=0; allow_prefetch_failure=0
for arg in "$@"; do
    case "$arg" in
        --confirm) confirm=1 ;;
        --accept-differences) accept_differences=1 ;;
        --allow-prefetch-failure) allow_prefetch_failure=1 ;;
        *) fail "unknown argument: $arg" ;;
    esac
done
[ "$confirm" = 1 ] || fail "this stops the running server and moves the data. Run the rehearsal first, then: rust-switch.sh --confirm"

need curl jq "$PM2"
cd "$APP_DIR"
node="$(node_cmd)"
port="$(live_port)"
export_file="$PRIVATE_DIR/firestore-export.jsonl"
stamp="$(timestamp)"
env_backup="$PRIVATE_DIR/env-before-rust-$stamp"
mkdir -p "$LOG_DIR"
log="$LOG_DIR/rust-switch-$stamp.log"
start_log "$log"

switched=0
stopped=0
undo() {
    local code=$?
    trap - EXIT
    trap '' INT TERM HUP    # nothing may stop the way back half-way
    set +e
    if [ "$code" -eq 0 ] && [ "$switched" = 1 ]; then
        printf '\nSWITCHED. This deployment runs the Rust server on %s\nLog: %s\n' "$DB_FILE" "$log"
        finish_log
        exit 0
    fi
    if [ "$stopped" = 1 ]; then
        printf '\n== Undoing: back to the Node server\n'
        "$PM2" stop "$PM2_NAME" >/dev/null 2>&1 || true
        if [ -f "$env_backup" ]; then cp -p "$env_backup" .env && info ".env restored"; fi
        if [ -e "$DB_FILE" ]; then
            aside="$DATA_DIR/failed-$stamp"
            mkdir -p "$aside" && mv "$DB_FILE"* "$aside"/ && info "the new database was moved to $aside (it holds push tokens: delete it after a look)"
        fi
        rm -f "$export_file"
        start_process || true
        if wait_for_http "http://127.0.0.1:$port/api/status" "$NODE_START_WAIT"; then
            printf '\nNOT SWITCHED, and undone: the Node server runs again as before.\n'
            watch_note
        else
            printf '\nNOT SWITCHED, and the Node server does not answer yet: see %s/nodejs-out.log and pm2 ls\n' "$LOG_DIR"
        fi
    else
        printf '\nNOT SWITCHED. Nothing was changed.\n'
    fi
    printf 'Log: %s\n' "$log"
    finish_log
    exit 1
}
trap undo EXIT

say "Before anything is changed"
[ -f .env ] || fail "$APP_DIR/.env is missing"
require_build
info "node: $("$node" --version) ($node), pm2 process: $PM2_NAME, port: $port"
[ "$(env_value SERVER_IMPL)" != rust ] || fail ".env already says SERVER_IMPL=rust: this deployment was switched"
env_has DATABASE_PATH && fail ".env already has DATABASE_PATH: remove the line (the switch writes it) or finish the earlier attempt by hand"
case "$DB_FILE" in *"'"*) fail "the path of the database contains a quote: $DB_FILE";; esac
[ -e "$DB_FILE" ] && fail "$DB_FILE exists: an earlier attempt left it. Look at it, then move it away"
[ -e "$export_file" ] && fail "$export_file exists: an earlier attempt left it (it holds push tokens). Delete it"
grep -q '"start": *"sh deploy/hestia/start.sh"' package.json || fail "package.json does not start through deploy/hestia/start.sh: this checkout is not the version with the Rust server"
"$PM2" describe "$PM2_NAME" >/dev/null 2>&1 || fail "pm2 has no process '$PM2_NAME' (pass PM2_NAME=<name>)"
wait_for_http "http://127.0.0.1:$port/api/status" 5 || fail "the running server does not answer on port $port: fix that first, the switch needs a healthy start"
if [ -n "$(git status --porcelain 2>/dev/null)" ]; then info "NOTE: the checkout has local changes (git status)"; fi

db_env=(env "DATABASE_PATH=$DB_FILE" STORE=sqlite RUN_SCHEDULER=0 RUN_REMINDERS=0)

say "1/8 Stop the old server ($(date '+%H:%M:%S'))"
stopped=1
"$PM2" stop "$PM2_NAME" >/dev/null
wait_for_port_closed "$port" 30 || fail "port $port is still open after pm2 stop"
info "stopped; the site is down from now"

say "2/8 Export of Firestore"
"$node" scripts/export-firestore.js "$export_file"

say "3/8 Import into $DB_FILE"
mkdir -p "$DATA_DIR" && chmod 700 "$DATA_DIR"
"${db_env[@]}" "$BIN_DIR/import_firestore" --from-file "$export_file" --dry-run
"${db_env[@]}" "$BIN_DIR/import_firestore" --from-file "$export_file"

say "4/8 Comparison with Firestore read by the Rust reader"
set +e
"${db_env[@]}" "$BIN_DIR/import_firestore" --check
check=$?
set -e
if [ "$check" = 3 ] && [ "$accept_differences" = 1 ]; then
    info "differences accepted (--accept-differences)"
elif [ "$check" != 0 ]; then
    fail "the database is not equal to Firestore (exit $check). Nothing is lost: read the differences above; --accept-differences goes on when they are documents another deployment wrote meanwhile"
fi

say "5/8 One prefetch of the Rust server"
set +e
"${db_env[@]}" RUN_TRIGGER=manual RUST_LOG=warn "$BIN_DIR/run_prefetch" | tee "$PRIVATE_DIR/.rust-switch-prefetch.$$"
set -e
prefetch_ok=0
grep -q '^Prefetch status: ok ' "$PRIVATE_DIR/.rust-switch-prefetch.$$" && prefetch_ok=1
rm -f "$PRIVATE_DIR/.rust-switch-prefetch.$$"
if [ "$prefetch_ok" != 1 ]; then
    [ "$allow_prefetch_failure" = 1 ] || fail "the prefetch did not end ok. If Bakaláři is down, try later or pass --allow-prefetch-failure"
    info "NOTE: the prefetch did not end ok; going on (--allow-prefetch-failure)"
fi

say "6/8 Start the Rust server"
cp -p .env "$env_backup"
rm -f "$RUST_DIR/server.pid"
printf '\n# The Rust server and its SQLite file (deploy/hestia/rust-switch.sh, %s). To go back: deploy/hestia/rust-back.sh\nDATABASE_PATH=\047%s\047\nSERVER_IMPL=rust\n' "$stamp" "$DB_FILE" >> .env
start_process
wait_for_http "http://127.0.0.1:$port/api/status" "$RUST_START_WAIT" || fail "the Rust server does not answer on port $port within $RUST_START_WAIT s"
info "answers on port $port ($(date '+%H:%M:%S')); the site is up again"

say "7/8 Smoke test"
"$APP_DIR/deploy/hestia/rust-smoke.sh" "http://127.0.0.1:$port" --sign-in
rust_pid="$(running_rust_server)"
[ -n "$rust_pid" ] || fail "port $port answers, but not from the Rust server started by deploy/hestia/start-rust.sh"
memory=""
[ -r "/proc/$rust_pid/status" ] && memory=", $(awk '/VmRSS/ {printf "%.1f MiB", $2/1024}' "/proc/$rust_pid/status") of memory"
info "the Rust server is process $rust_pid$memory"

say "8/8 Delete the export file"
rm -f "$export_file"
info "deleted"
switched=1

say "What is left for you"
info "- If the old address on Vercel is not a proxy to this server yet (DEPLOYMENT.md 4.13,"
info "  step 4), it serves a Firestore that nobody updates any more: switch it over now."
info "- Backups of the database: add deploy/hestia/rust-backup.sh to the cron of the hosting."
info "- .env before the switch is kept in $env_backup"
info "- To go back to the Node server: deploy/hestia/rust-back.sh --confirm"
watch_note
