# Plan: replace transcribe.cpp with transcribe-rs

Date: 2026-12-13. Branch: `feat/transcribe-rs-trial` (PR #7). The transcribe.cpp state is frozen in branch `old-cpp`
(`a59a33b`).

Goal: `main` builds and runs with no C++ speech engine: no transcribe.cpp, no ggml, no CMake, no prefix. Medict's own
architecture stays (worker process, supervisor, protocol, chunked/streaming policy).

## Rule

Prove parity while both engines still link (this branch has both, `MEDICT_ENGINE=rust`), then cut the C++. Each step
is one commit; fmt, clippy and tests pass at every commit.

## Phase 0: gates (before porting)

1. **Coverage.** Catalog families vs transcribe-rs `load_arch` arms. Quants are covered (F32/F16/BF16, Q4-Q8, K-quants).
   Names to check against the real `general.architecture` of each GGUF (download headers only):
   `cohere_asr` (rs: `cohere`), `granite_speech` (rs: `granite`), `granite_speech_nar` (rs: `granite_nar`).
   A miss is a renamed arm upstream or a dropped model.
2. **Streaming.** For every catalog model, cpp `capabilities.supports_streaming` vs rs `native_stream()`. cpp also has a
   buffered Parakeet stream mode; rs only cache-aware Parakeet. A family that loses live streaming falls back to
   Medict's chunked path (works, but no live text): list them.
3. **Word timings.** rs vs cpp word `t0`/`t1` on the same clip (the benchmark compared text only). rs has no token
   confidence: `WordTiming.p` becomes `None`; check its consumers (store, correction anchoring).
4. **VAD.** Silero frame probabilities rs vs cpp on the same audio, and per-frame latency. It runs in the app process on
   the audio path: Burn must not spin up a full rayon pool there (cpp used 1 thread).

## Phase 1: port (one commit each)

1. **VAD.** `audio/toolkit/vad/silero.rs` on `transcribe_models::silero_vad::SileroVad::{load, score_frames, reset}`
   (CPU backend). Delete `audio/toolkit/cpu_engine.rs`. Check: the ignored pieces-vs-frames test.
2. **Worker.** transcribe-rs becomes the only engine: drop `MEDICT_ENGINE`, the `Loaded` enum and the cpp load path.
   Device listing from `transcribe_core::backend::list_devices`; a CPU-only worker never calls it nor `init_gpu`
   (both create a wgpu instance and run driver code).
3. **Streaming.** `StreamBegin/Feed/Finalize/StreamReset` on `transcribe_core::stream::Streamer`, native mode only
   (windowed mode would make every model "stream" and bypass Medict's chunked path). `StreamUpdate.committed` there is a
   delta: build the cumulative `StreamText` from `committed_text()`. Synthesize `revision`, `*_changed` and the ms
   fields so `pending_ms` (`supervisor.rs`) keeps its meaning. Reset without flush needs checking upstream.
   Capabilities report `supports_streaming` = model has `native_stream()`.
4. **Wire types.** Depend on `transcribe-cpp-types` (serde only, no native code) instead of `transcribe-cpp`, if every
   `transcribe_cpp::` name Medict imports is a re-export from it. This keeps the protocol and supervisor unchanged.
   Replacing them with Medict-owned types is a later refactor, not needed to drop the C++.
5. **Cleanup.** Delete the `build.rs` posture guard, `scripts/transcribe_prefix.py`, `transcribe-prefix.lock`,
   `.transcribe/`, `.github/workflows/transcribe-prefix.yml`, `scripts/ci/stage-transcribe-libs.sh`, the app's lib
   staging, the catalog `transcribeCpp`/`minEngine` gate and `version_mismatch`. Redefine the `gpu` feature (rs compiles
   wgpu always). Update AGENTS.md, BUILD.md, README.md, CONTRIBUTING.md and the spike README verdict.

## Gaps that need a decision

- **Device pinning.** rs `load_arch` uses `Device::default()`; choosing a GPU needs an API change in transcribe-rs.
  Until then a pinned `Key`/`Index` selector fails loudly; `Auto` works.
- **Backend errors.** rs has no backend error kind, so GPU->CPU recovery only triggers on crashes/hangs. Needs an error
  kind upstream.
- **Private dependency.** With rs mandatory, nobody without access to `AjRoAs/transcribe-rs` can build `main`, and no CI
  can run (native.yml already removed).

## Known costs (measured 2026-12-12, Ryzen AI 7 350)

- CPU: Parakeet loads in ~11 s (cpp 0.7 s), +2 GB RAM, 2.6x slower on long audio. Every worker start pays the load.
- GPU (wgpu): fastest measured once warm (3x cpp CPU); 4.5 s first utterance, 15 s load. cpp GPU not measured.
- Re-measure startup/memory with `scripts/measure.ps1` against `old-cpp` after Phase 1.

## Done

- No `transcribe-cpp`/`transcribe-cpp-sys` in `Cargo.lock`; clean build without CMake or `TRANSCRIBE_DIR`.
- fmt, clippy (`-D warnings`), tests pass; ignored real-worker tests pass, stream tests on a streaming model included.
- A real microphone dictation in the app, batch and live.
- Merge to `main` only with the owner's go.
