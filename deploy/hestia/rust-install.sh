#!/bin/bash
# Installs a build of the Rust server next to the application and makes it the current one.
#
#   deploy/hestia/rust-install.sh <lepsi-rozvrh-server-linux-x86_64.tar.gz>
#
# The archive comes from the "Rust server" workflow on GitHub (artifact of the commit that
# is deployed), together with <archive>.sha256, which must lie next to it. Nothing running
# is touched: a running Rust server keeps its old binary until its next restart
# (`date > restart.txt`). The three newest builds are kept, older ones are removed.
. "$(dirname "$0")/rust-lib.sh"

[ $# -eq 1 ] || fail "usage: rust-install.sh <archive.tar.gz>   (with <archive.tar.gz>.sha256 next to it)"
archive="$1"
[ -f "$archive" ] || fail "no such file: $archive"
[ -f "$archive.sha256" ] || fail "$archive.sha256 is missing: copy it from the same build"
need tar gzip

say "Checksum"
expected="$(cut -d' ' -f1 < "$archive.sha256" | head -n 1)"
actual="$(sha256_of "$archive")"
[ -n "$expected" ] && [ "$expected" = "$actual" ] || fail "the archive does not match its checksum (copied incompletely?)"
info "sha256 $actual"

say "Unpack"
mkdir -p "$RUST_DIR/releases"
incoming="$RUST_DIR/releases/.incoming-$$"
rm -rf "$incoming"; mkdir "$incoming"
trap 'rm -rf "$incoming"' EXIT
tar -xzf "$archive" -C "$incoming"
for tool in server import_firestore check_push run_prefetch cleanup BUILD; do
    [ -f "$incoming/$tool" ] || fail "the archive has no '$tool': not a build of the Rust server"
done
chmod 755 "$incoming"
find "$incoming" -type f ! -name BUILD -exec chmod 755 {} +
commit="$(sed -n 's/^commit=//p' "$incoming/BUILD" | head -n 1)"
case "$commit" in ''|*[!0-9a-f]*) fail "BUILD names no commit";; esac
sed 's/^/   /' "$incoming/BUILD"

say "Does it run on this machine"
"$incoming/server" --version || fail "the server of this build does not start here (another system or processor?)"
"$incoming/import_firestore" --help >/dev/null || fail "import_firestore of this build does not start here"

say "Install"
release="$RUST_DIR/releases/$(timestamp)-$(printf '%s' "$commit" | cut -c1-12)"
mv "$incoming" "$release"
trap - EXIT
previous="$(readlink "$RUST_DIR/current" 2>/dev/null || true)"
ln -sfn "releases/$(basename "$release")" "$RUST_DIR/current"
info "current -> $(readlink "$RUST_DIR/current")"
[ -n "$previous" ] && info "previous: $previous (kept; to go back: ln -sfn $previous $RUST_DIR/current, then restart)"

# keep the three newest builds, never remove the one in use
ls -1d "$RUST_DIR"/releases/[0-9]* 2>/dev/null | sort -r | tail -n +4 | while read -r old; do
    [ "releases/$(basename "$old")" = "$(readlink "$RUST_DIR/current")" ] && continue
    rm -rf "$old" && info "removed the old build $(basename "$old")"
done

say "Installed"
if env_has SERVER_IMPL && [ "$(env_value SERVER_IMPL)" = rust ]; then
    info "This deployment runs the Rust server: restart it to use the new build (date > restart.txt)."
else
    info "This deployment still runs the Node server. Next: deploy/hestia/rust-rehearsal.sh"
fi
