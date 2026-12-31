#!/usr/bin/env bash
# The small DuckDB in js/facetful/duckdb, built again only when its sources
# changed (4 minutes on 12 cores, and 3 GB in target/duckdb-build), and held
# to a size budget. duckdb.built says which sources the files came from and
# what they were, so a file left from other sources is not shipped.
set -euo pipefail
cd "$(dirname "$0")/.."

BUDGET_BR=${BUDGET_BR:-3500000} # 3.5 MB brotli: what a page downloads
DIR=js/facetful/duckdb

sources() { (cd $DIR/native && sha256sum versions.sh build.sh link.sh bridge.cpp facetful_scan.hpp cuts.patch ext.cmake); }
outputs() { (cd $DIR && sha256sum duckdb.wasm duckdb.mjs); }
state() { sources; outputs; }

if [ "$(cat $DIR/duckdb.built 2>/dev/null)" = "$(state 2>/dev/null)" ]; then
  echo "duckdb: built from these sources already"
else
  $DIR/native/build.sh target/duckdb-build
  state > $DIR/duckdb.built
fi

br=$(node -e 'const z = require("node:zlib"), c = z.constants;
  const b = require("node:fs").readFileSync(process.argv[1]);
  console.log(z.brotliCompressSync(b, { params: { [c.BROTLI_PARAM_QUALITY]: 11, [c.BROTLI_PARAM_LGWIN]: 24, [c.BROTLI_PARAM_SIZE_HINT]: b.length } }).length)' $DIR/duckdb.wasm)
if [ "$br" -gt "$BUDGET_BR" ]; then
  echo "FAIL: duckdb.wasm brotli size $br exceeds budget $BUDGET_BR" >&2
  exit 1
fi
echo "OK: duckdb within budget ($br bytes brotli, $((100 * br / BUDGET_BR))% used)"
