#!/usr/bin/env bash
# DuckDB's own test files against facetful and the small DuckDB
# (tests/duckdb-suite), from the sources build-duckdb.sh left, or fetched.
set -euo pipefail
cd "$(dirname "$0")/.."

TESTS=target/duckdb-build/src/test
if [ ! -d $TESTS/sql ]; then
  source js/facetful/duckdb/native/versions.sh
  TESTS=target/duckdb-tests-$DUCKDB/test
  if [ ! -d $TESTS/sql ]; then
    rm -rf "${TESTS%/test}" && mkdir -p "${TESTS%/test}"
    fetch_duckdb "${TESTS%/test}" "duckdb-${DUCKDB#v}/test"
  fi
fi
node tests/duckdb-suite/run.mjs $TESTS
node tests/duckdb-suite/run.mjs $TESTS --small
