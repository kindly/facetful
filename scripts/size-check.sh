#!/usr/bin/env bash
# Size-budget gate: the wasm engine must stay within BUDGET_GZ bytes gzipped,
# the lite build (no default features: no search(), and nothing that writes
# an image: no joins, CTEs, subqueries, materialize, Parquet compiling or CSV
# conversion) within LITE_BUDGET_GZ, and the sql build (lite with writing:
# everything but search()) within SQL_BUDGET_GZ. All three ship.
# The command's build (the full build plus the publishing commands: pack,
# unpack, split, size reports) is built too and kept as facetful_cli.wasm
# beside the others; no page downloads it, so it has no budget.
# The shipped builds come from a pinned nightly: std is rebuilt with
# panic=immediate-abort (a panic was already a bare `unreachable` trap to the
# page, there is no hook; this drops the message formatting behind it), and
# the `small` feature size-optimizes the cold functions. Measured 2026-12-05:
# full 405 -> 351 KB gz, lite 264 -> 234, the bench queries 4-7% faster.
# Since then the engine's own sort in place of std's, hand-written cache
# keys in place of `{:?}`, and lists in place of hash maps keyed by column:
# and CSV conversion only in the command's build:
# full 309 KB gz, sql 244, lite 210 (2026-12-06).
# Without that toolchain the build falls back to stable, larger (locally it
# degrades gracefully; CI installs it).
# Runs wasm-opt -O3 when available (CI installs it; locally it degrades gracefully).
# The full build runs last, so it is the artifact left for build-package.sh.
set -euo pipefail
cd "$(dirname "$0")/.."

BUDGET_GZ=${BUDGET_GZ:-512000}           # 500 KB (raised from 300 KB on 2026-09-30 for search)
LITE_BUDGET_GZ=${LITE_BUDGET_GZ:-307200} # 300 KB: the lite build keeps the old budget
SQL_BUDGET_GZ=${SQL_BUDGET_GZ:-358400}   # 350 KB: lite with joins, CTEs, subqueries and writing images

# rustup toolchain install $NIGHTLY --profile minimal -c rust-src
NIGHTLY=${NIGHTLY:-nightly-2026-12-05}
# CI installs it here, so the pin lives in one place and a failed install
# fails the job instead of quietly shipping the stable build
if [ -n "${CI:-}" ]; then rustup toolchain install "$NIGHTLY" --profile minimal -c rust-src; fi
if rustup component list --toolchain "$NIGHTLY" --installed 2>/dev/null | grep -q '^rust-src'; then
    # --config appends to the rustflags in .cargo/config.toml (simd128, inline threshold)
    BUILD=(cargo "+$NIGHTLY" build -Z build-std=std,panic_abort
        --config 'target.wasm32-unknown-unknown.rustflags=["-Zunstable-options", "-Cpanic=immediate-abort"]'
        --features small)
else
    echo "note: $NIGHTLY with rust-src not found — building on stable, without build-std or the small feature (CI uses the nightly)"
    BUILD=(cargo build)
fi

WASM=target/wasm32-unknown-unknown/release/facetful_wasm.wasm
status=0

check() { # <label> <budget> <cargo feature flags…>
    local label=$1 budget=$2
    shift 2
    "${BUILD[@]}" --release --target wasm32-unknown-unknown -p facetful-wasm "$@"
    local out=$WASM
    if command -v wasm-opt >/dev/null 2>&1; then
        # -O3, not -Oz: size-first reoptimization would undo the speed the
        # opt-level=3 build paid 15KB for. Feature flags must cover what rustc
        # emits (bulk memory + trunc_sat since LLVM 20 defaults).
        wasm-opt -O3 --enable-simd --enable-bulk-memory --enable-nontrapping-float-to-int \
            "$WASM" -o "$WASM.opt"
        out="$WASM.opt"
    else
        echo "note: wasm-opt not found — measuring unoptimized build (CI uses wasm-opt)"
        rm -f "$WASM.opt" # a stale optimized build would otherwise be packed instead of this one
    fi
    local raw gz
    raw=$(stat -c%s "$out")
    gz=$(gzip -9 -c "$out" | wc -c)
    echo "facetful-wasm ($label): raw ${raw} bytes, gzipped ${gz} bytes (budget ${budget})"
    # a build to keep under its own name: the next build overwrites $WASM
    if [ -n "${KEEP:-}" ]; then cp "$out" "$KEEP"; fi
    if [ "$budget" = none ]; then
        echo "OK: $label has no budget"
    elif [ "$gz" -gt "$budget" ]; then
        echo "FAIL: $label gzipped size ${gz} exceeds budget ${budget}" >&2
        status=1
    else
        echo "OK: $label within budget ($((100 * gz / budget))% used)"
    fi
}

DIR=${WASM%facetful_wasm.wasm}
KEEP=${DIR}facetful_lite.wasm check lite "$LITE_BUDGET_GZ" --no-default-features
KEEP=${DIR}facetful_sql.wasm check sql "$SQL_BUDGET_GZ" --no-default-features --features write
KEEP=${DIR}facetful_cli.wasm check command none --features publish
check full "$BUDGET_GZ"
exit $status
