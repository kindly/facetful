#!/usr/bin/env bash
# Build the experiment in its own target directory, never over the npm binaries.
set -euo pipefail
cd "$(dirname "$0")/../.."
for tool in wasm-split wasm-dis wasm-opt; do
    "$tool" --version | grep -q 'version 130$' || { echo "Need Binaryen 130 ($tool) on PATH" >&2; exit 1; }
done
export CARGO_TARGET_DIR="$PWD/target/runtime-modules"
export CARGO_PROFILE_RELEASE_STRIP=none
build() {
    local name=$1
    shift
    cargo +nightly-2026-12-05 build -Z build-std=std,panic_abort \
        --config 'target.wasm32-unknown-unknown.rustflags=["-Zunstable-options","-Cpanic=immediate-abort"]' \
        --features small --release --target wasm32-unknown-unknown -p facetful-wasm "$@"
    (
        cd "$CARGO_TARGET_DIR"
        cp wasm32-unknown-unknown/release/facetful_wasm.wasm "$name.linked"
        wasm-dis "$name.linked" -o "$name.wat"
        node ../../spikes/runtime-modules/split.mjs "$name"
    )
}

case "$*" in
    "") # Include the reference builds and the two earlier experiments for tests.
        build full --features runtime-modules
        build lite --no-default-features
        build base --no-default-features --features facet-base
        ;;
    --combined-only) ;;
    *) echo "usage: $0 [--combined-only]" >&2; exit 2 ;;
esac
build combined --features runtime-modules,facet-base
