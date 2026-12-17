#!/usr/bin/env bash
# Core-computation benchmark, Node against Rust. See tools/bench/README.md.
# Usage: tools/bench/run-core.sh            (NODE_PATH must resolve the backend's npm dependencies
#                                            when the worktree has no node_modules)
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
RESULTS="$HERE/results"
JSONL="$RESULTS/core.jsonl"
RUNS=5
mkdir -p "$RESULTS"

CASES=(parse_sample parse_embedded parse_school detect_changes summaries aggregates ical)
# Warm iteration counts, chosen so that the Node loop runs >= 1 s (checked below).
WARM_ITERS=(12000 8000 24 60000 1200000 800 2400)

echo "== building Rust example (release, default profile)"
(cd "$ROOT/server-rs" && cargo build --release --offline --example bench_core)
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/server-rs/target}"
RUST_BIN="$TARGET_DIR/release/examples/bench_core"
[[ -x "$RUST_BIN" ]] || { echo "missing $RUST_BIN" >&2; exit 1; }
NODE_JS="$HERE/core.js"

: > "$JSONL"
TF="$(mktemp)"
trap 'rm -f "$TF"' EXIT

# run_one <runtime> <mode> <run> <case> <iterations>
run_one() {
    local runtime="$1" mode="$2" run="$3" case_name="$4" iters="$5"
    local cmd=()
    if [[ "$runtime" == node ]]; then cmd=(node "$NODE_JS" "$case_name" "$iters"); else cmd=("$RUST_BIN" "$case_name" "$iters"); fi
    local out
    # perl only provides a high-resolution wall clock around /usr/bin/time (which gives CPU time and peak RSS).
    out="$(TF="$TF" perl -MTime::HiRes=time -e '$t = time; system("/usr/bin/time", "-l", "-o", $ENV{TF}, @ARGV) == 0 or exit 1; open(F, ">>", $ENV{TF}); printf F "WALL %.6f\n", time - $t;' -- "${cmd[@]}")"
    local user sys rss wall
    user="$(awk '/ real /{print $3}' "$TF")"
    sys="$(awk '/ real /{print $5}' "$TF")"
    rss="$(awk '/maximum resident set size/{print $1}' "$TF")"
    wall="$(awk '/^WALL /{print $2}' "$TF")"
    printf '%s,"mode":"%s","run":%s,"wall_s":%s,"user_s":%s,"sys_s":%s,"rss_bytes":%s}\n' \
        "${out%\}}" "$mode" "$run" "$wall" "$user" "$sys" "$rss" >> "$JSONL"
}

for idx in "${!CASES[@]}"; do
    c="${CASES[$idx]}"
    w="${WARM_ITERS[$idx]}"
    echo "== $c"
    for mode in cold warm; do
        iters=1
        [[ "$mode" == warm ]] && iters="$w"
        for runtime in node rust; do
            for ((r = 1; r <= RUNS; r++)); do
                run_one "$runtime" "$mode" "$r" "$c" "$iters"
            done
        done
    done
done

echo "== report"
node "$HERE/core-report.js" "$JSONL" "$RESULTS/core.md"
cat "$RESULTS/core.md"
