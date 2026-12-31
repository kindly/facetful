#!/usr/bin/env bash
# Build the npm package: wasm (optimized) + JS + types -> js/facetful, npm pack.
set -euo pipefail
cd "$(dirname "$0")/.."

./scripts/size-check.sh     # the single-file builds, within their budgets
./scripts/build-modules.sh  # the "auto" build: base, search and general
./scripts/build-duckdb.sh   # the small DuckDB, when its sources changed

WASM=target/wasm32-unknown-unknown/release/facetful_wasm.wasm
cp "$WASM.opt" js/facetful/facetful_wasm.wasm
# the lite and sql builds and the command's own, kept by size-check.sh
# (already optimized)
for b in lite sql cli; do
  cp target/wasm32-unknown-unknown/release/facetful_$b.wasm js/facetful/facetful_$b.wasm
done
for m in base search general; do
  cp target/modules/facetful_$m.wasm js/facetful/facetful_$m.wasm
done

node js/facetful/node-smoke.mjs
node js/facetful/node-parquet-diff.mjs
node js/facetful/node-worker-smoke.mjs   # worker.js through its message protocol
node js/facetful/browser-smoke.mjs       # the public API in headless Chromium: module worker, OPFS, Blob streaming
node js/facetful/browser-smoke.mjs auto
node js/facetful/node-builds-smoke.mjs   # lite and sql: what each runs, and what each refuses by name
node js/facetful/modules-smoke.mjs       # the auto build against full and lite, in Node and headless Chromium

# the small DuckDB: its binding and its image reader in Node, and the two tiers
# together in the browser, reading images and with copies
node js/facetful/duckdb/node-smoke.mjs
node js/facetful/duckdb/image-smoke.mjs
node js/facetful/tier-smoke.mjs          # the two workers: what goes where, and when one stops
for build in full sql lite auto; do node js/facetful/browser-duckdb-smoke.mjs $build; done
node js/facetful/browser-duckdb-smoke.mjs auto copy

# the command itself: a streamed conversion must reproduce the checked-in image,
# and a query with a ready-made function must run without flags
SPIKE=spikes/facet-spike
node js/facetful/bin/facetful.mjs convert $SPIKE/data-200000.csv "${TMPDIR:-/tmp}/gate.facetful" 2>/dev/null
cmp "${TMPDIR:-/tmp}/gate.facetful" $SPIKE/data-200000.facetful
node js/facetful/bin/facetful.mjs query "${TMPDIR:-/tmp}/gate.facetful" \
  "select count(*) as n from t where regexp(country, '^country_1[0-9]$')" | grep -q "^25947" || { echo "FAIL: facetful command"; exit 1; }
node js/facetful/bin/facetful.mjs inspect "${TMPDIR:-/tmp}/gate.facetful" | grep -q "^owner .*utf8/dict (u16 codes) .* 1981 values" || { echo "FAIL: facetful inspect"; exit 1; }
# packed and unpacked again it is the same image, and a packed file queries
node js/facetful/bin/facetful.mjs pack "${TMPDIR:-/tmp}/gate.facetful" "${TMPDIR:-/tmp}/gate.packed" 2>/dev/null
node js/facetful/bin/facetful.mjs unpack "${TMPDIR:-/tmp}/gate.packed" "${TMPDIR:-/tmp}/gate.back" 2>/dev/null
cmp "${TMPDIR:-/tmp}/gate.back" $SPIKE/data-200000.facetful
node js/facetful/bin/facetful.mjs query "${TMPDIR:-/tmp}/gate.packed" "select count(*) as n from t" | grep -q "^200000" || { echo "FAIL: facetful pack"; exit 1; }
rm -f "${TMPDIR:-/tmp}/gate.facetful" "${TMPDIR:-/tmp}/gate.packed" "${TMPDIR:-/tmp}/gate.back"
echo "facetful command: OK"

mkdir -p dist
(cd js/facetful && npm pack --cache "${TMPDIR:-/tmp}/npm-cache" --pack-destination ../../dist)
echo "packed:"
TGZ=dist/facetful-$(node -p "require('./js/facetful/package.json').version").tgz
ls -la "$TGZ"
node scripts/package-smoke.mjs "$TGZ" # installed as a user would: its files, types, and DuckDB
