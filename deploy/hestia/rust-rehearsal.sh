#!/bin/bash
# Dress rehearsal of the move to the Rust server, on a copy, with the old server running.
#
#   deploy/hestia/rust-rehearsal.sh
#
# Does everything the switch does, but into a scratch database and on a spare port:
#   1. exports Firestore to a file (read only, the Node reader),
#   2. imports the file into a scratch SQLite database and compares it with Firestore read
#      by the Rust reader,
#   3. runs one prefetch of the Rust server against Bakaláři into that database and
#      compares the timetables with those the Node server stored,
#   4. starts the Rust server on a spare port (no scheduler) and signs a new visitor in
#      through the real Firebase,
#   5. asks FCM to validate (never deliver) a notification for stored device tokens.
# Nothing the visitors use is touched: Firestore is only read, nothing is delivered, the
# running server and its port are left alone. Side effects: one extra round of page
# downloads from Bakaláři (as a regular prefetch), and one empty user in Firebase Auth.
# The scratch directory holds push tokens and is removed at the end, pass or fail
# (KEEP_REHEARSAL=1 keeps it for a look; delete it yourself afterwards).
#
# Exit code: 0 everything passed, 1 a step failed, 3 passed with differences to read.
. "$(dirname "$0")/rust-lib.sh"

STAGING_PORT="${STAGING_PORT:-3902}"
need curl jq
require_build >/dev/null
node="$(node_cmd)"
cd "$APP_DIR"
[ -f .env ] || fail "$APP_DIR/.env is missing"

scratch="$PRIVATE_DIR/rehearsal-$(timestamp)"
mkdir -m 700 "$scratch"
mkdir -p "$LOG_DIR"
log="$LOG_DIR/rust-rehearsal-$(timestamp).log"
start_log "$log"

server_pid=""
notes=0
cleanup() {
    local code=$?
    trap - EXIT
    trap '' INT TERM HUP
    set +e
    [ -n "$server_pid" ] && kill "$server_pid" 2>/dev/null && wait "$server_pid" 2>/dev/null
    if [ "${KEEP_REHEARSAL:-0}" = 1 ]; then
        printf '\nKept %s (it holds push tokens: rm -rf it when done)\n' "$scratch"
    else
        rm -rf "$scratch"
    fi
    if [ "$code" -eq 0 ] && [ "$notes" -gt 0 ]; then code=3; fi
    case "$code" in
        0) printf '\nREHEARSAL PASSED. The switch itself: deploy/hestia/rust-switch.sh --confirm\n' ;;
        3) printf '\nREHEARSAL PASSED WITH %s NOTE(S): read the lines marked NOTE above before the switch.\n' "$notes" ;;
        *) printf '\nREHEARSAL FAILED at the step above. Nothing in production was changed.\n' ;;
    esac
    printf 'Log: %s\n' "$log"
    finish_log
    exit "$code"
}
trap cleanup EXIT

say "Rehearsal on a copy ($(date '+%Y-%m-%d %H:%M:%S'))"
info "build:    $("$BIN_DIR/server" --version)"
info "node:     $("$node" --version) ($node)"
info "scratch:  $scratch"
port_open "$STAGING_PORT" && fail "port $STAGING_PORT is in use: pass STAGING_PORT=<a free port>"

# The tools read .env of the application (the Firebase key, the Bakaláři account); only the
# database is another one, and nothing here may start a scheduler.
scratch_env=(env "DATABASE_PATH=$scratch/rehearsal.db" STORE=sqlite RUN_SCHEDULER=0 RUN_REMINDERS=0)

say "1/5 Export of Firestore (read only)"
"$node" scripts/export-firestore.js "$scratch/export.jsonl"

say "2/5 Import into the scratch database and comparison with Firestore"
"${scratch_env[@]}" "$BIN_DIR/import_firestore" --from-file "$scratch/export.jsonl" --dry-run
"${scratch_env[@]}" "$BIN_DIR/import_firestore" --from-file "$scratch/export.jsonl"
set +e
"${scratch_env[@]}" "$BIN_DIR/import_firestore" --check
check=$?
set -e
case "$check" in
    0) info "ok  the Rust reader of Firestore reads exactly what was imported" ;;
    3) notes=$((notes + 1))
       info "NOTE: differences. The old server is running, so documents it wrote since the export"
       info "      (runs, system, changes, a user who just changed a setting) are expected here."
       info "      Anything else, above all the same field in many documents, is a reading difference." ;;
    *) fail "the comparison with Firestore failed" ;;
esac

say "3/5 One prefetch of the Rust server from Bakaláři into the scratch database"
set +e
"${scratch_env[@]}" RUN_TRIGGER=manual RUST_LOG=warn "$BIN_DIR/run_prefetch" | tee "$scratch/prefetch.out"
set -e
grep -q '^Prefetch status: ok ' "$scratch/prefetch.out" || fail "the prefetch did not end with status ok (the line 'Prefetch status' above)"
info "ok  the Rust server logged in to Bakaláři and read the timetables"
set +e
"${scratch_env[@]}" "$BIN_DIR/import_firestore" --check --only definitions,timetables > "$scratch/timetables.out"
check=$?
set -e
sed 's/^/   | /' "$scratch/timetables.out"
[ "$check" = 0 ] || [ "$check" = 3 ] || fail "the comparison of the timetables failed"
# Every prefetch stores the definitions again with the time of the run: that one field is
# no difference between the two servers.
missing="$(grep -cE '^Only in (Firestore|the database) ' "$scratch/timetables.out" || true)"
different="$(sed -n 's/^Different (\([0-9]*\),.*/\1/p' "$scratch/timetables.out")"
different="${different:-0}"
grep -qx '  definitions/current: lastUpdate' "$scratch/timetables.out" && different=$((different - 1))
if [ "$missing" -eq 0 ] && [ "$different" -le 0 ]; then
    info "ok  every timetable the Rust server read equals the one the Node server stored"
else
    notes=$((notes + 1))
    info "NOTE: $different document(s) differ from those of the Node server (listed above with the"
    info "      fields). A real change in Bakaláři between the two runs explains a few;"
    info "      many timetables or the same field everywhere means the two parsers disagree."
fi

say "4/5 The Rust server on port $STAGING_PORT, sign-in through Firebase"
"${scratch_env[@]}" "PORT=$STAGING_PORT" HOST=127.0.0.1 NODE_ENV=production "$BIN_DIR/server" > "$scratch/server.out" 2>&1 &
server_pid=$!
if ! wait_for_http "http://127.0.0.1:$STAGING_PORT/api/status" 20; then
    sed 's/^/   | /' "$scratch/server.out" | tail -n 20
    fail "the Rust server did not start on port $STAGING_PORT"
fi
"$APP_DIR/deploy/hestia/rust-smoke.sh" "http://127.0.0.1:$STAGING_PORT" --sign-in
kill "$server_pid" && wait "$server_pid" 2>/dev/null || true
server_pid=""

say "5/5 Push notifications, validate only (nothing is delivered)"
set +e
"${scratch_env[@]}" "$BIN_DIR/check_push" --limit 20
push=$?
set -e
case "$push" in
    0) ;;
    3) notes=$((notes + 1)); info "NOTE: no stored device token that FCM still knows, so sending could not be checked." ;;
    *) fail "FCM refused the notifications of this server" ;;
esac
