#!/usr/bin/env bash
# The "auto" build: the full engine compiled once, then cut into Base, which
# every page downloads, and Search and General, which the worker adds when a
# call needs them (js/facetful/modules.js). split-modules.mjs decides what
# goes where and fails when the compiler's output no longer fits its audited
# boundaries. Outputs: target/modules/facetful_{base,search,general}.wasm.
# It has its own target directory: the linked wasm must keep its names.
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/toolchain.sh

BASE_BUDGET_GZ=${BASE_BUDGET_GZ:-153600} # 150 KB (from 140, for the DuckDB dialect): what every page pays

export CARGO_TARGET_DIR="$PWD/target/modules"
CARGO_PROFILE_RELEASE_STRIP=none cargo "+$NIGHTLY" build -Z build-std=std,panic_abort \
    --config 'target.wasm32-unknown-unknown.rustflags=["-Zunstable-options","-Cpanic=immediate-abort"]' \
    --features small,runtime-modules,facet-base --release --target wasm32-unknown-unknown -p facetful-wasm

SPLIT=$PWD/scripts/split-modules.mjs
cd "$CARGO_TARGET_DIR"
cp wasm32-unknown-unknown/release/facetful_wasm.wasm linked.wasm
wasm-dis linked.wasm -o linked.wat
node "$SPLIT"

gz=$(gzip -9 -c facetful_base.wasm | wc -c)
if [ "$gz" -gt "$BASE_BUDGET_GZ" ]; then
    echo "FAIL: base gzipped size $gz exceeds budget $BASE_BUDGET_GZ" >&2
    exit 1
fi
echo "OK: base within budget ($((100 * gz / BASE_BUDGET_GZ))% used)"
