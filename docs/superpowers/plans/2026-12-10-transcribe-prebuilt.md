# Plan: build against a prebuilt transcribe.cpp (`TRANSCRIBE_DIR`)

Status: proposed, 2026-12-10. Supersedes nothing; the source build stays as the fallback.

## Why

Today every Medict build compiles transcribe.cpp + ggml from source (about 530k lines of C/C++) through
`transcribe-cpp-sys`'s CMake build. That costs:

- **Toolchain:** CMake + MSVC C++ (Windows), plus the Vulkan SDK for the default `gpu` feature.
- **Time:** about 6 min for a cold debug build of `medict-core` on a Zen 5 laptop, repeated for every new target dir and in CI.
- **Fragility:** on this machine the MSBuild step fails when the build script's short-path junction lands in the
  desktop app's private `%LOCALAPPDATA%` (`MSB3491 ... VCTargetsPath.lastbuildstate`). The workaround is
  `LOCALAPPDATA=C:\mt\la` for the build command.
- **GPU releases are blocked:** a `gpu` build needs the Vulkan SDK on the build machine, and its DLLs are not yet
  declared in the packager (BUILD.md, "Release GPU builds").

Rewriting the engine in pure Rust was measured and rejected for now (see
`spikes/asr-engine-burn-candle/README.md`: Burn on CPU is 1.5-2.4x slower with +80 % RAM; GPU has an autotune
cold-start problem). The cheap fix is to stop compiling the C++ on every machine.

## What the sys crate already supports

`transcribe-cpp-sys` 0.6.0 (`bindings/rust/sys/build.rs`):

- If `TRANSCRIBE_DIR` is set, it skips CMake and reads `<prefix>/lib/transcribe-link.json`, the link manifest written
  by `cmake --install` with `TRANSCRIBE_INSTALL=ON`.
- The manifest decides the posture (static or shared, which backends). **Cargo features are ignored** in this path.
- Shared posture on Windows: it adds `<prefix>/bin` to the link search path and copies the DLLs next to the binaries
  Cargo builds. It also exports `runtime_dir` / `bin_dir` / `module_dir` metadata, which the safe crate forwards as
  `DEP_TRANSCRIBE_CPP_*`.
- `include/transcribe.abihash` (currently `bbf5386cbd965136`) is installed with the headers. It is the ABI fingerprint
  to compare against.

Upstream also publishes `transcribe-native-0.6.0-<tuple>.tar.gz` bundles. **Checked (task 0): not usable.** The
Windows `cpu-vulkan` bundle holds only DLLs (`transcribe.dll`, `ggml*.dll`, `ggml-cpu-<isa>.dll`, `ggml-vulkan.dll`),
`contract.json` and licenses. It has no headers, no import `.lib` files and no `transcribe-link.json`. It is built for
dlopen by the Python/other bindings, not for linking. We build our own prefixes.

## Design

### 1. Build the prefix with the sys crate's own build script (`scripts/transcribe_prefix.py harvest`)

Do not reproduce the CMake flags by hand. They are subtle: `GGML_NATIVE=OFF`, a conservative x86 baseline for static
CPU, `GGML_CPU_ALL_VARIANTS` + `TRANSCRIBE_GGML_BACKEND_DL` for dynamic backends, OpenMP off, and the repo's
`TRANSCRIBE_CMAKE_ARGS`. Instead, a CI job runs the real build script and harvests its install tree:

```
cargo build --release --locked -p medict-core (--no-default-features | --features gpu) --message-format=json
-> the `build-script-executed` message for transcribe-cpp-sys gives its out_dir
-> copy out_dir/{include,lib,bin,share} + prefix.json, tar.gz
```

The build goes through `medict-core`, not `-p transcribe-cpp-sys`, because Cargo refuses features for packages outside
the workspace. That is also the point: the sys crate gets exactly Medict's feature set, so the posture matches what
`--no-default-features` / `--features gpu` link. The result is the same bytes a source build would produce, by
construction, so there is no flag drift.

Postures (one artifact each, named `transcribe-prefix-<sys version>-<rust target>-<posture>.tar.gz`):

| Tuple | `cpu` (static, what `--no-default-features` links) | `gpu` (shared, dynamic backends) |
|---|---|---|
| windows-x86_64-msvc | yes | yes (Vulkan) |
| linux-x86_64-gnu | yes | yes (Vulkan) |
| macos-aarch64 | yes (Metal off) | yes (Metal, static) |

Archives are `.tar.gz` (Python stdlib only, no zstd). Each archive ships with a `SHA256SUMS` entry and a `prefix.json`: sys crate version, its `Cargo.lock` checksum, the
abihash, the posture, the MSVC/glibc/macOS toolchain versions, and the git SHA of the workflow run.

### 2. Publish

New workflow `.github/workflows/transcribe-prefix.yml`, `workflow_dispatch` only:

- Matrix over the table above: `windows-2022` (older MSVC toolset, so its static libs link with newer linkers),
  `ubuntu-22.04` (oldest glibc we support), `macos-latest`.
- The GPU lanes install the Vulkan SDK (only in CI, never on developer machines).
- Uploads to a GitHub Release in this repo, tag `transcribe-prefix-v<sys version>-<n>`.

### 3. Pin and fetch

- `transcribe-prefix.lock` (checked in, TOML): release tag, sys crate version, abihash, and per tuple/posture the URL
  and SHA-256.
- `python scripts/transcribe_prefix.py fetch --posture cpu|gpu` (one cross-platform script instead of a ps1/sh
  pair; `scripts/` already uses Python, stdlib only):
  - Reads the lock and checks that its sys version equals the `transcribe-cpp-sys` version in `Cargo.lock`. A mismatch
    is a hard error telling you to rebuild the prefix.
  - Downloads, verifies SHA-256, and extracts to `.transcribe/<tag>/<tuple>-<posture>/` (gitignored).
  - Compares `include/transcribe.abihash` with the abihash in the lock.
  - Prints the `TRANSCRIBE_DIR` to export.
- Opt-in: nothing in `.cargo/config.toml` sets `TRANSCRIBE_DIR`. Without it, the source build runs as today.
  Reason: Cargo config cannot set an env var conditionally, and a dangling path panics the build script.

### 4. Guard posture vs features (new `crates/medict-core/build.rs`)

With `TRANSCRIBE_DIR` the features are ignored, so a `--no-default-features` build pointed at a `gpu` prefix would
silently produce an exe that needs DLLs, and the reverse would silently drop the GPU. `medict-core` is a direct
dependent of `transcribe-cpp`, so its build script sees `DEP_TRANSCRIBE_CPP_RUNTIME_DIR` (set only for shared
postures). The guard:

- Windows/Linux: `gpu` feature on and no `runtime_dir`: fail with "TRANSCRIBE_DIR points at a cpu prefix; use the gpu
  prefix or drop the gpu feature". `gpu` off and `runtime_dir` set: fail the same way.
- macOS arm64: the gpu posture (Metal) is static too, so `runtime_dir` cannot tell the postures apart. There the guard
  reads `prefix.json` (`posture`) from `TRANSCRIBE_DIR` instead. Reading `prefix.json` works on every OS, so use it
  everywhere and keep `runtime_dir` as a cross-check.
- Also `rerun-if-env-changed=TRANSCRIBE_DIR`.

### 5. Runtime check (worker)

At worker start, compare `transcribe_cpp::version()` (the linked native library) with `compiled_version()`. On a
mismatch, log both versions and report the existing engine-failure `Notice`. Static links cannot mismatch. Shared ones
can, when a stale DLL sits beside the exe, and that should fail loudly instead of crashing in FFI.

### 6. CI

- `native.yml` check job: fetch the `windows-x86_64-msvc-cpu` prefix and set `TRANSCRIBE_DIR`. fmt, clippy and tests
  are unchanged and get faster, with no CMake build.
- Keep one source-build lane, on pushes to `main` only (not PRs), so the fallback cannot rot.

### 7. GPU packaging (unblocked by the prefix)

The `gpu` prefix's `bin/` holds `transcribe.dll`, `ggml*.dll`, the `ggml-cpu-*.dll` variants and `ggml-vulkan.dll`.
Declare them in `[package.metadata.packager] resources` for Windows. Do the Linux equivalent with
`scripts/ci/stage-transcribe-libs.sh`, and add the `$ORIGIN` rpath the script's header assumes: it is **not** in
`crates/medict-app/build.rs` today (the comment there is stale). Validate by installing on a machine without the
Vulkan SDK.

### 8. Bumping transcribe-cpp

In one PR:

1. Bump `transcribe-cpp` in `Cargo.toml`.
2. Run `transcribe-prefix.yml`.
3. Update `transcribe-prefix.lock`.

Until the lock is updated, the fetch script refuses the old prefix (step 3 check), so nobody links stale headers
against new bindings.

### Incident: native-tuned cpu prefix (build 1)

Build 1's static cpu prefixes for Windows/Linux were compiled with `GGML_NATIVE=ON`, the sys crate's default outside
macOS and dynamic-backends builds, so they carried the harvest runner's ISA. A PR check on a runner with a different
CPU died with `STATUS_ILLEGAL_INSTRUCTION`. `harvest` now pins an x86-64-v3 floor for the cpu posture (AVX2/FMA/F16C/
BMI2, no AVX-512) and records the CMake args in `prefix.json`; build 2 replaces build 1. Source builds are still native,
so a CPU release built from source carries the build machine's ISA too: build CPU releases from the prefix.

## Tasks

| # | Task | Done when |
|---|---|---|
| 0 | Inspect the upstream `transcribe-native-0.6.0-windows-x86_64-cpu-vulkan` bundle (18 MB): manifest, import libs, headers? | **Done:** DLLs only, unusable; we build our own |
| 1 | `transcribe-prefix.yml`: harvest via `scripts/transcribe_prefix.py`, archive, `prefix.json`, release upload | **Done:** release `transcribe-prefix-v0.6.0-1` with all six prefixes. Windows gpu needed LunarG's full installer plus SPIRV-Headers built from the matching tag (no Windows SDK 1.4.309 ships its CMake config); `macos-14` runners are gone, so `macos-latest` |
| 2 | `transcribe-prefix.lock` + `scripts/transcribe_prefix.py fetch`, `.transcribe/` in `.gitignore` | **Written, validated locally on Windows (cpu):** harvest 10 MB archive (54 MB unpacked); fresh-target `medict-app --no-default-features` build without CMake on PATH in 3m52s; workspace tests green; real Q8_0 inference identical text and RTF. Still Done when a fresh clone can fetch, set `TRANSCRIBE_DIR` and `cargo build -p medict-app --no-default-features` without CMake on PATH |
| 3 | `medict-core/build.rs` posture guard | **Done:** prefix.json posture check plus runtime_dir cross-check (not on macOS); both mismatches fail, matching and source builds pass (Windows; gpu source build untested without the Vulkan SDK) |
| 4 | Worker version check + notice | **Done:** checked before any other FFI call (the binding's own gate only runs at model load, after backend init); a mismatch becomes the hello error, so the existing load-failure notice shows it. Unit tests with forged versions; normal run unchanged |
| 5 | CI check job on the prefix; source lane on `main` | **Written:** the check job fetches the cpu prefix when `transcribe-prefix.lock` exists (source build until then); `source-build` job on pushes only. Still to do: commit the first lock, then measure check job time before and after |
| 6 | GPU packaging (Windows resources, Linux rpath + staging) | **Done (Windows verified):** `runtime/*` packager resource filled by `stage-transcribe-libs.sh` (now Windows too); NSIS installer 18.2 MB; extracted package loads Vulkan (Radeon 860M + RTX 5070) and the AVX-512 CPU variant with no Vulkan SDK, and `medict.exe` starts. Linux rpath added, not validated on Linux. The VC++ runtime is not shipped (pre-existing, CPU builds need it too) |
| 7 | BUILD.md / AGENTS.md: prefix workflow, the `LOCALAPPDATA` junction workaround, bump procedure | **Done** |

Order: 0, then 1-2 (the core value), then 3, 5, 4, 6, 7. Tasks 1-5 need no GPU hardware.

## Risks

- **MSVC static libs vs the developer's toolset:** a static `.lib` built by a newer MSVC than the consumer's linker
  fails to link. Pin the runner image's toolset in `prefix.json`, document the minimum VS version, and use the source
  build if older.
- **glibc floor:** build Linux prefixes on the oldest supported distro (ubuntu-22.04) or the `.a` files may need newer
  symbols.
- **Supply chain:** the prefix is native code we ship. Build it only in this repo's CI from the crates.io source with
  a verified checksum, pin by SHA-256, and never consume unpinned or third-party archives.
- **Windows "provisional" static manifest:** upstream marks the MSVC static system-library translation as provisional.
  Our current source build already uses the same manifest path, so behaviour is unchanged, but task 2's clean-machine
  link is the real test.
- **Posture drift:** covered by tasks 3 and 4.

## Out of scope

- Replacing ggml (see the spike).
- CUDA/ROCm prefixes.
- Shipping prefixes to third parties.
