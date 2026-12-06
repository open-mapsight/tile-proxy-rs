#!/usr/bin/env bash
# PHP baseline + PHP<->Rust parity for the same synthetic corpus.
# Requires PHP >= 8.2 with ext-gd and a local checkout of tile-proxy
# (set TILE_PROXY_PHP_REPO, defaults to ../tile-proxy).
#
#   TILE_PROXY_PHP_REPO=../tile-proxy PHP_WORKERS=4 \
#   BENCH_DURATION_MS=2000 BENCH_CONCURRENCY=1,8,32 bench/run-php-comparison.sh
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"

TARGET_DIR=${CARGO_TARGET_DIR:-$ROOT/target}
PHP_REPO=${TILE_PROXY_PHP_REPO:-$(cd "$ROOT/../tile-proxy" 2>/dev/null && pwd || true)}
PHP_BIN=${PHP_BIN:-php}
PHP_WORKERS=${PHP_WORKERS:-4}
PHP_PORT=${PHP_PORT:-18081}
RUST_PORT=${RUST_PORT:-18080}
DURATION=${BENCH_DURATION_MS:-2000}
WARMUP=${BENCH_WARMUP_MS:-400}
REPEAT=${BENCH_REPEAT:-3}
CONC=${BENCH_CONCURRENCY:-1,8,32}
MIXES=${BENCH_MIXES:-hit,cond304,miss404,mixed,hot}
WORK=bench/work
mkdir -p "$WORK" bench/results

if [ -z "${PHP_TARGET:-}" ]; then
  command -v "$PHP_BIN" >/dev/null || { echo "error: $PHP_BIN not found" >&2; exit 3; }
  "$PHP_BIN" -r 'exit(version_compare(PHP_VERSION, "8.2.0", ">=") && extension_loaded("gd") ? 0 : 1);' \
    || { echo "error: need PHP >= 8.2 with ext-gd" >&2; exit 3; }
  [ -f "$PHP_REPO/classes/Proxy.php" ] || { echo "error: PHP tile-proxy not found at '$PHP_REPO' (set TILE_PROXY_PHP_REPO)" >&2; exit 3; }
fi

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

PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [ -n "$p" ] && kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT

wait_port() {
  for _ in $(seq 100); do
    (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null && return 0
    sleep 0.1
  done
  echo "error: nothing listening on 127.0.0.1:$1" >&2
  return 1
}

if [ -z "${PHP_TARGET:-}" ]; then
  PHP_CLI_SERVER_WORKERS=$PHP_WORKERS TILE_PROXY_PHP_REPO=$PHP_REPO \
  TILE_PROXY_CONFIG="$ROOT/bench/corpus/config.jsonc" \
    "${PREFIX[@]}" "$PHP_BIN" -d opcache.enable_cli=1 -d display_errors=0 -d log_errors=1 \
      -S "127.0.0.1:$PHP_PORT" "$ROOT/bench/php/router.php" >"$WORK/php-server.log" 2>&1 &
  PHP_PID=$!
  PIDS+=("$PHP_PID")
  PHP_TARGET="http://127.0.0.1:$PHP_PORT"
  wait_port "$PHP_PORT"
fi

"${PREFIX[@]}" "$BIN/tile-proxy-rs" serve --config bench/corpus/config.jsonc --listen "127.0.0.1:$RUST_PORT" \
  >"$WORK/rust-server.log" 2>&1 &
RUST_PID=$!
PIDS+=("$RUST_PID")
wait_port "$RUST_PORT"

echo "== parity: PHP ($PHP_TARGET) vs tile-proxy-rs locked (127.0.0.1:$RUST_PORT)"
PARITY_RC=0
"$BIN/tile-bench" parity --corpus bench/corpus --a "$PHP_TARGET" --b "http://127.0.0.1:$RUST_PORT" \
  --out "bench/results/parity-php-vs-rust.json" || PARITY_RC=$?
kill "$RUST_PID" 2>/dev/null || true

export TILE_BENCH_HARNESS="${PREFIX[*]}; php workers $PHP_WORKERS; ${REPEAT}x ${DURATION}ms (+${WARMUP}ms warm-up), median rps"
echo "== benchmark: PHP"
"${PREFIX[@]}" "$BIN/tile-bench" run --target "$PHP_TARGET" --label php ${PHP_PID:+--pid "$PHP_PID"} \
  --corpus bench/corpus --out "bench/results/php.json" \
  --duration-ms "$DURATION" --warmup-ms "$WARMUP" --repeat "$REPEAT" --concurrency "$CONC" --mixes "$MIXES" || true

echo "== benchmark: tile-proxy-rs on the same host"
BENCH_OUT="bench/results/rust.json" BENCH_DURATION_MS=$DURATION BENCH_WARMUP_MS=$WARMUP \
  BENCH_REPEAT=$REPEAT BENCH_CONCURRENCY=$CONC BENCH_MIXES=$MIXES bench/run-bench.sh

"$BIN/tile-bench" report "bench/results/php.json" "bench/results/rust.json" > bench/results/php-vs-rust.md
echo "report: bench/results/php-vs-rust.md (parity exit code $PARITY_RC)"
exit "$PARITY_RC"
