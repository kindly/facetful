# The small DuckDB, from source

`./build.sh <work dir>` downloads DuckDB v1.5.4 and emsdk 7.0.5 into the work
dir (about 3 GB; pick somewhere that lasts), applies `cuts.patch`, compiles, and
writes `duckdb.wasm` and `duckdb.mjs` one folder up, where git ignores them.
After that `./link.sh <work dir>` relinks without compiling DuckDB again.

| file | |
|---|---|
| `versions.sh` | the DuckDB and compiler versions, and the hash of each download |
| `cuts.patch` | what is taken out of DuckDB to make it small |
| `ext.cmake` | the extensions built in: core functions, Parquet and JSON |
| `bridge.cpp` | the C functions `../worker.js` calls |
| `facetful_scan.hpp` | reads `.facetful` images in place; knows nothing of the browser |
| `size-by-function.py` | `<work dir>/build/duckdb.wasm`: where the bytes go |
| `licenses.sh` | writes `../LICENSES.txt`; run it after a new DuckDB version |

`scripts/build-duckdb.sh` runs this for the release gate, only when these files
changed. Check a build with `node ../node-smoke.mjs` and `node ../image-smoke.mjs`.
