#!/bin/bash
# Build a small DuckDB for WebAssembly. Usage: ./build.sh <work dir, needs ~3 GB free>
# Output: ../duckdb.{mjs,wasm}. After a change to bridge.cpp or facetful_scan.hpp,
# ./link.sh <work dir> is enough.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd); W=${1:?work dir}; mkdir -p "$W"; W=$(cd "$W" && pwd); cd "$W"
DUCKDB=v1.5.4; EMSDK=7.0.5
[ -d emsdk ] || { mkdir emsdk; curl -fsSL https://github.com/emscripten-core/emsdk/archive/refs/tags/$EMSDK.tar.gz | tar xz -C emsdk --strip-components=1; (cd emsdk && ./emsdk install $EMSDK && ./emsdk activate $EMSDK); }
export EM_CACHE="$W/emcache"; source emsdk/emsdk_env.sh >/dev/null 2>&1
# another DuckDB or other cuts: from clean sources, and all compiled again
# (the archive's files are older than the objects, so make would not notice)
cuts=$(cat "$HERE/cuts.patch" "$HERE/ext.cmake" <(echo $DUCKDB) | sha256sum | cut -d' ' -f1)
if [ "$(cat src/.facetful-cuts 2>/dev/null)" != "$cuts" ]; then
  rm -rf src build; mkdir src
  curl -fsSL https://github.com/duckdb/duckdb/archive/refs/tags/$DUCKDB.tar.gz | tar xz -C src --strip-components=1
  patch -d src -p1 < "$HERE/cuts.patch"
  echo "$cuts" > src/.facetful-cuts
fi
mkdir -p build; cd build
emcmake cmake ../src -G "Unix Makefiles" -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_CXX_FLAGS_RELEASE="-Oz -DNDEBUG" -DCMAKE_C_FLAGS_RELEASE="-Oz -DNDEBUG" \
  -DCMAKE_CXX_FLAGS="-fwasm-exceptions -msimd128 -DDUCKDB_NO_THREADS=1 -include exception" -DCMAKE_C_FLAGS="-fwasm-exceptions" \
  -DSMALLER_BINARY=1 -DDISABLE_THREADS=1 -DDISABLE_EXTENSION_LOAD=1 -DDISABLE_BUILTIN_HTTPLIB=1 \
  -DBUILD_SHELL=0 -DBUILD_UNITTESTS=0 -DENABLE_SANITIZER=0 -DENABLE_UBSAN=0 \
  -DDUCKDB_EXPLICIT_PLATFORM=wasm_eh -DOVERRIDE_GIT_DESCRIBE=$DUCKDB-0-g0000000000 -DDUCKDB_EXTENSION_CONFIGS="$HERE/ext.cmake" > cmake.log 2>&1 || { tail -40 cmake.log >&2; exit 1; }
make -j"$(( $(nproc) > 12 ? 12 : $(nproc) ))" duckdb_static duckdb_generated_extension_loader core_functions_extension parquet_extension > make.log 2>&1 || { tail -40 make.log >&2; exit 1; }
exec "$HERE/link.sh" "$W"
