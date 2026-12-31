#!/usr/bin/env bash
# DuckDB's own command, the version the small one is built from, for the tests
# that compare facetful with it (crates/facetful-cli/tests/duckdb_differential.rs).
# Prints the folder to put on PATH: PATH="$(scripts/duckdb-cli.sh):$PATH" cargo test
set -euo pipefail
cd "$(dirname "$0")/.."
source js/facetful/duckdb/native/versions.sh
DIR=$PWD/target/duckdb-cli-$DUCKDB
if [ ! -x "$DIR/duckdb" ]; then
  [ "$(uname -sm)" = "Linux x86_64" ] || { echo "install DuckDB $DUCKDB yourself on this machine" >&2; exit 1; }
  mkdir -p "$DIR"
  fetch "https://github.com/duckdb/duckdb/releases/download/$DUCKDB/duckdb_cli-linux-amd64.zip" $DUCKDB_CLI_SHA256 "$DIR/cli.zip"
  unzip -oq "$DIR/cli.zip" duckdb -d "$DIR"
  rm "$DIR/cli.zip"
fi
echo "$DIR"
