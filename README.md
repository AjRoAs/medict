<p align="center"><img src="crates/medict-app/assets/128x128@2x.png" width="128" alt="Medict logo"></p>

# Medict

**[Website](https://ajroas.github.io/medict/)** · **[Download](https://github.com/AjRoAs/medict/releases/latest)**

> **Medict is inspired by [Handy](https://github.com/cjpais/handy)**, by CJ Pais. It is a native Rust + Slint application, developed independently at [AjRoAs/medict](https://github.com/AjRoAs/medict). Credit for the ideas and the code it still shares with Handy goes to the Handy authors and contributors.

**A free, open source speech-to-text application that works completely offline.**

Medict is a desktop dictation app built for clinical-style dictation workflows: press a shortcut (or a button on a dictation microphone), speak, and your words appear in any text field. Everything runs on your own computer; no audio leaves it.

## How It Works

1. **Press** a configurable shortcut (hold to record, or tap to toggle), or use a Philips SpeechMike / PowerMic button.
2. **Speak.** Silence is filtered with Silero VAD.
3. **Release.** Medict transcribes locally with transcribe-rs, a pure-Rust engine inspired by transcribe.cpp (Whisper, Parakeet, and other GGUF models; CPU, or GPU through wgpu).
4. **Get** the text pasted into the active app, after the text pipeline (cleanup, numbers, punctuation, vocabulary and replacement rules per profile).

Transcription runs in a separate worker process, so an engine crash does not take the app down. The UI is Slint with the software renderer (no webview).

## Quick Start

### Installation

Download the latest release from the [releases page](https://github.com/AjRoAs/medict/releases), install it, launch Medict, and follow the first-run wizard (model download, microphone, shortcut).

### Building from source

```bash
cargo run -p medict-app --no-default-features
```

Requirements (Rust, MSVC on Windows, the git submodules), packaging, dictation device setup, known limitations and measurements are in [BUILD.md](BUILD.md).

## Usage

### CLI parameters

```bash
medict --toggle-transcription    # Toggle recording on/off (starts Medict if not running)
medict --cancel                  # Cancel the current dictation on a running instance
medict --start-hidden            # Start without showing the settings window
medict --debug                   # Verbose logging
medict --help                    # Show all flags
```

Remote-control flags are forwarded to the running instance, so they work from window-manager keybindings, scripts and autostart entries. Launching Medict again with no flags opens its settings window.

### Data and logs

Settings, models and logs live in the app data folder (`%APPDATA%\ajroas\medict\data` on Windows). Logs are in its `logs/` folder. Debug builds accept a `MEDICT_DATA_DIR` override.

### Where the model runs

Settings > Advanced > Speech engine chooses the processor, one of the graphics cards medict finds, or lets it decide. If a graphics card fails, medict goes on with the processor.

### LoRA adapters

A LoRA adapts a model to a vocabulary or a way of speaking. Medict trains them from the dictations you corrected (Settings > My profile), and takes ones made elsewhere: put them in the `loras` folder of the data directory, as GGUF adapters or, for Whisper and Qwen3-ASR models, as PEFT folders (`adapter_model.safetensors` with its `adapter_config.json`). Settings > Models lists the ones that fit each model, to use one or several at once, and offers to download the ones the catalog has. Each profile has its own.

### Updates

Once a day Medict asks GitHub whether there is a new version (Settings > Advanced turns it off). It tells you what is new and what breaks, and you choose: update now, update when you quit, or skip that version. Nothing about you or your dictations is sent.

### Manual model installation

If you cannot download models in the app (proxy, restricted network), download the model `.gguf` file listed in the catalog ([catalog.json](crates/medict-core/src/models/catalog/catalog.json)) and place it in the `models` folder of the data directory, then restart Medict.

## Known limitations

- Wayland has no overlay window: notices become desktop notifications.
- macOS is untested.
- Windows cannot paste into apps running as administrator; run Medict as administrator too.
- Dictaphone button maps and LEDs are unverified until hardware validation. For a SpeechMike, use its factory HID mode (not keyboard emulation).
- Vulkan overlays and capture tools on Windows are disabled for the Medict process; set `MEDICT_KEEP_VULKAN_IMPLICIT_LAYERS=1` to keep them.

More in [BUILD.md](BUILD.md#known-limitations).

## Contributing

1. Check existing [issues](https://github.com/AjRoAs/medict/issues).
2. Fork, branch, and read [CONTRIBUTING.md](CONTRIBUTING.md) (setup, style).
3. Run `cargo fmt --check` (not `--all`, which also reformats the transcribe-rs submodule), `cargo clippy --workspace --no-default-features --all-targets -- -D warnings` and `cargo test --workspace --no-default-features`.
4. Open a pull request using the template.

Translations: UI strings use Slint `@tr` and gettext `.po` files in `crates/medict-app/i18n/<lang>/LC_MESSAGES/medict.po`.

## License

MIT License - see [LICENSE](LICENSE).

Medict is inspired by [Handy](https://github.com/cjpais/handy), which is MIT-licensed open-source software; [LICENSE](LICENSE) keeps its copyright notice for the code that comes from it. The Handy name, logo, icon, and brand assets are not open-source and belong to the Handy project; Medict is an independent project and is not endorsed by or affiliated with Handy.

## Acknowledgments

- **[Handy](https://github.com/cjpais/handy)** by CJ Pais, the project that inspired Medict
- **Whisper** by OpenAI and **ggml** for speech recognition and tensors
- **Silero** for lightweight VAD
- **Slint** for the UI toolkit
