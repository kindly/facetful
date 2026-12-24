# The pinned tools the shipped wasm is built with. Source it from the repo
# root: it sets NIGHTLY and puts Binaryen on PATH, downloaded once into
# target/ unless that version is already there. Both pins live here because
# the split build (build-modules.sh) depends on the exact compiler output.

# rustup toolchain install $NIGHTLY --profile minimal -c rust-src
NIGHTLY=${NIGHTLY:-nightly-2026-12-05}
# CI installs it here, so a failed install fails the job instead of quietly
# shipping the stable build
if [ -n "${CI:-}" ]; then rustup toolchain install "$NIGHTLY" --profile minimal -c rust-src; fi

BINARYEN=130
BINARYEN_SHA256=0a18362361ad05465118cd8eeb72edaeec89de6894bc283576ef4e07aa3babcc # x86_64-linux
have_binaryen() {
    local tool
    for tool in wasm-opt wasm-split wasm-dis; do
        "$tool" --version 2>/dev/null | grep -Eq "version $BINARYEN( |\$)" || return 1
    done
}
if ! have_binaryen; then
    if [ ! -x "target/binaryen-version_$BINARYEN/bin/wasm-split" ]; then
        if [ "$(uname -sm)" != "Linux x86_64" ]; then
            echo "Need Binaryen $BINARYEN (wasm-opt, wasm-split, wasm-dis) on PATH" >&2
            exit 1
        fi
        mkdir -p target
        curl -sSfL --retry 3 -o target/binaryen.tar.gz \
            "https://github.com/WebAssembly/binaryen/releases/download/version_$BINARYEN/binaryen-version_$BINARYEN-x86_64-linux.tar.gz"
        echo "$BINARYEN_SHA256  target/binaryen.tar.gz" | sha256sum -c --quiet -
        tar xzf target/binaryen.tar.gz -C target
        rm target/binaryen.tar.gz
    fi
    PATH="$PWD/target/binaryen-version_$BINARYEN/bin:$PATH"
    have_binaryen || { echo "Binaryen $BINARYEN does not run" >&2; exit 1; }
fi
