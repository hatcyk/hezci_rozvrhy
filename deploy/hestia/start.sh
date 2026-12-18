#!/bin/sh
# What `npm start` runs. One line of .env decides which server this deployment runs:
#
#   SERVER_IMPL=rust    the Rust server (server-rs) on its SQLite file
#   anything else       the Node server (index.js) on Firestore
#
# The hosting starts the application with `npm start` whatever else changes (a reboot, a
# reinstall of the application in its panel), so the choice has to live here and not in the
# hosting's own files. The two servers must never run for one deployment at the same time:
# each has its own copy of the data and its own scheduler (DEPLOYMENT.md 4.13).
cd "$(dirname "$0")/../.." || exit 1
# the last SERVER_IMPL line counts, as for the servers themselves; quotes and a comment are allowed
impl="$(sed -n 's/^SERVER_IMPL=//p' .env 2>/dev/null | tail -n 1 | sed 's/#.*//' | tr -d "\"' \t\r")"
if [ "$impl" = rust ]; then
    exec sh deploy/hestia/start-rust.sh
fi
exec node index.js
