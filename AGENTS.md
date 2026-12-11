# AGENTS.md

Guidance for AI coding assistants working in this repository.

Medict is a native (Rust + Slint) offline dictation app. It is derived from Handy (a Tauri + React app by CJ Pais): it began as a fork, was rewritten natively, and is now developed independently. Keep the Handy copyright notice in LICENSE.

## Workspace layout

- `crates/medict-core` - UI-agnostic core: audio capture + VAD, transcription engine (worker child process), model catalog/downloads, text pipeline, output (clipboard/paste), settings, profiles, dictation coordinator.
- `crates/medict-devices` - HID dictation devices (Philips SpeechMike / PowerMic): decode, button maps, LEDs, hotplug monitor. udev rule in `udev/`.
- `crates/medict-app` - the `medict` binary: Slint UI (`ui/`), tray, overlay, wizard, single instance, CLI, i18n (`i18n/<lang>/LC_MESSAGES/medict.po`), assets. `build.rs` stages resources next to the exe.
- `scripts/` - `measure.ps1` (startup/memory), `mirror_models.py` (model mirroring from the catalog), `transcribe_prefix.py` (prebuilt transcribe.cpp prefixes), `ci/stage-transcribe-libs.sh` (GPU runtime libraries for packaging).
- `docs/superpowers/` - design spec and implementation plan.

## Commands

```bash
cargo run -p medict-app --no-default-features                 # CPU only, no Vulkan SDK
cargo run -p medict-app --no-default-features -- --start-hidden
cargo test --workspace --no-default-features
cargo clippy --workspace --no-default-features --all-targets -- -D warnings
cargo fmt --all --check
```

Run fmt, clippy and tests before committing. CI (`.github/workflows/native.yml`) runs the same three.

## Environment notes

- CMake is required unless `TRANSCRIBE_DIR` points at a prebuilt prefix (`python scripts/transcribe_prefix.py fetch --posture cpu|gpu`; must match the `gpu` feature, the build fails otherwise). MSVC on Windows. Bumping transcribe-cpp needs a new prefix release and lock in the same PR (BUILD.md).
- Vulkan SDK only for the default `gpu` feature; use `--no-default-features` otherwise.
- On Windows use a short `CARGO_TARGET_DIR` (e.g. `C:\mt`) to avoid path-length failures in the CMake build.
- If the Windows source build fails with `MSB3491` (`VCTargetsPath.lastbuildstate`), `%LOCALAPPDATA%` is redirected: set `LOCALAPPDATA=C:\mt\la` for the build command, or use the prefix.
- Debug builds accept `MEDICT_DATA_DIR` to relocate settings/models/logs.
- Details: [BUILD.md](BUILD.md).

## Architecture

- **Core facade + events:** `medict_core::Core` is the only entry point for the app. It talks outward through a `Host` and a `CoreEvent` channel (dictation state, notices, model progress, device events). The core never depends on Slint.
- **Dictation coordinator:** one state machine (`coordinator.rs`) receives `DictationInput` from shortcuts, tray, CLI and device buttons, and drives record -> transcribe -> output. Streaming/chunked and live modes live in `transcription/`.
- **Engine:** transcription runs in a worker child process (the same exe with `--transcribe-worker`), supervised by `engine/supervisor.rs`; a crash does not take the app down.
- **Text pipeline:** `text/` applies cleanup, number formatting, punctuation, vocabulary and replacement rules per `Profile`.
- **Output:** `output/` pastes via clipboard or simulated input, with a paste transaction that restores the clipboard.
- **Devices:** `medict-devices` turns HID reports into button events mapped to `ButtonAction`s.
- **App:** `medict-app` bridges `CoreEvent`s to Slint properties (`settings_bridge.rs`, `wiring.rs`); software renderer, no webview.
- **Notices:** background failures are reported as `Notice` (code + level) via `CoreEvent`; the UI maps codes to translated text. Core sends codes, not display strings.
- **Single instance:** a second launch forwards its CLI command (`--toggle-transcription`, `--cancel`, otherwise show settings) to the running instance and exits.

CLI flags: `--toggle-transcription`, `--cancel`, `--start-hidden`, `--debug`, `--inspect-target` (diagnose the focused text field; runs locally, never forwarded), `--help`.

## i18n

User-facing UI strings use Slint `@tr("...")`. Translations are gettext `.po` files in `crates/medict-app/i18n/<lang>/LC_MESSAGES/medict.po` (currently `en`, `es`). Add a string in `.slint` with `@tr`, then add the msgid to every `.po`.

## Code style

- `cargo fmt` and `cargo clippy -D warnings`; handle errors explicitly (no `unwrap` in production paths); doc comments on public APIs.
- Conventional commits (`feat:`, `fix:`, `docs:`, `refactor:`, `chore:`), message explains why.

## GitHub workflow for AI coding assistants

Before opening a PR or issue, read `.github/PULL_REQUEST_TEMPLATE.md` / `.github/ISSUE_TEMPLATE/` and follow them, including the AI disclosure. Open PRs against `AjRoAs/medict` (pass `-R AjRoAs/medict` to `gh`; the `upstream` remote is Handy, not this project). Feature requests go to Discussions. See [CONTRIBUTING.md](CONTRIBUTING.md).
