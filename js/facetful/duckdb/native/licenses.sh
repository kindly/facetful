#!/bin/bash
# The licences of what is in duckdb.wasm, from the sources build.sh left:
#   ./licenses.sh <build.sh's work dir> > ../LICENSES.txt
set -euo pipefail
cd "${1:?work dir}"
say() { printf '\n==== %s ====\n\n' "$1"; tr -d '\r' < "$2"; }
echo "duckdb.wasm and duckdb.mjs are built from DuckDB, the libraries it includes,"
echo "and the Emscripten runtime. Their licences follow."
say DuckDB src/LICENSE
export LC_ALL=C
for f in src/third_party/*/LICENSE src/third_party/*/NOTICES src/third_party/thrift/thrift/LICENSE; do
  lib=${f#src/third_party/}; lib=${lib%%/*}
  case $lib in catch|httplib|imdb|jemalloc) continue ;; esac # not linked in
  say "$lib" "$f"
done
say Emscripten emsdk/upstream/emscripten/LICENSE
say "musl (the C library)" emsdk/upstream/emscripten/system/lib/libc/musl/COPYRIGHT
