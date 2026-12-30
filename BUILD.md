# Building Medict

The native app (`crates/medict-app`, binary `medict`) is a Slint app with the software renderer (no webview). The transcription engine runs in a worker child process (the same exe relaunched with `--transcribe-worker`).

## Requirements

All platforms: Rust stable, and read access to [`AjRoAs/transcribe-rs`](https://github.com/AjRoAs/transcribe-rs), the speech engine (a pure-Rust port of transcribe.cpp on [forja-rs](https://github.com/AjRoAs/forja-rs), its tensor library: CPU, or GPU through wgpu). Both are git submodules, at `transcribe-rs/` and `forja-rs/` (excluded from the workspace; `crates/medict-core/Cargo.toml` uses the first by path, which expects the second beside it): clone with `git clone --recurse-submodules`, or run `git submodule update --init` in an existing clone. To change the engine, edit and commit inside `transcribe-rs/`, push it, then commit the updated submodule pointer in medict; the same goes for `forja-rs/`. No CMake, no Vulkan SDK, no prebuilt prefix. The VAD model ships in the repo at `crates/medict-app/assets/models/silero-vad-v6.2-F32.gguf`; `build.rs` and the packager copy it.

- **Windows:** MSVC (Visual Studio Build Tools, "Desktop development with C++"): rusqlite, hidapi and ring still compile C. NSIS for the installer (`makensis`; cargo-packager downloads it on first use).
- **Linux (dependency list untested):** `pkg-config`, `libudev-dev` (hidapi), `libasound2-dev` (alsa), and the X11/GTK/xkbcommon libs winit and Slint need (`libx11-dev libxkbcommon-dev libxkbcommon-x11-dev libgtk-3-dev libfontconfig1-dev libfreetype-dev`, plus `libwayland-dev` for Wayland). Install the udev rule so non-root users can open the dictation devices: copy `crates/medict-devices/udev/70-medict-dictation.rules` to `/etc/udev/rules.d/`, then `sudo udevadm control --reload && sudo udevadm trigger`.
- **macOS:** Xcode Command Line Tools. Untested so far.

The `gpu` feature is a no-op kept so existing commands work: transcribe-rs always builds its wgpu backend, and the GPU is used at run time when an adapter exists. The previous transcribe.cpp engine (CMake, prebuilt prefixes, Vulkan SDK) lives on branch `old-cpp`.

There is no CI: the runner cannot fetch the private engine. Run fmt, clippy and tests locally before pushing.

## Development

```bash
cargo run -p medict-app --no-default-features
cargo run -p medict-app --no-default-features -- --start-hidden
cargo test -p medict-core -p medict-devices -p medict-app --no-default-features
cargo clippy -p medict-app --no-default-features --all-targets -- -D warnings
```

Debug builds also accept the `MEDICT_DATA_DIR` override. Release builds always use the real data dir (`%APPDATA%\ajroas\medict\data` on Windows); logs are in its `logs/` folder.

## Packaging

```bash
cargo install cargo-packager --locked
cargo build -p medict-app --release --no-default-features
cargo packager -p medict-app --release --formats nsis --out-dir target/release
```

(When using a custom `CARGO_TARGET_DIR`, point `--out-dir` at its `release` folder; cargo-packager finds `medict.exe` there.) Configuration lives in `crates/medict-app/Cargo.toml` under `[package.metadata.packager]`: product `Medict`, identifier `com.ajroas.medict`, icons from `assets/`, resources `resources/models/silero-vad-v6.2-F32.gguf` and `resources/*.wav` (same layout `build.rs` stages for dev runs; tray and window icons are embedded in the exe). Formats declared: `nsis`, `dmg`, `deb`, `appimage`; only NSIS (per-user install, no admin) has been built so far (~12 MB installer, `medict_0.1.0_x64-setup.exe`). The installer supports `/S /D=<dir>` for silent installs, and `uninstall.exe /S`.

### Release builds

`medict.exe` is self-contained: the engine is linked in, CPU and wgpu alike, and no engine DLLs ship beside it. Runtime needs: a GPU driver for GPU transcription (Vulkan on Linux/Windows, Metal on macOS, DX12 on Windows), and the VC++ 2015-2022 runtime, which the installer does not ship.

## Dictation devices

- **Philips SpeechMike:** set the device to its factory **HID mode** (not keyboard emulation, not "Dictation Driver" keyboard mode). In keyboard emulation the buttons never reach Medict as HID reports.
- **Philips/Nuance PowerMic:** supported through the same HID layer; the device profile maps are shipped, see `crates/medict-devices`.
- Profiles for dictaphones other than the ones tested are unverified until hardware validation.

## Known limitations

- **GPU transcription is broken for now** (transcribe-rs engine): the worker that may use the GPU crashes (access violation) or lists no GPU, so the supervisor falls back to CPU. 14 of the 19 ignored real-worker tests in `engine::supervisor` fail (GPU, device listing, cancel, and stream tests; parakeet-ultra has no native stream, so streaming falls back to chunked). CPU batch transcription works.
- Wayland has no overlay window: notices become desktop notifications.
- macOS is untested.
- Button maps and LEDs for dictaphones are unverified until hardware validation (only a SpeechMike III has been connected, no buttons pressed).
- There is no tray quit from the command line; quit from the tray menu.
- Release builds hide the console, so CLI errors from a second launch print nowhere.

## Measurements (historical comparison against Handy v0.10.3, the Tauri app Medict replaced)

These were taken with the transcribe.cpp engine (branch `old-cpp`) and have not been repeated with transcribe-rs, whose CPU model loads are slower and heavier (see `spikes/asr-engine-burn-candle`).

Machine: Windows 11, AMD Ryzen 9 7940HS, Radeon RX 7600 XT + 780M. Method: `scripts/measure.ps1` starts the exe, measures time to ready, waits 10 s idle, then sums `WorkingSet64` / `PrivateMemorySize64` over the whole process tree (including `msedgewebview2` children and the transcribe worker). 3 runs each, median shown. Medict is the NSIS-installed release build (CPU only, `--no-default-features`), installed at `$I` (the install dir). Handy is the installed v0.10.3 (Vulkan).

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
| medict, loaded | `.\scripts\measure.ps1 -Exe $I\medict.exe -ReadyLog $M -ReadyPattern 'Tray created' -Warmup $W` |
| Handy, loaded | `.\scripts\measure.ps1 -Exe $env:LOCALAPPDATA\Handy\handy.exe -Warmup $W` (window ready) |
| medict, cold | `.\scripts\measure.ps1 -Exe $I\medict.exe -ReadyLog $M -ReadyPattern 'Tray created'` |
| Handy, cold (window) | `.\scripts\measure.ps1 -Exe $env:LOCALAPPDATA\Handy\handy.exe` |
| Handy, cold (log) | `.\scripts\measure.ps1 -Exe $env:LOCALAPPDATA\Handy\handy.exe -ReadyLog $H -ReadyPattern 'Shortcuts initialized successfully'` |

How the "model loaded" state was confirmed:
- medict: the log shows `Loaded transcribe-cpp model '...nemotron-3.5-asr-streaming-0.6b-Q8_0.gguf'` (about 0.4 s after start, seen on a separate run), and the worker process is ~570 MB.
- Handy: **not confirmed from its log** for the measured runs. It is inferred: the cold runs show no worker process (8 processes, 1 `handy`), and after the two toggles the tree has 9 processes (2 `handy`, i.e. the worker) and private memory rises from ~215 to ~1100 MB.

Medict's main process alone is ~34 MB working set; the worker with the model is ~570 MB. Handy's main process is ~44 MB and its seven WebView2 processes add ~420 MB.

Result: startup is lower (145 vs 207 ms, like for like). With a model loaded, working set is 627 vs 643 MB, which is within noise and not significant; private memory is 422 vs 1101 MB, a large difference, but partly because Handy's model runs on the GPU and medict's on CPU. Against Handy with no model loaded, medict uses more (604 vs 462 MB) because it preloads the model. Making the model load lazy, or using a smaller default model, is the obvious next step to win the cold case. The spec criterion is therefore not demonstrated for idle memory.
