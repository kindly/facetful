#!/usr/bin/env bash
# DuckDB's own test files against facetful and the small DuckDB
# (tests/duckdb-suite), from the sources build-duckdb.sh left, or fetched.
set -euo pipefail
cd "$(dirname "$0")/.."

TESTS=target/duckdb-build/src/test
if [ ! -d $TESTS/sql ]; then
  VERSION=$(sed -n 's/^DUCKDB=\(v[0-9.]*\);.*/\1/p' js/facetful/duckdb/native/build.sh)
  TESTS=target/duckdb-tests-$VERSION/test
  if [ ! -d $TESTS/sql ]; then
    rm -rf "${TESTS%/test}" && mkdir -p "${TESTS%/test}"
    curl -fsSL "https://github.com/duckdb/duckdb/archive/refs/tags/$VERSION.tar.gz" |
      tar xz -C "${TESTS%/test}" --strip-components=1 "duckdb-${VERSION#v}/test"
  fi
fi
node tests/duckdb-suite/run.mjs $TESTS
node tests/duckdb-suite/run.mjs $TESTS --small
