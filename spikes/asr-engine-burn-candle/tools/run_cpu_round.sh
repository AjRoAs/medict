#!/usr/bin/env bash
# One round of every CPU config, back to back, into results-idle/<round>/.
# usage: run_cpu_round.sh <round name>
set -u
cd /c/mt/spike
out=results-idle/$1
mkdir -p "$out"
export RAYON_NUM_THREADS=8

run() { # name, then the command (list and repeats are appended)
  local name=$1; shift
  : > "$out/$name.jsonl"
  "$@" audio/utt.tsv 2 >> "$out/$name.jsonl" 2>/dev/null &&
    "$@" audio/long.tsv 4 >> "$out/$name.jsonl" 2>/dev/null
  echo "$name exit=$?"
}
ggml() { /c/mt/sb/release/bench-ggml.exe "$1" "$2" "$3" 8; }

run ggml-cpu-Q8_0 ggml models/gguf/parakeet-tdt-0.6b-v3-Q8_0.gguf
run ggml-cpu-F16 ggml models/gguf/parakeet-tdt-0.6b-v3-F16.gguf
run ggml-cpu-F32 ggml models/gguf/parakeet-tdt-0.6b-v3-F32.gguf
run burn-cpu-fp32 /c/mt/sb/release/bench-burn.exe cpu models/onnx-tdt-v3
run burn-cpu-x86v4-fp32 /c/mt/sb-x86-v4/release/bench-burn.exe cpu models/onnx-tdt-v3
run candle-cpu-fp32 /c/mt/sb-candle/release/bench-candle.exe models/st-tdt-v3
CANDLE_DEFAULT_SPLIT=1 run candle-cpu-split-fp32 /c/mt/sb-candle/release/bench-candle.exe models/st-tdt-v3
