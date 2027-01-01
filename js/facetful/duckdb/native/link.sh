#!/bin/bash
# The binding facetful's DuckDB tier uses, over the objects build.sh left:
#   ./link.sh <build.sh's work dir> [output dir]
# Output: duckdb.{mjs,wasm}, by default in js/facetful/duckdb. The copy left in
# <work dir>/build keeps its function names, for size-by-function.py
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd); W=$(cd "${1:?work dir}" && pwd)
OUT=$(cd "${2:-$HERE/..}" && pwd)
source "$W/emsdk/emsdk_env.sh" >/dev/null 2>&1
cd "$W/build"
em++ -Oz -DNDEBUG -DDUCKDB_NO_THREADS=1 -std=c++17 -include exception -fwasm-exceptions -msimd128 -I../src/src/include "$HERE/bridge.cpp" -Wl,--start-group $(find . -name '*.a') -Wl,--end-group \
  -o duckdb.mjs -sMODULARIZE -sEXPORT_ES6 -sENVIRONMENT=node,web,worker -sALLOW_MEMORY_GROWTH -sMAXIMUM_MEMORY=4GB -sSTACK_SIZE=4MB -sFORCE_FILESYSTEM \
  -sEXPORTED_FUNCTIONS=_fd_text,_fd_exec,_fd_tables,_fd_columns,_fd_append,_fd_image,_fd_image_close,_fd_image_read,_fd_query,_fd_export_json,_fd_free,_fd_rows,_fd_cols,_fd_col_name,_fd_col_type,_fd_col_kind,_fd_col_inexact,_fd_col_values,_fd_col_validity,_fd_col_offsets,_fd_col_bytes,_fd_col_bytes_len,_malloc,_free \
  -sEXPORTED_RUNTIME_METHODS=FS,HEAPU8,HEAPU32,HEAPF64,HEAPU16,UTF8ToString,stringToNewUTF8 -sMALLOC=emmalloc --profiling-funcs
# only Node takes this branch: webpack stops at a node: import, and Vite warns
sed -i 's#import("node:module")#import(/* webpackIgnore: true */ /* @vite-ignore */ "node:module")#g' duckdb.mjs
grep -q 'webpackIgnore: true \*/ /\* @vite-ignore \*/ "node:module"' duckdb.mjs && ! grep -q 'import("' duckdb.mjs || { echo "duckdb.mjs has an import bundlers would follow" >&2; exit 1; }
"$W/emsdk/upstream/bin/llvm-strip" --strip-all duckdb.wasm -o "$OUT/duckdb.wasm"; cp duckdb.mjs "$OUT/"
cd "$OUT"; echo "raw $(stat -c%s duckdb.wasm)  gzip $(gzip -9c duckdb.wasm | wc -c)  brotli $(brotli -c -q 11 duckdb.wasm 2>/dev/null | wc -c)"
