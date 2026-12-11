# Building Medict

The native app (`crates/medict-app`, binary `medict`) is a Slint app with the software renderer (no webview). The transcription engine runs in a worker child process (the same exe relaunched with `--transcribe-worker`).

## Requirements

All platforms: Rust stable, and CMake unless you link a prebuilt transcribe.cpp (see [Prebuilt transcribe.cpp](#prebuilt-transcribecpp)). The VAD model ships in the repo at `crates/medict-app/assets/models/silero-vad-v6.2-F32.gguf`; `build.rs` and the packager copy it.

- **Windows:** MSVC (Visual Studio Build Tools, "Desktop development with C++"). NSIS for the installer (`makensis`; cargo-packager downloads it on first use).
- **Linux (dependency list untested):** `pkg-config`, `libudev-dev` (hidapi), `libasound2-dev` (alsa), and the X11/GTK/xkbcommon libs winit and Slint need (`libx11-dev libxkbcommon-dev libxkbcommon-x11-dev libgtk-3-dev libfontconfig1-dev libfreetype-dev`, plus `libwayland-dev` for Wayland). Install the udev rule so non-root users can open the dictation devices: copy `crates/medict-devices/udev/70-medict-dictation.rules` to `/etc/udev/rules.d/`, then `sudo udevadm control --reload && sudo udevadm trigger`.
- **macOS:** Xcode Command Line Tools. Untested so far.
- **Vulkan SDK:** only to build the default `gpu` feature from source. Not needed with the gpu prefix, or with `--no-default-features` (CPU only).

## Prebuilt transcribe.cpp

transcribe-cpp-sys builds transcribe.cpp + ggml from source with CMake (MSVC on Windows, the Vulkan SDK for `gpu`), which is most of a clean build. Instead, link a pinned prebuilt install prefix through `TRANSCRIBE_DIR`. CI does this for PR checks. Opt-in: with `TRANSCRIBE_DIR` unset nothing changes.

```powershell
python scripts/transcribe_prefix.py fetch --posture cpu   # or gpu; prints the TRANSCRIBE_DIR to set
$env:TRANSCRIBE_DIR = '<printed path>'
cargo build -p medict-app --no-default-features           # gpu prefix: --features gpu
```

- `transcribe-prefix.lock` pins the release (`transcribe-prefix-v<version>-<build>`) and a SHA-256 per target and posture (`cpu` = static, CPU backend; `gpu` = shared with dynamic backends incl. Vulkan on Windows/Linux, Metal on macOS arm64). Targets: `x86_64-pc-windows-msvc`, `x86_64-unknown-linux-gnu` (built on Ubuntu 22.04), `aarch64-apple-darwin`.
- `fetch` verifies the hash, the abihash and that the lock matches the `transcribe-cpp-sys` version in `Cargo.lock`, then unpacks into the gitignored `.transcribe/`.
- The posture must match the features: `crates/medict-core/build.rs` fails the build on a cpu prefix with `gpu`, or a gpu prefix without it.
- Unset `TRANSCRIBE_DIR` to go back to the source build (the `source-build` CI job keeps it working on `main`).

**Bumping transcribe-cpp** (one PR):

1. Bump `transcribe-cpp` in `crates/medict-core/Cargo.toml` and push the branch. Its `check` job fails until step 3: `fetch` refuses a lock for another version, so stale headers never meet new bindings.
2. Run the prefix workflow from that branch: `gh workflow run transcribe-prefix.yml --ref <branch> -f build=1`. Use the next build number to republish the same version.
3. Download the `transcribe-prefix.lock` attached to the new release, commit it to the branch, and merge once CI is green.

**Windows source builds:** the sys crate shortens its CMake path with a junction under `%LOCALAPPDATA%\tcs\`. Where `%LOCALAPPDATA%` is redirected (e.g. a sandboxed or packaged-app shell), MSBuild fails with `MSB3491` writing `VCTargetsPath.lastbuildstate`; point it elsewhere for the build command (`$env:LOCALAPPDATA = 'C:\mt\la'`), or use the prefix. Keep `CARGO_TARGET_DIR` short (e.g. `C:\mt`) either way.

## Development

```bash
cargo run -p medict-app --no-default-features        # CPU only, no Vulkan SDK
cargo run -p medict-app --no-default-features -- --start-hidden
cargo test -p medict-core -p medict-devices -p medict-app --no-default-features
cargo clippy -p medict-app --no-default-features --all-targets -- -D warnings
```

Debug builds also accept the `MEDICT_DATA_DIR` override. Release builds always use the real data dir (`%APPDATA%\ajroas\medict\data` on Windows); logs are in its `logs/` folder.

## Packaging

```bash
cargo install cargo-packager --locked
cargo build -p medict-app --release --no-default-features   # gpu: see below
cargo packager -p medict-app --release --formats nsis --out-dir target/release
```

(When using a custom `CARGO_TARGET_DIR`, point `--out-dir` at its `release` folder; cargo-packager finds `medict.exe` there.) Configuration lives in `crates/medict-app/Cargo.toml` under `[package.metadata.packager]`: product `Medict`, identifier `com.ajroas.medict`, icons from `assets/`, resources `resources/models/silero-vad-v6.2-F32.gguf` and `resources/*.wav` (same layout `build.rs` stages for dev runs; tray and window icons are embedded in the exe). Formats declared: `nsis`, `dmg`, `deb`, `appimage`; only NSIS (per-user install, no admin) has been built so far (~12 MB installer, `medict_0.1.0_x64-setup.exe`). The installer supports `/S /D=<dir>` for silent installs, and `uninstall.exe /S`.

### Release GPU builds and transcribe libraries

- A **CPU-only** build (`--no-default-features`) links transcribe.cpp statically: `medict.exe` (~32 MB) is self-contained, no DLLs ship beside it. Verified by installing and running it.
- A **`gpu` build** on Windows/Linux uses transcribe-cpp's dynamic backends: `transcribe.dll`, `ggml*.dll`, `ggml-cpu-<isa>.dll`, `ggml-vulkan.dll` (Linux: `libtranscribe.so`, `libggml*.so`). They must sit next to `medict.exe`. No Vulkan SDK is needed with the prebuilt prefix:
  ```powershell
  python scripts/transcribe_prefix.py fetch --posture gpu   # prints TRANSCRIBE_DIR; set it
  cargo build -p medict-app --release --features gpu
  bash scripts/ci/stage-transcribe-libs.sh "$env:TRANSCRIBE_DIR/bin" crates/medict-app/runtime
  cargo packager -p medict-app --release --formats nsis --out-dir target/release   # with a custom CARGO_TARGET_DIR, keep it set: the packager reads the exe from it
  ```
  The packager ships `crates/medict-app/runtime/*` (gitignored) to the install root; leave it empty for a CPU build. On Linux stage from `<prefix>/lib` into the AppImage's `usr/lib` (or next to the exe); `build.rs` sets the `$ORIGIN:$ORIGIN/../lib` rpath. Runtime needs: the GPU driver's `vulkan-1.dll`, and the VC++ 2015-2022 runtime (`msvcp140`, `vcruntime140(_1)`), which CPU builds already need too and which the installer does not ship.

## Dictation devices

- **Philips SpeechMike:** set the device to its factory **HID mode** (not keyboard emulation, not "Dictation Driver" keyboard mode). In keyboard emulation the buttons never reach Medict as HID reports.
- **Philips/Nuance PowerMic:** supported through the same HID layer; the device profile maps are shipped, see `crates/medict-devices`.
- Profiles for dictaphones other than the ones tested are unverified until hardware validation.

## Known limitations

- Wayland has no overlay window: notices become desktop notifications.
- macOS is untested.
- Button maps and LEDs for dictaphones are unverified until hardware validation (only a SpeechMike III has been connected, no buttons pressed).
- There is no tray quit from the command line; quit from the tray menu.
- Release builds hide the console, so CLI errors from a second launch print nowhere.

## Measurements (historical comparison against Handy v0.10.3, the Tauri app Medict replaced)

Machine: Windows 11, AMD Ryzen 9 7940HS, Radeon RX 7600 XT + 780M. Method: `scripts/measure.ps1` starts the exe, measures time to ready, waits 10 s idle, then sums `WorkingSet64` / `PrivateMemorySize64` over the whole process tree (including `msedgewebview2` children and the transcribe worker). 3 runs each, median shown. Medict is the NSIS-installed release build (CPU only, `--no-default-features`), installed at `C:\mt\inst\medict`. Handy is the installed v0.10.3 (Vulkan).

**The "ready" points are not the same event.** Medict's startup is the time to the tray (log line `Tray created`); its model loads asynchronously afterwards. Handy's is either its first top-level window ("window") or its last init log line `Shortcuts initialized successfully` ("log"). The closest like-for-like pairing is medict tray vs Handy first window: **145 vs 207 ms**. The 512 ms figure measures a later Handy init step and should not be compared with medict's 145 ms.

Model state matters: medict loads its model at startup in the worker; Handy loads it lazily on first dictation. So two states are reported. Models differ (medict: nemotron-3.5-asr-streaming-0.6b Q8_0 on CPU; Handy: parakeet-ultra Q8_0 on Vulkan GPU, so much of its model sits in VRAM).

| State | App | startup ms | idle working set MB | idle private MB | processes |
|---|---|---|---|---|---|
| Model loaded | medict | 142 | 627 | 422 | 2 |
| Model loaded | Handy | 212 (window) | 643 | 1101 | 9 |
| No model loaded (cold) | medict (loads at start) | 145 | 604 | 400 | 2 |
| No model loaded (cold) | Handy | 207 (window) / 512 (log) | 462 | 215 | 8 |

Commands (PowerShell, `$M = "$env:APPDATA\ajroas\medict\data\logs\medict_rCURRENT.log"`, `$H = "$env:LOCALAPPDATA\com.pais.handy\logs\handy.log"`, `$W = '--toggle-transcription','--toggle-transcription'`):

| Row | Command |
|---|---|
| medict, loaded | `.\scripts\measure.ps1 -Exe C:\mt\inst\medict\medict.exe -ReadyLog $M -ReadyPattern 'Tray created' -Warmup $W` |
| Handy, loaded | `.\scripts\measure.ps1 -Exe $env:LOCALAPPDATA\Handy\handy.exe -Warmup $W` (window ready) |
| medict, cold | `.\scripts\measure.ps1 -Exe C:\mt\inst\medict\medict.exe -ReadyLog $M -ReadyPattern 'Tray created'` |
| Handy, cold (window) | `.\scripts\measure.ps1 -Exe $env:LOCALAPPDATA\Handy\handy.exe` |
| Handy, cold (log) | `.\scripts\measure.ps1 -Exe $env:LOCALAPPDATA\Handy\handy.exe -ReadyLog $H -ReadyPattern 'Shortcuts initialized successfully'` |

How the "model loaded" state was confirmed:
- medict: the log shows `Loaded transcribe-cpp model '...nemotron-3.5-asr-streaming-0.6b-Q8_0.gguf'` (about 0.4 s after start, seen on a separate run), and the worker process is ~570 MB.
- Handy: **not confirmed from its log** for the measured runs. It is inferred: the cold runs show no worker process (8 processes, 1 `handy`), and after the two toggles the tree has 9 processes (2 `handy`, i.e. the worker) and private memory rises from ~215 to ~1100 MB.

Medict's main process alone is ~34 MB working set; the worker with the model is ~570 MB. Handy's main process is ~44 MB and its seven WebView2 processes add ~420 MB.

Result: startup is lower (145 vs 207 ms, like for like). With a model loaded, working set is 627 vs 643 MB, which is within noise and not significant; private memory is 422 vs 1101 MB, a large difference, but partly because Handy's model runs on the GPU and medict's on CPU. Against Handy with no model loaded, medict uses more (604 vs 462 MB) because it preloads the model. Making the model load lazy, or using a smaller default model, is the obvious next step to win the cold case. The spec criterion is therefore not demonstrated for idle memory.
