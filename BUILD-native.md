# Native build (preview)

The native app (`crates/medict-app`, binary `medict`) is a Slint app with the software renderer: no webview. The transcription engine runs in a worker child process (the same exe relaunched with `--transcribe-worker`).

## Requirements

All platforms: Rust stable and CMake (transcribe.cpp is built from source). Model setup: `src-tauri/resources/models/silero-vad-v6.2-F32.gguf` must exist (see AGENTS.md); `build.rs` and the packager copy it.

- **Windows:** MSVC (Visual Studio Build Tools, "Desktop development with C++"). NSIS for the installer (`makensis`; cargo-packager downloads it on first use).
- **Linux:** `pkg-config`, `libudev-dev` (hidapi), `libasound2-dev` (alsa), and the X11/GTK/xkbcommon libs winit and Slint need (`libx11-dev libxkbcommon-dev libgtk-3-dev`, plus `libwayland-dev` for Wayland). Install the udev rule so non-root users can open the dictation devices: copy `crates/medict-devices/udev/70-medict-dictation.rules` to `/etc/udev/rules.d/`, then `sudo udevadm control --reload && sudo udevadm trigger`.
- **macOS:** Xcode Command Line Tools. Untested so far.
- **Vulkan SDK:** only for the default `gpu` feature. Without it, build with `--no-default-features` (CPU only).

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
cargo build -p medict-app --release --no-default-features   # or without the flag, with the Vulkan SDK
cargo packager -p medict-app --release --formats nsis --out-dir target/release
```

(When using a custom `CARGO_TARGET_DIR`, point `--out-dir` at its `release` folder; cargo-packager finds `medict.exe` there.) Configuration lives in `crates/medict-app/Cargo.toml` under `[package.metadata.packager]`: product `Medict`, identifier `com.ajroas.medict`, icons from `assets/`, resources `resources/models/silero-vad-v6.2-F32.gguf` and `resources/*.wav` (same layout `build.rs` stages for dev runs; tray and window icons are embedded in the exe). Formats declared: `nsis`, `dmg`, `deb`, `appimage`; only NSIS (per-user install, no admin) has been built so far (~12 MB installer, `medict_0.1.0_x64-setup.exe`). The installer supports `/S /D=<dir>` for silent installs, and `uninstall.exe /S`.

### Release GPU builds and transcribe libraries

- A **CPU-only** build (`--no-default-features`) links transcribe.cpp statically: `medict.exe` (~32 MB) is self-contained, no DLLs ship beside it. Verified by installing and running it.
- A **`gpu` build** on Windows/Linux uses transcribe-cpp's dynamic backends (`transcribe.dll`, `ggml*.dll`, `ggml-cpu-*.dll`, `ggml-vulkan.dll`, plus the MSVC runtime DLLs, see `scripts/ci/stage-transcribe-libs.sh` and `src-tauri/build.rs`). These must sit next to `medict.exe`; they are NOT yet declared in the packager `resources` (that needs the Vulkan SDK to produce and validate). Add them as `resources` entries before shipping a GPU release.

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

## Measurements (success criterion: lower idle memory and startup than Handy v0.10.3)

Machine: Windows 11, AMD Ryzen 9 7940HS, Radeon RX 7600 XT + 780M. Method: `scripts/measure.ps1` starts the exe, measures time to ready, waits 10 s idle, then sums `WorkingSet64` / `PrivateMemorySize64` over the whole process tree (including `msedgewebview2` children and the transcribe worker). 3 runs each, median shown. Ready = first log line `Tray created` for medict; for Handy either the log line `Shortcuts initialized successfully` (its last init step, "log") or the first top-level window of its tree ("window"). Medict is the NSIS-installed release build (CPU only, `--no-default-features`). Handy is the installed v0.10.3 (Vulkan).

Model state matters: medict loads its model at startup in the worker; Handy loads it lazily on first dictation. So two states are reported. Models differ (medict: nemotron-3.5-asr-streaming-0.6b Q8_0 on CPU; Handy: parakeet-ultra Q8_0 on Vulkan GPU, so much of its model sits in VRAM).

| State | App | startup ms | idle working set MB | idle private MB | processes |
|---|---|---|---|---|---|
| Model loaded | medict | 142 | 627 | 422 | 2 |
| Model loaded | Handy | 212 (window) | 643 | 1101 | 9 |
| No model loaded (cold) | medict (loads at start) | 145 | 604 | 400 | 2 |
| No model loaded (cold) | Handy | 207 (window) / 512 (log) | 462 | 215 | 8 |

Medict's main process alone is ~34 MB working set; the worker with the model is ~570 MB. Handy's main process is ~44 MB and its seven WebView2 processes add ~420 MB.

Result: startup is lower in every comparison (145 vs 207 ms by the window method, 145 vs 512 ms by log). Idle memory is lower only with a model loaded (627 vs 643 MB working set, a small margin; private memory 422 vs 1101 MB, a large one). Against Handy with no model loaded, medict uses more (604 vs 462 MB) because it preloads the model. Making the model load lazy, or using a smaller default model, is the obvious next step to win the cold case.
