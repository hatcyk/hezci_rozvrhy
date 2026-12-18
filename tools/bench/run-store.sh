#!/usr/bin/env bash
# Store benchmark: the memory store against the SQLite store. See tools/bench/README.md.
# Usage: tools/bench/run-store.sh [rounds]
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
RESULTS="$HERE/results"
ROUNDS="${1:-5}"
mkdir -p "$RESULTS"

echo "== building Rust example (release, default profile)"
(cd "$ROOT/server-rs" && cargo build --release --offline --example bench_store)
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/server-rs/target}"
BIN="$TARGET_DIR/release/examples/bench_store"
[[ -x "$BIN" ]] || { echo "missing $BIN" >&2; exit 1; }

echo "== running ($ROUNDS rounds)"
"$BIN" "$ROUNDS" > "$RESULTS/store.jsonl"

echo "== report"
node "$HERE/store-report.js" "$RESULTS/store.jsonl" "$RESULTS/store.md"
cat "$RESULTS/store.md"
