#!/usr/bin/env bash
# build-release.sh: builds the two programs as single static files, ready to copy anywhere.
#
# "Static" means each file carries everything it needs inside: it runs on any 64-bit Linux
# (Ubuntu on the VPS, Fedora on a PC...) without installing Rust or any library there.
# Rust does that with the "musl" target (a small C library built into the program).
#
# Usage:  scripts/build-release.sh        -> dist/mlv-server and dist/mlv-client
# (One time first: rustup target add x86_64-unknown-linux-musl)
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release --target x86_64-unknown-linux-musl
mkdir -p dist
cp target/x86_64-unknown-linux-musl/release/mlv-server target/x86_64-unknown-linux-musl/release/mlv-client dist/
ls -lh dist/
echo
echo "Server: copy dist/mlv-server to the VPS, then:  sudo ./mlv-server install && sudo mlv-server pair"
echo "Client: copy dist/mlv-client to the PC,  then:  sudo ./mlv-client pair <code> && sudo ./mlv-client up"
