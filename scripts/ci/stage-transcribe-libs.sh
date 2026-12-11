#!/usr/bin/env bash
#
# Stage transcribe-cpp's runtime libraries (gpu builds) into a destination directory.
#
# On Windows/Linux the `gpu` feature links transcribe-cpp in its
# `dynamic-backends` posture: a shared transcribe library plus loadable per-ISA
# ggml backend modules (ggml-cpu-<isa>, ggml-vulkan). Nothing ships them by
# default. This script copies them, as a co-located set, to where `medict` finds
# them at runtime:
#   - Windows: next to medict.exe. Stage into crates/medict-app/runtime/, which
#     the packager ships to the install root (see [package.metadata.packager]).
#   - Linux: the loader resolves libtranscribe through the rpath
#     `$ORIGIN:$ORIGIN/../lib` that crates/medict-app/build.rs bakes into
#     `medict`; stage into the exe dir or a sibling lib/ (e.g. AppImage usr/lib).
# transcribe's init_backends_default() then loads the ggml modules from the
# transcribe library's own directory, so the modules MUST sit beside it.
#
# Usage: stage-transcribe-libs.sh <src-dir> <dest-dir>
#   <src-dir>   the transcribe-cpp-sys runtime dir: <prefix>/bin on Windows,
#               <prefix>/lib on Linux, with <prefix> the TRANSCRIBE_DIR gpu
#               prefix (scripts/transcribe_prefix.py fetch --posture gpu) or the
#               sys crate's OUT_DIR for a source build
#   <dest-dir>  where to place them
set -euo pipefail

SRC="${1:?usage: stage-transcribe-libs.sh <src-dir> <dest-dir>}"
DEST="${2:?usage: stage-transcribe-libs.sh <src-dir> <dest-dir>}"

if [ ! -d "$SRC" ]; then
  echo "ERROR: source dir does not exist: $SRC" >&2
  exit 1
fi

mkdir -p "$DEST"

# `-L` dereferences SONAME symlinks so the package gets real files.
# `|| true` guards an unmatched glob; the checks below are the real gate.
cp -vL "$SRC"/libtranscribe.so* "$SRC"/libggml*.so* "$DEST"/ 2>/dev/null || true
cp -v "$SRC"/transcribe.dll "$SRC"/ggml*.dll "$DEST"/ 2>/dev/null || true

# Fail loudly if the core lib or the CPU backend modules are absent: a missing
# CPU module means no usable compute device on machines without a GPU backend,
# which is exactly the SIGILL-safe baseline this posture exists to deliver.
if ! compgen -G "$DEST/transcribe.dll" >/dev/null && ! compgen -G "$DEST/libtranscribe.so*" >/dev/null; then
  echo "ERROR: no transcribe shared library staged into $DEST (nothing copied from $SRC)" >&2
  ls -la "$SRC" >&2 || true
  exit 1
fi
if ! compgen -G "$DEST/ggml-cpu*.dll" >/dev/null && ! compgen -G "$DEST/libggml-cpu*.so*" >/dev/null; then
  echo "ERROR: no ggml CPU backend modules staged into $DEST" >&2
  ls -la "$SRC" >&2 || true
  exit 1
fi

echo "Staged transcribe-cpp runtime libraries into $DEST:"
ls -la "$DEST" | grep -E "transcribe|ggml" || true
