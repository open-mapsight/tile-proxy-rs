#!/usr/bin/env bash
# Rust benchmark: release build -> deterministic 500-tile corpus -> locked vs
# lock-free loopback benchmark -> markdown report.
#
#   BENCH_CPUS=0,1 BENCH_DURATION_MS=2000 BENCH_WARMUP_MS=400 BENCH_REPEAT=3 \
#   BENCH_WORKERS=2 bench/run-bench.sh
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"

TARGET_DIR=${CARGO_TARGET_DIR:-$ROOT/target}
DURATION=${BENCH_DURATION_MS:-2000}
WARMUP=${BENCH_WARMUP_MS:-400}
REPEAT=${BENCH_REPEAT:-3}
WORKERS=${BENCH_WORKERS:-2}
CONC=${BENCH_CONCURRENCY:-1,8,32}
MIXES=${BENCH_MIXES:-hit,cond304,miss404,mixed,hot}
OUT=${BENCH_OUT:-bench/results/rust.json}

cargo build --release --workspace
BIN="$TARGET_DIR/release"
"$BIN/tile-bench" corpus --out bench/corpus

PREFIX=(nice -n 15)
if command -v ionice >/dev/null; then
  PREFIX+=(ionice -c3)
fi
if [ -n "${BENCH_CPUS:-}" ] && command -v taskset >/dev/null; then
  PREFIX+=(taskset -c "$BENCH_CPUS")
fi

export TILE_BENCH_HARNESS="${PREFIX[*]}; server --workers $WORKERS; ${REPEAT}x ${DURATION}ms (+${WARMUP}ms warm-up), median rps"
echo "harness: $TILE_BENCH_HARNESS"
"${PREFIX[@]}" "$BIN/tile-bench" run --corpus bench/corpus --out "$OUT" \
  --workers "$WORKERS" --duration-ms "$DURATION" --warmup-ms "$WARMUP" --repeat "$REPEAT" \
  --concurrency "$CONC" --mixes "$MIXES"
"$BIN/tile-bench" report "$OUT" > "${OUT%.json}.md"
echo "report: ${OUT%.json}.md"
