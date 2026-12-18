#!/bin/bash
# Checks a running server over HTTP, the way a browser uses it.
#
#   deploy/hestia/rust-smoke.sh <base URL> [--sign-in]
#
# Always: the status, the page and its bundle, and that reading data needs a sign-in.
# With --sign-in also the whole sign-in of a new visitor against the real Firebase: the
# server issues a custom token, Google exchanges it for an ID token, and the server accepts
# that token for reading the definitions, a timetable and the visitor's favourites. This
# creates one new (empty) user, as any first visit does. No token is ever printed.
#
# SMOKE_ID_TOKEN=<token> replaces the exchange with Google (tests of the script against the
# fake backend, whose tokens Google does not know).
. "$(dirname "$0")/rust-lib.sh"

[ $# -ge 1 ] || fail "usage: rust-smoke.sh <base URL> [--sign-in]"
base="${1%/}"
sign_in=0
[ "${2:-}" = "--sign-in" ] && sign_in=1
need curl jq

code_of() { curl -s -o /dev/null -m 15 -w '%{http_code}' "$@" 2>/dev/null || true; }
expect() { # expect <what> <expected code> <curl arguments...>
    local what="$1" want="$2" got; shift 2
    got="$(code_of "$@")"
    [ "$got" = "$want" ] || fail "$what: HTTP $got, expected $want"
    info "ok  $what ($got)"
}

say "Smoke test of $base"
status="$(curl -fsS -m 15 "$base/api/status")" || fail "/api/status does not answer"
jq -e 'has("isHealthy")' >/dev/null <<<"$status" || fail "/api/status is not the status document"
info "ok  /api/status (isHealthy: $(jq -r '.isHealthy' <<<"$status"), last success: $(jq -r '.lastSuccessAt // "never"' <<<"$status"))"

page="$(curl -fsS -m 15 "$base/")" || fail "the page does not load"
bundle="$(printf '%s' "$page" | sed -n 's/.*src="\/\{0,1\}\(js\/app\.js[^"]*\)".*/\/\1/p' | head -n 1)"
[ -n "$bundle" ] || fail "the page does not reference its bundle (js/app.js)"
info "ok  / (the page)"
expect "the bundle $bundle" 200 "$base$bundle"
expect "data without a sign-in are refused" 401 "$base/api/data/definitions"

if [ "$sign_in" = 1 ]; then
    say "Sign-in of a new visitor"
    answer="$(curl -fsS -m 20 -X POST -H 'Content-Type: application/json' -d '{}' "$base/api/auth")" || fail "POST /api/auth failed"
    custom_token="$(jq -er '.token' <<<"$answer")" || fail "/api/auth returned no token"
    user_id="$(jq -er '.userId' <<<"$answer")" || fail "/api/auth returned no user"
    info "ok  the server issued a custom token for a new user"

    if [ -n "${SMOKE_ID_TOKEN:-}" ]; then
        id_token="$SMOKE_ID_TOKEN"
        user_id="${SMOKE_USER_ID:-$user_id}"
        info "(the exchange with Google is replaced by SMOKE_ID_TOKEN)"
    else
        api_key="$(sed -n 's/.*apiKey: *"\([^"]*\)".*/\1/p' "$APP_DIR/public/index.html" | head -n 1)"
        [ -n "$api_key" ] || fail "public/index.html has no Firebase web key"
        exchange="$(curl -sS -m 30 -X POST -H 'Content-Type: application/json' -H "Referer: $SITE_ORIGIN/" \
            --data "$(jq -nc --arg t "$custom_token" '{token: $t, returnSecureToken: true}')" \
            "https://identitytoolkit.googleapis.com/v1/accounts:signInWithCustomToken?key=$api_key")" \
            || fail "Google's sign-in service does not answer"
        id_token="$(jq -er '.idToken' <<<"$exchange")" \
            || fail "Google refused the custom token of this server: $(jq -r '.error.message // "no message"' <<<"$exchange")"
        info "ok  Google accepted the custom token"
    fi

    auth=(-H "Authorization: Bearer $id_token")
    definitions="$(curl -sS -m 20 "${auth[@]}" "$base/api/data/definitions")" || fail "the definitions do not load"
    classes="$(jq -r '(.classes // []) | length' <<<"$definitions" 2>/dev/null || echo 0)"
    [ "$classes" -gt 0 ] || fail "the server did not accept the ID token or has no classes: $(printf '%s' "$definitions" | cut -c1-120)"
    info "ok  the server accepted the ID token: $classes classes, $(jq -r '(.teachers // []) | length' <<<"$definitions") teachers, $(jq -r '(.rooms // []) | length' <<<"$definitions") rooms"

    class_id="$(jq -r '.classes[0].id | @uri' <<<"$definitions")"
    expect "the timetable of the first class" 200 "${auth[@]}" "$base/api/data/timetables/Class/$class_id/Actual"
    expect "the visitor's favourites" 200 "${auth[@]}" "$base/api/favorites/$user_id"
    expect "the time of the last update" 200 "${auth[@]}" "$base/api/data/last-update"
fi

say "Smoke test passed"
