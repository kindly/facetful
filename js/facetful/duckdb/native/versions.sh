# What the small DuckDB is made from, sourced by build.sh and by the scripts
# that test against the same DuckDB. Every download is held to its hash.
DUCKDB=v1.5.4
DUCKDB_SHA256=99c36e4bf415f295e19ed67401adb72e075e63e6a0dc3a14312c986e29781fd0
DUCKDB_CLI_SHA256=1f2fa724fb054b3dbe1a9cbd13de5b76997d850e7087ec762ba88db04e0180cf # linux-amd64
EMSDK=7.0.5
EMSDK_SHA256=919b7bfd409fcf53f1f438c94b6247b3331c33c0e92e51f8000d1bbe9441795f
# the compiler and the Node that emsdk downloads for it, on x86_64 Linux
EMSDK_RELEASE=0c579737e35d4ae5609d3984dbda51ac113f7dff
EMSDK_RELEASE_SHA256=7f9040402eddaa48a673ba1d4268a83b3271222fe6534d7d579f8607e715ebd0
EMSDK_NODE=v24.19.0
EMSDK_NODE_SHA256=14b342e71204f811bde6153be8e04b62aef63c236fef92b55f9c83154b409647

fetch() { # <url> <sha256> <file>
  curl -fsSL --retry 3 -o "$3" "$1"
  echo "$2  $3" | sha256sum -c --quiet - || { rm -f "$3"; echo "$1 is not what it was: expected sha256 $2" >&2; return 1; }
}
fetch_duckdb() { # <empty dir>
  fetch "https://github.com/duckdb/duckdb/archive/refs/tags/$DUCKDB.tar.gz" $DUCKDB_SHA256 "$1.tar.gz"
  tar xzf "$1.tar.gz" -C "$1" --strip-components=1 "${@:2}"
  rm "$1.tar.gz"
}
