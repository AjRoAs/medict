# AGENTS.md

Guidance for AI coding assistants working in this repository.

Medict is a native (Rust + Slint) offline dictation app. It is inspired by Handy (a Tauri + React app by CJ Pais) and developed independently. Say "inspired by" of Handy and of transcribe.cpp. Some code still comes from them: keep their copyright notices in LICENSE and in that of transcribe-rs.

## Workspace layout

- `crates/medict-core` - UI-agnostic core: audio capture + VAD, transcription engine (worker child process), model catalog/downloads, text pipeline, output (clipboard/paste), settings, profiles, dictation coordinator.
- `crates/medict-devices` - HID dictation devices (Philips SpeechMike / PowerMic): decode, button maps, LEDs, hotplug monitor. udev rule in `udev/`.
- `crates/medict-app` - the `medict` binary: Slint UI (`ui/`), tray, overlay, wizard, single instance, CLI, i18n (`i18n/<lang>/LC_MESSAGES/medict.po`), assets. `build.rs` stages resources next to the exe.
- `scripts/` - `measure.ps1` (startup/memory), `mirror_models.py` (model mirroring from the catalog).
- `docs/superpowers/` - design spec and implementation plan.
- `site/` - the web page, Spanish and `en/` English: change both. Publish it with `git push -f origin "$(git commit-tree main:site -m site):refs/heads/gh-pages"`.

## Commands

```bash
cargo run -p medict-app --no-default-features
cargo run -p medict-app --no-default-features -- --start-hidden
cargo run -p medict-app --no-default-features --profile quick   # near release speed, rebuilds much sooner
cargo test --workspace --no-default-features
cargo clippy --workspace --no-default-features --all-targets -- -D warnings
cargo fmt --check   # not --all: that also reformats the transcribe-rs submodule
```

Run fmt, clippy and tests before committing. There is no CI for them: run them locally.

## Environment notes

- The speech engine is transcribe-rs (pure Rust, public repo `AjRoAs/transcribe-rs`), a git submodule at `transcribe-rs/` that medict-core uses by path. Its tensor library, forja-rs, is a second submodule at `forja-rs/`, where transcribe-rs expects it. Clone with `--recurse-submodules` or run `git submodule update --init`. Engine changes are committed and pushed inside the submodule first, then the new submodule commit is committed in medict. No CMake, no Vulkan SDK; MSVC on Windows (rusqlite, hidapi, ring still compile C). The transcribe.cpp version lives on branch `old-cpp`.
- The `gpu` feature is a no-op kept for compatibility: transcribe-rs always builds its wgpu backend.
- Debug builds accept `MEDICT_DATA_DIR` to relocate settings/models/logs, and `MEDICT_LANG` (`en`, `es`) to choose the interface language.
- Details: [BUILD.md](BUILD.md).

## Architecture

- **Core facade + events:** `medict_core::Core` is the only entry point for the app. It talks outward through a `Host` and a `CoreEvent` channel (dictation state, notices, model progress, device events). The core never depends on Slint.
- **Dictation coordinator:** one state machine (`coordinator.rs`) receives `DictationInput` from shortcuts, tray, CLI and device buttons, and drives record -> transcribe -> output. Streaming/chunked and live modes live in `transcription/`.
- **Engine:** transcription runs in a worker child process (the same exe with `--transcribe-worker`), supervised by `engine/supervisor.rs`; a crash does not take the app down. `Settings.compute_device` says where it runs: automatic, CPU or one GPU. The worker runs transcribe-rs (`engine/rs_engine.rs`) and speaks a protocol built on `transcribe-cpp-types` (plain serde data, no native code).
- **Model list:** `models/catalog/catalog.json` is not compiled in: it ships in `resources/` and installed copies download the one on `main` when the models are shown, so pushing a change to it publishes it. It also holds the ranking, the recommended models and the LoRAs to download. Keep it readable by released versions (same `schema`).
- **Training:** `training.rs` fine-tunes the speech model (LoRA) with the reviewed dictations (`store/training.rs` picks the examples and holds some out) in a worker of its own (`engine/trainer.rs`). `adapters.rs` keeps the results and ties each to its exact model file; it also keeps which LoRA files from `<data_dir>/loras/` a model uses (several add up). Dictated text never goes to logs or notices.
- **Profiles:** a `Profile` is a person: their language, model, microphone, shortcut and LoRAs (`Setup`, applied when they become active) and the words and rules of their modes (`Mode`: how the text is written, the old "kind of dictation"). Training uses only the active person's dictations.
- **Text pipeline:** `text/` applies cleanup, number formatting, punctuation, vocabulary and replacement rules per `Profile`.
- **Output:** `output/` pastes via clipboard or simulated input, with a paste transaction that restores the clipboard.
- **Devices:** `medict-devices` turns HID reports into button events mapped to `ButtonAction`s.
- **App:** `medict-app` bridges `CoreEvent`s to Slint properties (`settings_bridge.rs`, `wiring.rs`); software renderer, no webview.
- **Notices:** background failures are reported as `Notice` (code + level) via `CoreEvent`; the UI maps codes to translated text. Core sends codes, not display strings.
- **Updates:** `update.rs` asks GitHub once a day for newer releases, downloads the installer, checks its SHA-256 and runs it silently, only in installed copies on Windows. `update_ui.rs` always asks first: update now, on quit, or skip the version. The window reads the release notes, so every release needs these sections, each with its Spanish twin: `### New in this version` / `### Novedades` and `### Breaking changes` / `### Qué se rompe`. If nothing breaks, write just `Nothing.` / `Nada.`; without the section the window says that the notes do not tell. The installer must be attached as `medict_<version>_x64-setup.exe`. Debug builds read the releases from `MEDICT_UPDATE_URL` if it is set.
- **Single instance:** a second launch forwards its CLI command (`--toggle-transcription`, `--cancel`, otherwise show settings) to the running instance and exits.

CLI flags: `--toggle-transcription`, `--cancel`, `--start-hidden`, `--debug`, `--inspect-target` (diagnose the focused text field; runs locally, never forwarded), `--help`.

## UI design

Read [DESIGN.md](DESIGN.md) before changing any `.slint` file: colour roles, type, spacing, component states, accessibility and text rules.

## i18n

User-facing UI strings use Slint `@tr("...")`. Translations are gettext `.po` files in `crates/medict-app/i18n/<lang>/LC_MESSAGES/medict.po` (currently `en`, `es`). Add a string in `.slint` with `@tr`, then add the msgid to every `.po`.

## Code style

- `cargo fmt` and `cargo clippy -D warnings`; handle errors explicitly (no `unwrap` in production paths); doc comments on public APIs.
- Conventional commits (`feat:`, `fix:`, `docs:`, `refactor:`, `chore:`), message explains why.

## GitHub workflow for AI coding assistants

Before opening a PR or issue, read `.github/PULL_REQUEST_TEMPLATE.md` / `.github/ISSUE_TEMPLATE/` and follow them, including the AI disclosure. Open PRs against `AjRoAs/medict` (pass `-R AjRoAs/medict` to `gh`; the `upstream` remote is Handy, not this project). Feature requests go to Discussions. See [CONTRIBUTING.md](CONTRIBUTING.md).
