#!/bin/sh
# Builds the program and puts it into the package directory.
set -eu
cd "$(dirname "$0")"
cargo build --release
mkdir -p package/bin
cp "${CARGO_TARGET_DIR:-target}/release/module" package/bin/module
echo "Built. Try it: dolly module test $(pwd)/package"
