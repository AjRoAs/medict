# Spike (plan B, archived): Parakeet TDT v3 on Burn and Candle vs transcribe-cpp

Date: 2026-12-10. Status: **superseded (2026-12-13).** This spike measured third-party Burn/Candle ports and concluded
"no migration". Medict has since moved to transcribe-rs, a full pure-Rust port of transcribe.cpp: see
`docs/superpowers/plans/2026-12-13-transcribe-rs-replacement.md` and the `bench-rs` / `parity` bins below. The
transcribe.cpp version lives on branch `old-cpp`.

Standalone crate with its own `[workspace]`: it is not part of the Medict workspace, CI or release.

## Question

Can a pure-Rust engine replace transcribe-cpp (ggml) for Medict, starting with its main model family (Parakeet)?

Criterion: if Burn on CPU is more than 2x slower than ggml, Burn is at most an optional GPU backend.

## Setup

- **Machine:** Ryzen AI 7 350 (8C/16T, Zen 5, AVX-512), 31 GB, Radeon 860M iGPU, RTX 5070 Laptop dGPU, Windows 11.
  This is a best case for CPU.
- **Audio:** 70 utterances of Multilingual LibriSpeech Spanish test (17.3 min, read speech, CC-BY 4.0), plus
  concatenated clips of 34.9 s and 130.2 s.
- **Same weights everywhere:** NVIDIA parakeet-tdt-0.6b-v3, all hash-checked.
  - ggml: `handy-computer/parakeet-tdt-0.6b-v3-gguf` @ 85ac09e (Q8_0/F16/F32).
  - Burn: `altunenes/parakeet-rs` ONNX fp32 export, parakeet-rs 0.5.0 (burn 0.22, models generated from ONNX).
  - Candle: NVIDIA's Transformers-format `model.safetensors`, fluid-speech-rs 0.1.6 (candle 0.11).
- **Threads:** 8 everywhere (`n_threads`, `RAYON_NUM_THREADS`). Release builds, one engine per process.
  - Note: Medict's worker opens its session with default options, not 8 threads.
- **Runs:** each utterance twice (cold + warm), long clips 4 times.
- **WER:** lowercase, punctuation stripped, accents kept; same for every engine.
- **Not measured:** ggml on GPU (no Vulkan SDK on the machine), streaming, word timestamps, quantised Burn/Candle.

## Results

CPU: two back-to-back rounds on an idle machine (`results/r1`, `results/r2`); they agree within 3 %, r1 shown.
GPU: measured during the first (loaded) session (`results/loaded`); GPU numbers are not CPU-bound.

| Engine | WER % | RTF utt (warm) | RTF 35 s | RTF 130 s | Peak MB (utt / 130 s) |
|---|---|---|---|---|---|
| ggml CPU Q8_0 (what Medict ships) | 3.20 | 0.089 | 0.091 | 0.097 | 1180 / 1669 |
| ggml CPU F16 | 3.10 | 0.076 | 0.080 | 0.087 | 1674 / 2161 |
| ggml CPU F32 | 3.10 | 0.078 | 0.080 | 0.089 | 2579 / 3075 |
| Burn CPU fp32 (flex, pure Rust) | 3.10 | 0.160 | 0.157 | 0.196 | 2528 / 2978 |
| Burn CPU fp32 + x86-v4 | 3.10 | 0.161 | 0.163 | 0.195 | 2531 / 2981 |
| Candle CPU fp32, single pass | 3.49 | 0.120 | 0.120 | 0.141 | 4791 / 4791 |
| Candle CPU fp32, default 40 s split | 3.49 | 0.119 | 0.121 | 0.107 | 4791 / 4791 |
| Burn GPU, RTX 5070 (Vulkan) | 3.10 | 0.025 | 0.017 | 0.018 | 555 / 611 |
| Burn GPU, Radeon 860M iGPU (Vulkan) | 3.10 | 0.039 | 0.039 | 0.055 | 4969 / 5980 * |

\* iGPU allocations live in shared system memory and count towards the working set.

Engine-to-engine transcript difference: ggml F32 = ggml F16 = every Burn variant, **0.00 %** (identical text).
ggml Q8_0 differs from them by 0.10 %. Candle differs by 0.48 %, mostly casing and commas plus a few real word changes
("casemos" -> "cacemos"); its front end is not bit-faithful to NeMo.

### GPU cold start

CubeCL autotunes kernels per input-length range and compiles shaders per process.

- First process over the 70 utterances: 6 of them took 20-80 s (dGPU 146 s total, iGPU 155 s).
- Relaunch over the same list (`results/gpu-relaunch`): dGPU 90 s total, iGPU 97 s. The autotune results persist in
  `%LOCALAPPDATA%\cubecl`, but **the first utterance of every process still costs 40-44 s** and one more 11-13 s.
  For Medict that is a 40 s stall each time the worker starts.
- The default adapter is the dGPU. `CUBECL_WGPU_DEFAULT_DEVICE=IntegratedGpu(0)` pins the iGPU (checked via the 3D
  engine counter on the iGPU LUID).
- Once warm, the iGPU is 2.3x (utt) to 1.8x (130 s) faster than ggml Q8_0 on CPU.

## Findings

1. **Burn is faithful.** Text identical to ggml at full precision on CPU, dGPU and iGPU.
2. **Burn on CPU is too slow and too heavy:** 1.7-2.0x slower than ggml Q8_0, 2.0-2.3x slower than ggml at the same
   fp32 precision, +1.35 GB RAM over Q8_0 (fp32 only). The x86-v4 (AVX-512) build gains nothing.
3. **Burn on GPU is fast when warm but pays ~40 s on the first utterance of every process**, plus up to a minute per
   unseen length range. Unacceptable for dictation without a persistent pipeline cache.
4. **Candle is the fastest pure-Rust CPU path and still behind ggml:** 1.1-1.5x slower than Q8_0 and 1.6x slower than
   F16. It has the most RAM (4.8 GB), a small accuracy regression, and CPU/CUDA only. It is a
   one-model engine from a single maintainer.
5. **Toolchain:**
   - Burn CPU compiles C through `tokenizers` -> `onig_sys`. That comes from parakeet-rs, not Burn, and an
     integration could avoid it.
   - Burn GPU adds `bindgen` + `clang-sys`, which needs libclang at build time, via `cubecl-environment` -> `turso`
     (the autotune cache).
   - Candle with no default features has no native build deps.
   - Neither removes `cc` from Medict: rusqlite, hidapi and ring still need it.
6. **Effort:** parakeet-rs covers only the Parakeet/Cohere families, by codegen from ONNX (about 8k generated lines per
   encoder). Medict's catalog has about 10 families, each needing an export, codegen, decode loops and a quantisation
   story.

## Verdict

**No migration.** Burn on CPU misses the bar against ggml at equal precision and needs twice the RAM of the Q8_0 we ship. Burn GPU is only
worth revisiting as an extra backend, and only if the autotune cold start is solved. Candle does not change the
picture.

**Revisit when:**

- Burn ships quantised CPU kernels competitive with ggml K-quants, or
- CubeCL/wgpu can persist compiled pipelines and ship a precomputed tuning cache, or
- transcribe.cpp stops being maintained.

## Layout and reproduce

- `bench/`: `bench-ggml` (transcribe-cpp, CPU), `bench-rs` (transcribe-rs on the same GGUFs, `cpu|gpu`), `parity`
  (word timestamps and Silero VAD, both engines in one process), `bench-burn` (parakeet-rs; features `burn`, `x86-v4`, `wgpu`,
  `vulkan`), `bench-candle` (fluid-speech-rs; `CANDLE_DEFAULT_SPLIT=1` keeps its 40 s splitting). Each prints JSON
  lines.
- `tools/fetch_mls.py`: MLS Spanish subset to 16 kHz WAV plus references (needs ffmpeg).
- `tools/score.py`: WER, engine-vs-engine diff, RTF and peak RAM table.
- `results/`: raw JSON lines (`r1`, `r2` idle CPU; `gpu-relaunch`; `loaded` first session).
- `tools/run_cpu_round.sh`: one round of every CPU config; data and results in `work/`, binaries in `bench/target*/` (all inside the spike, gitignored).

Models (not in the repo, about 10 GB): the GGUFs above, `altunenes/parakeet-rs/parakeet-tdt-0.6b-v3/*` (ONNX), and
`nvidia/parakeet-tdt-0.6b-v3` `model.safetensors` + JSON configs.

On Windows the transcribe-cpp source build may need `LOCALAPPDATA=C:\some\short\dir` for the build command (see the
prebuilt plan).
