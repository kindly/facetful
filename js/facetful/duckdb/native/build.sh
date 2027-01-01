#!/bin/bash
# Build a small DuckDB for WebAssembly. Usage: ./build.sh <work dir, needs ~3 GB free>
# Output: ../duckdb.{mjs,wasm}. After a change to bridge.cpp or facetful_scan.hpp,
# ./link.sh <work dir> is enough.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd); W=${1:?work dir}; mkdir -p "$W"; W=$(cd "$W" && pwd); cd "$W"
source "$HERE/versions.sh"
# another compiler: installed from its verified archives, and all compiled again
tools="$EMSDK $EMSDK_SHA256 $EMSDK_RELEASE_SHA256 $EMSDK_NODE_SHA256"
if [ "$(cat emsdk/.facetful-tools 2>/dev/null)" != "$tools" ]; then
  rm -rf emsdk emcache; mkdir emsdk
  fetch https://github.com/emscripten-core/emsdk/archive/refs/tags/$EMSDK.tar.gz $EMSDK_SHA256 emsdk.tar.gz
  tar xzf emsdk.tar.gz -C emsdk --strip-components=1; rm emsdk.tar.gz
  if [ "$(uname -sm)" = "Linux x86_64" ]; then
    # put where emsdk would download them to, it takes them as they are
    FROM=https://storage.googleapis.com/webassembly/emscripten-releases-builds; mkdir -p emsdk/downloads
    fetch $FROM/linux/$EMSDK_RELEASE/wasm-binaries.tar.xz $EMSDK_RELEASE_SHA256 emsdk/downloads/$EMSDK_RELEASE-wasm-binaries.tar.xz
    fetch $FROM/deps/node-$EMSDK_NODE-linux-x64.tar.xz $EMSDK_NODE_SHA256 emsdk/downloads/node-$EMSDK_NODE-linux-x64.tar.xz
  else
    echo "note: the compiler's archives are not verified on $(uname -sm)" >&2
  fi
  (cd emsdk && EMSDK_KEEP_DOWNLOADS=1 ./emsdk install $EMSDK > install.log 2>&1 && ./emsdk activate $EMSDK >> install.log 2>&1) || { tail -40 emsdk/install.log >&2; exit 1; }
  if [ "$(uname -sm)" = "Linux x86_64" ] && [ "$(grep -c 'already downloaded, skipping' emsdk/install.log)" != 2 ]; then
    echo "emsdk downloaded something other than what versions.sh verifies:" >&2; grep -i download emsdk/install.log >&2; exit 1
  fi
  rm -rf emsdk/downloads
  echo "$tools" > emsdk/.facetful-tools
fi
export EM_CACHE="$W/emcache"; source emsdk/emsdk_env.sh >/dev/null 2>&1
# another DuckDB, compiler or other cuts: from clean sources, and all compiled
# again (the archive's files are older than the objects, so make would not notice)
cuts=$(cat "$HERE/cuts.patch" "$HERE/ext.cmake" <(echo "$DUCKDB $DUCKDB_SHA256 $tools") | sha256sum | cut -d' ' -f1)
if [ "$(cat src/.facetful-cuts 2>/dev/null)" != "$cuts" ]; then
  rm -rf src build; mkdir src
  fetch_duckdb "$W/src"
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
make -j"$(( $(nproc) > 12 ? 12 : $(nproc) ))" duckdb_static duckdb_generated_extension_loader core_functions_extension parquet_extension json_extension > make.log 2>&1 || { tail -40 make.log >&2; exit 1; }
exec "$HERE/link.sh" "$W"
