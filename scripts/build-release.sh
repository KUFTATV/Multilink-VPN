#!/usr/bin/env bash
# build-release.sh: builds the two programs as single static files, ready to copy anywhere.
#
# "Static" means each file carries everything it needs inside: it runs on any 64-bit Linux
# (Ubuntu on the VPS, Fedora on a PC...) without installing Rust or any library there.
# Rust does that with the "musl" target (a small C library built into the program).
#
# The Windows client (M10) is built too, as dist/mlv-client.exe: one file with wintun.dll inside.
# It is "cross-compiled" (built on Linux for Windows) with MinGW, a Windows linker for Linux.
#
# Usage:  scripts/build-release.sh   -> dist/mlv-server, dist/mlv-client, dist/mlv-client.exe
# (One time first: rustup target add x86_64-unknown-linux-musl x86_64-pc-windows-gnu
#  and sudo apt install gcc-mingw-w64-x86-64)
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release --target x86_64-unknown-linux-musl
mkdir -p dist
cp target/x86_64-unknown-linux-musl/release/mlv-server target/x86_64-unknown-linux-musl/release/mlv-client dist/
cargo build --release -p mlv-client --target x86_64-pc-windows-gnu
cp target/x86_64-pc-windows-gnu/release/mlv-client.exe dist/
ls -lh dist/
echo
echo "Server: copy dist/mlv-server to the VPS, then:  sudo ./mlv-server install && sudo mlv-server pair"
echo "Client: copy dist/mlv-client to the PC,  then:  sudo ./mlv-client pair <code> && sudo ./mlv-client up"
echo "Windows: copy dist/mlv-client.exe to the PC; in a terminal opened as administrator:"
echo "         .\\mlv-client.exe pair <code>   then   .\\mlv-client.exe up"
