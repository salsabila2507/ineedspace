#!/bin/sh
# Cross-build Windows exe (mingw) + NSIS installer + portable zip.
set -eu
export PATH="$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/.."
mkdir -p dist/windows
CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc \
  cargo build --release --target x86_64-pc-windows-gnu -j 2
cp target/x86_64-pc-windows-gnu/release/ineedspace.exe dist/windows/
cp README.md dist/windows/
(cd dist/windows && zip -qr ../ineedspace-0.1.0-windows-portable.zip ineedspace.exe README.md)
makensis installer/ineedspace.nsi
ls -lh dist/
